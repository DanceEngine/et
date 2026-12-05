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

use aelita_compaction::CompactionStrategy;
use aelita_events::Event;
use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookContextInjection, HookError, HookErrorSeverity,
};
use aelita_permission::ToolPermission;
use aelita_tools::{ToolRegistry, ToolRuntime};
use aelita_types::basic_types::ToolSpec;
use aelita_types::context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem};
use aelita_types::id::{DurationMs, HookName, PromptId, Timestamp, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, TrustLevel};
use aelita_types::protocol::Usage;
use ahash::AHashSet;
use serde_json::Value;

use crate::control::LoopControlCommand;
use crate::deps::{LoopDeps, LoopIo};
use crate::error::LoopError;
use crate::runner::observation::ObservationDispatcher;
use crate::state::LoopEnd;

/// 主循环单所有权栈上暂存区（退出时自动随栈析构释放）。
pub(crate) struct LoopScratch {
    pub(crate) deferred_controls: VecDeque<LoopControlCommand>,
    pub(crate) preempt_target: Option<PromptId>,
    pub(crate) dedup_keys: AHashSet<Arc<str>>,
    pub(crate) body_capacity_hint: usize,
}

impl LoopScratch {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            deferred_controls: VecDeque::new(),
            preempt_target: None,
            dedup_keys: AHashSet::new(),
            body_capacity_hint: 16 * 1024,
        }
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
    hook_name: &str,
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
                let name = match HookName::try_new(Arc::<str>::from(hook_name)) {
                    Ok(valid) => Ok(valid),
                    Err(name_err) => {
                        tracing::warn!(
                            %name_err,
                            raw_name = hook_name,
                            "hook returned invalid blank name; substituting fallback identifier for HookFailed event"
                        );
                        HookName::try_new(Arc::<str>::from("unnamed_hook"))
                    }
                };
                if let Ok(hook_name) = name {
                    obs.emit_persistable(Event::HookFailed {
                        turn,
                        hook_name,
                        hook_point: event_point,
                        failure: err.failure_kind(),
                        message: Arc::from(err.to_string()),
                    })
                    .await?;
                }
            }
            Ok(T::default())
        }
    }
}

/// 处置仅观测型 Hook 调用结果（无业务决策载荷返回；`Fatal` 立即向上传播，非致命经 `Event::HookFailed` 留痕）。
pub(crate) async fn handle_observe_hook_result<T>(
    result: Result<T, HookError>,
    hook_name: &str,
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

/// 冷路径辅助：从不可变 `ToolRegistry` 提取非隐藏工具的 `ToolSpec` 列表（仅压缩/预压缩调用）。
#[must_use]
pub(crate) fn collect_tool_specs(registry: &ToolRegistry) -> Vec<ToolSpec> {
    let mut specs = Vec::with_capacity(registry.entries.len());
    for (idx, entry) in registry.entries.iter().enumerate() {
        let desc = entry.descriptor();
        if desc.exposure.is_hidden() {
            continue;
        }
        let Some(raw) = registry.raw_schema_at(idx) else {
            tracing::warn!(
                tool_name = %desc.name,
                "missing pre-encoded tool schema while collecting ToolSpec"
            );
            continue;
        };
        let parameters = match serde_json::from_str::<Value>(raw) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    tool_name = %desc.name,
                    error = %err,
                    "failed to parse pre-encoded tool schema while collecting ToolSpec"
                );
                continue;
            }
        };
        specs.push(ToolSpec {
            name: desc.name.clone(),
            description: Some(Arc::clone(&desc.description)),
            parameters,
        });
    }
    specs
}

/// O(1) 引用计数浅拷贝 `SystemPrompt` 段落切片包装为 `Arc<SystemPrompt>`（供 `try_start_prefire` 后台任务持有）。
#[must_use]
pub(crate) fn clone_system_prompt_arc(
    system_prompt: Option<&SystemPrompt>,
) -> Option<Arc<SystemPrompt>> {
    system_prompt.map(|sp| Arc::new(SystemPrompt::new(Arc::clone(&sp.segments))))
}
