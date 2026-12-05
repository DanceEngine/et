//! `AgentLoop` 执行内核公开入口与共享零锁工具函数。

mod agent_loop;
mod observation;
mod recovery;
mod run_turn;
mod sampling;
mod tool_admission;

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use aelita_compaction::{
    CompactionStrategy, OwnedCompactionSystemPrompt, OwnedCompactionTools,
};
use aelita_events::Event;
use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookContextInjection, HookError, HookErrorSeverity,
};
use aelita_permission::ToolPermission;
use aelita_protocol_serialization::{ToolDefSource, ToolDefinition};
use aelita_tools::{
    DepartedToolSchema, DynTool, NativeDeferredCapability, ProjectedSlotSource, ToolRegistry,
    ToolRuntime, ToolSessionState,
};
use aelita_types::context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem};
use aelita_types::id::{DurationMs, HookName, PromptId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, TrustLevel};
use aelita_types::protocol::Usage;
use ahash::AHashSet;

use crate::control::LoopControlCommand;
use crate::deps::{LoopDeps, LoopIo};
use crate::error::LoopError;
use crate::runner::observation::ObservationDispatcher;
use crate::state::LoopEnd;

/// 主循环单所有权栈上暂存区（退出时自动随栈析构释放）。
pub(crate) struct LoopScratch {
    /// 入口一次性校验收敛后的强类型 Hook 名称（运行期零重复校验、零占位回退）。
    pub(crate) hook_name: HookName,
    /// 启动期一次性冻结并预计算字节规模的系统提示词（供压缩与后台预压缩 O(1) 复用）。
    pub(crate) frozen_system_prompt: Option<OwnedCompactionSystemPrompt>,
    pub(crate) deferred_controls: VecDeque<LoopControlCommand>,
    pub(crate) preempt_target: Option<PromptId>,
    pub(crate) dedup_keys: AHashSet<Arc<str>>,
    pub(crate) body_capacity_hint: usize,
}

impl LoopScratch {
    pub(crate) fn try_new(
        raw_hook_name: &str,
        system_prompt: Option<&SystemPrompt>,
    ) -> Result<Self, LoopError> {
        let hook_name = HookName::try_new(Arc::<str>::from(raw_hook_name)).map_err(|err| {
            LoopError::InvalidConfig {
                detail: format!("invalid hook name `{raw_hook_name}`: {err}"),
            }
        })?;
        let frozen_system_prompt = system_prompt.map(|sp| {
            OwnedCompactionSystemPrompt::from_frozen(Arc::new(SystemPrompt::new(Arc::clone(
                &sp.segments,
            ))))
        });
        Ok(Self {
            hook_name,
            frozen_system_prompt,
            deferred_controls: VecDeque::new(),
            preempt_target: None,
            dedup_keys: AHashSet::new(),
            body_capacity_hint: 16 * 1024,
        })
    }
}

#[must_use]
pub(crate) const fn saturating_u32(value: usize) -> u32 {
    if value > u32::MAX as usize {
        u32::MAX
    } else {
        value as u32
    }
}

#[must_use]
pub(crate) const fn saturating_u32_from_u64(value: u64) -> u32 {
    if value > u32::MAX as u64 {
        u32::MAX
    } else {
        value as u32
    }
}

/// 驱动多轮 `Turn₁ → Turn₂ → ... → Turnₙ` 的零锁单所有权核心执行循环入口。
///
/// 采用显式 `impl Future<Output = Result<LoopEnd, LoopError>> + Send + 'a` 签名，
/// 锚定全部借用生命周期至 `'a` 以规避 rustc GAT 高阶生命周期限制（rust-lang/rust #89657 / #102211）。
pub fn run_agent_loop<'a, R, C, H, P>(
    deps: LoopDeps<'a, R, C, H, P>,
    io: LoopIo<'a>,
) -> impl Future<Output = Result<LoopEnd, LoopError>> + Send + 'a
where
    R: ToolRuntime,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    agent_loop::run_agent_loop_inner(deps, io)
}

#[must_use]
pub(crate) fn now_timestamp() -> Timestamp {
    let ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            let raw = duration.as_millis();
            if raw > i64::MAX as u128 {
                i64::MAX
            } else {
                raw as i64
            }
        }
        Err(err) => {
            tracing::warn!(%err, "system clock precedes UNIX_EPOCH; clamping timestamp to 0");
            0
        }
    };
    Timestamp::new(ms)
}

#[must_use]
pub(crate) fn elapsed_ms(start: Instant) -> DurationMs {
    DurationMs::from(start.elapsed())
}

/// 统一处置 Hook 调用结果：
/// - `Fatal` 致命错误立即向上传播 `Err(LoopError::HookFatal)`（L7）；
/// - 非致命错误显式发射 `Event::HookFailed` 留痕并回落默认值，绝不静默吞错。
pub(crate) async fn handle_hook_result<T: Default>(
    result: Result<T, HookError>,
    hook_name: &HookName,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    received_usage: Usage,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<T, LoopError> {
    match result {
        Ok(val) => Ok(val),
        Err(err) => {
            if err.severity() == HookErrorSeverity::Fatal {
                return Err(LoopError::HookFatal {
                    source: err,
                    received_usage,
                });
            }
            if let Some(event_point) = point.to_event_hook_point() {
                obs.emit_persistable(Event::HookFailed {
                    turn,
                    hook_name: hook_name.clone(),
                    hook_point: event_point,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                })
                .await?;
            }
            Ok(T::default())
        }
    }
}

/// 处置仅观测型 Hook 调用结果（无业务决策载荷返回；`Fatal` 立即向上传播，非致命经 `Event::HookFailed` 留痕）。
pub(crate) async fn handle_observe_hook_result<T>(
    result: Result<T, HookError>,
    hook_name: &HookName,
    point: CoreHookPoint,
    turn: Option<TurnIndex>,
    received_usage: Usage,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    handle_hook_result(
        result.map(|_| ()),
        hook_name,
        point,
        turn,
        received_usage,
        obs,
    )
    .await
}

/// 将 Hook 产出的尾部持久化上下文注入经 `dedup_key` 去重后写入 `Context` 并发射 `Event::PromptInjected`（L5）。
pub(crate) async fn apply_hook_injections(
    context: &mut Context,
    turn: Option<TurnIndex>,
    injections: impl IntoIterator<Item = HookContextInjection>,
    dedup_keys: &mut AHashSet<Arc<str>>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    for injection in injections {
        if injection.content.is_empty() {
            continue;
        }
        if let Some(key) = injection.dedup_key
            && !dedup_keys.insert(key)
        {
            continue;
        }
        let prompt_id = PromptId::now_v7();
        let event_content = obs.is_enabled().then(|| injection.content.clone());
        let prompt = Prompt {
            id: prompt_id,
            source: PromptSource::SystemInjection,
            delivery: Delivery::Steering,
            created_at: now_timestamp(),
            trust: TrustLevel::Internal,
            content: injection.content,
        };
        context.push(ConversationItem::User(UserItem::synthetic(
            prompt,
            injection.reason,
            InputSource::Engine,
        )));
        if let Some(content) = event_content {
            obs.emit_persistable(Event::PromptInjected {
                turn,
                prompt_id,
                reason: injection.reason,
                tag: injection.tag,
                content,
            })
            .await?;
        }
    }
    Ok(())
}

/// 写入纯事实合成注入文本至 `Context` 尾部并发射 `Event::PromptInjected`（L8 / G4）。
pub(crate) async fn push_factual_injection(
    context: &mut Context,
    turn: Option<TurnIndex>,
    reason: SyntheticReason,
    text: impl Into<Arc<str>>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    let prompt_id = PromptId::now_v7();
    let content = vec![PromptContent::text(text)];
    let event_content = obs.is_enabled().then(|| content.clone());
    let prompt = Prompt {
        id: prompt_id,
        source: PromptSource::SystemInjection,
        delivery: Delivery::Steering,
        created_at: now_timestamp(),
        trust: TrustLevel::Internal,
        content,
    };
    context.push(ConversationItem::User(UserItem::synthetic(
        prompt,
        reason,
        InputSource::Engine,
    )));
    if let Some(content) = event_content {
        obs.emit_persistable(Event::PromptInjected {
            turn,
            prompt_id,
            reason,
            tag: None,
            content,
        })
        .await?;
    }
    Ok(())
}

#[derive(Debug)]
enum ActiveToolEntry {
    Registry {
        index: usize,
        entry: Arc<dyn DynTool>,
        strict: bool,
        defer_loading: bool,
    },
    Departed(DepartedToolSchema),
}

/// 静态直发 + 仅已激活动态工具的零拷贝只读 `ToolDefSource` 视图：
/// - 严格隔离未发现的 `Deferred` 动态工具，不将其混入压缩请求或 token 预算；
/// - 直接借用 `ToolRegistry.schema_arena` 预编码 UTF-8 JSON（`ToolSchemaRef::RawJson`）；
/// - 配套字节规模直接取自 `ToolRegistry` / `ToolSessionState` 冻结预计算值（O(1)，零重复扫描）。
#[derive(Debug)]
pub(crate) struct ActiveCompactionTools {
    registry: Arc<ToolRegistry>,
    first: ActiveToolEntry,
    tail: Box<[ActiveToolEntry]>,
}

impl ActiveCompactionTools {
    #[must_use]
    pub(crate) fn from_session(
        tool_state: &ToolSessionState,
        capability: NativeDeferredCapability,
    ) -> Option<OwnedCompactionTools> {
        let registry = Arc::clone(&tool_state.active_registry);
        let precomputed_wire_bytes = tool_state.active_tools_wire_bytes(capability);
        let mut entries: Vec<ActiveToolEntry> = Vec::new();

        if let Some(key) = tool_state.cached_plan_key
            && key.registry_revision == registry.revision
            && key.deferred_capability == capability
        {
            entries.reserve(tool_state.cached_slots.len());
            for slot in &tool_state.cached_slots {
                match slot.source {
                    ProjectedSlotSource::Registry(raw_idx) => {
                        let idx = raw_idx as usize;
                        if let Some(entry) = registry.entries.get(idx) {
                            entries.push(ActiveToolEntry::Registry {
                                index: idx,
                                entry: Arc::clone(entry),
                                strict: slot.strict,
                                defer_loading: slot.defer_loading == Some(true),
                            });
                        }
                    }
                    ProjectedSlotSource::Departed(dep_idx) => {
                        if let Some((_, departed)) =
                            tool_state.departed_schemas.get_index(dep_idx as usize)
                        {
                            entries.push(ActiveToolEntry::Departed(departed.clone()));
                        }
                    }
                }
            }
        } else {
            entries.reserve(registry.static_tool_indices.len());
            for &raw_idx in &registry.static_tool_indices {
                let idx = raw_idx as usize;
                if let Some(entry) = registry.entries.get(idx) {
                    entries.push(ActiveToolEntry::Registry {
                        index: idx,
                        entry: Arc::clone(entry),
                        strict: false,
                        defer_loading: false,
                    });
                }
            }
            if capability == NativeDeferredCapability::AnthropicDeferLoading {
                for name in &tool_state.discovered_tools {
                    if let Some(idx) = registry.find_index_by_str(name.as_ref()) {
                        if let Some(entry) = registry.entries.get(idx)
                            && entry.descriptor().exposure.is_deferred()
                        {
                            entries.push(ActiveToolEntry::Registry {
                                index: idx,
                                entry: Arc::clone(entry),
                                strict: false,
                                defer_loading: true,
                            });
                        }
                    } else if let Some(departed) = tool_state.departed_schemas.get(name.as_ref()) {
                        entries.push(ActiveToolEntry::Departed(departed.clone()));
                    }
                }
            }
        }

        let mut iter = entries.into_iter();
        let first = iter.next()?;
        let tail: Box<[ActiveToolEntry]> = iter.collect();
        let defs = Arc::new(Self {
            registry,
            first,
            tail,
        });
        Some(OwnedCompactionTools {
            defs,
            precomputed_wire_bytes,
        })
    }

    #[inline]
    fn definition_for<'a>(&'a self, entry: &'a ActiveToolEntry) -> ToolDefinition<'a> {
        match entry {
            ActiveToolEntry::Registry {
                index,
                entry,
                strict,
                defer_loading,
            } => {
                let desc = entry.descriptor();
                let raw_schema = match self.registry.raw_schema_at(*index) {
                    Some(raw) => raw,
                    None => entry.raw_schema_json(),
                };
                let mut def = ToolDefinition::from_raw_schema(
                    &desc.name,
                    Some(desc.description.as_ref()),
                    raw_schema,
                );
                if *strict {
                    def = def.with_strict(true);
                }
                if *defer_loading {
                    def = def.with_defer_loading(true);
                }
                def
            }
            ActiveToolEntry::Departed(departed) => ToolDefinition::from_raw_schema(
                &departed.name,
                Some(departed.description.as_ref()),
                departed.raw_schema_json.as_ref(),
            )
            .with_defer_loading(true),
        }
    }
}

impl ToolDefSource for ActiveCompactionTools {
    #[inline]
    fn tool_len(&self) -> usize {
        1_usize.saturating_add(self.tail.len())
    }

    #[inline]
    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        let entry = match index
            .checked_sub(1)
            .and_then(|tail_pos| self.tail.get(tail_pos))
        {
            Some(found) => found,
            None => &self.first,
        };
        self.definition_for(entry)
    }
}
