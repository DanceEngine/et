//! `AgentLoop` 执行内核公开入口与共享零锁工具函数。

mod agent_loop;
mod observation;
mod recovery;
mod run_turn;
mod sampling;
mod tool_admission;

use crate::{
    config::ActiveModelConfig,
    control::LoopControlCommand,
    deps::{LoopDeps, LoopIo},
    error::LoopError,
    runner::observation::ObservationDispatcher,
    state::LoopEnd,
};
use aelita_compaction::{
    CompactionStrategy, OwnedCompactionSystemPrompt, OwnedCompactionTools,
    OwnedCompactionTransport, util::token::estimate_items_tokens,
};
use aelita_events::{Event, TurnInterruptReason};
use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookContextInjection, HookError, HookErrorSeverity,
};
use aelita_permission::ToolPermission;
use aelita_protocol_serialization::{ToolDefSource, ToolDefinition};
use aelita_tools::{
    DepartedToolSchema, NativeDeferredCapability, ProjectedSlotSource, ToolRegistry, ToolRuntime,
    ToolSessionState,
};
use aelita_types::{
    context::{Context, ConversationItem, InputSource, SyntheticReason, UserItem},
    id::{DurationMs, HookName, InjectionTag, PromptId, Timestamp, ToolName, TurnIndex},
    prompt::{Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, TrustLevel},
    protocol::Usage,
};
use ahash::AHashSet;
use std::{
    collections::VecDeque,
    future::Future,
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(crate) struct TokenEstCache {
    version: u64,
    bpt: u64,
    len: usize,
    tokens: u64,
    valid: bool,
}
impl TokenEstCache {
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }
    pub(crate) fn estimate(&mut self, items: &[ConversationItem], version: u64, bpt: u64) -> u64 {
        let total = if self.valid
            && self.version == version
            && self.bpt == bpt
            && items.len() >= self.len
        {
            let delta = items
                .get(self.len..)
                .map_or(0, |tail| estimate_items_tokens(tail, bpt));
            self.tokens.saturating_add(delta)
        } else {
            estimate_items_tokens(items, bpt)
        };
        *self = Self {
            version,
            bpt,
            len: items.len(),
            tokens: total,
            valid: true,
        };
        total
    }
}

pub(crate) struct LoopScratch {
    pub(crate) hook_name: HookName,
    pub(crate) frozen_system_prompt: Option<OwnedCompactionSystemPrompt>,
    pub(crate) deferred_controls: VecDeque<LoopControlCommand>,
    pub(crate) preempt_target: Option<PromptId>,
    pub(crate) dedup_keys: AHashSet<Arc<str>>,
    pub(crate) body_capacity_hint: usize,
    pub(crate) token_est_cache: TokenEstCache,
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
            token_est_cache: TokenEstCache::default(),
        })
    }
}

#[must_use]
pub(crate) const fn saturating_u32(v: usize) -> u32 {
    if v > u32::MAX as usize {
        u32::MAX
    } else {
        v as u32
    }
}
#[must_use]
pub(crate) const fn saturating_u32_from_u64(v: u64) -> u32 {
    if v > u32::MAX as u64 {
        u32::MAX
    } else {
        v as u32
    }
}
#[must_use]
pub(crate) fn elapsed_ms(start: Instant) -> DurationMs {
    DurationMs::from(start.elapsed())
}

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

pub(crate) fn handle_inflight_control(
    cmd: Option<LoopControlCommand>,
    control_closed: &mut bool,
    deferred_controls: &mut VecDeque<LoopControlCommand>,
    preempt_target: &mut Option<PromptId>,
) -> Option<TurnInterruptReason> {
    match cmd {
        Some(LoopControlCommand::Interrupt { reason }) => Some(reason),
        Some(LoopControlCommand::Preempt { prompt_id }) => {
            *preempt_target = Some(prompt_id);
            Some(TurnInterruptReason::UserAbort)
        }
        Some(deferred) => {
            deferred_controls.push_back(deferred);
            None
        }
        None => {
            *control_closed = true;
            None
        }
    }
}

#[must_use]
pub(crate) fn now_timestamp() -> Timestamp {
    let ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(err) => {
            tracing::warn!(%err, "system clock precedes UNIX_EPOCH; clamping to 0");
            0
        }
    };
    Timestamp::new(ms)
}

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
            if let Some(hook_point) = point.to_event_hook_point() {
                obs.emit_persistable(Event::HookFailed {
                    turn,
                    hook_name: hook_name.clone(),
                    hook_point,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                })
                .await?;
            }
            Ok(T::default())
        }
    }
}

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

async fn push_synthetic_prompt(
    context: &mut Context,
    turn: Option<TurnIndex>,
    reason: SyntheticReason,
    tag: Option<InjectionTag>,
    content: Vec<PromptContent>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    let prompt_id = PromptId::now_v7();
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
            tag,
            content,
        })
        .await?;
    }
    Ok(())
}

#[must_use]
pub(crate) fn owned_compaction_transport_for(m: &ActiveModelConfig) -> OwnedCompactionTransport {
    OwnedCompactionTransport {
        request_path: Some(Arc::from(m.request_path.as_str())),
        extra_headers: m.extra_headers.clone(),
        sampler_options: Some(m.sampler_options.clone()),
    }
}

fn has_effective_prompt_content(content: &[PromptContent]) -> bool {
    content.iter().any(|p| match p {
        PromptContent::Text(t) => !t.as_str().trim().is_empty(),
        _ => true,
    })
}

pub(crate) async fn apply_hook_injections(
    context: &mut Context,
    turn: Option<TurnIndex>,
    injections: impl IntoIterator<Item = HookContextInjection>,
    dedup_keys: &mut AHashSet<Arc<str>>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<usize, LoopError> {
    let mut applied = 0_usize;
    for inj in injections {
        if !has_effective_prompt_content(&inj.content)
            || inj.dedup_key.is_some_and(|k| !dedup_keys.insert(k))
        {
            continue;
        }
        push_synthetic_prompt(context, turn, inj.reason, inj.tag, inj.content, obs).await?;
        applied = applied.saturating_add(1);
    }
    Ok(applied)
}

pub(crate) async fn push_factual_injection(
    context: &mut Context,
    turn: Option<TurnIndex>,
    reason: SyntheticReason,
    text: impl Into<Arc<str>>,
    obs: &mut ObservationDispatcher<'_>,
) -> Result<(), LoopError> {
    push_synthetic_prompt(
        context,
        turn,
        reason,
        None,
        vec![PromptContent::text(text)],
        obs,
    )
    .await
}

#[derive(Debug)]
enum ActiveToolEntry {
    Registry {
        index: u32,
        strict: bool,
        defer_loading: bool,
    },
    Departed(DepartedToolSchema),
}

#[derive(Debug)]
pub(crate) struct ActiveCompactionTools {
    registry: Arc<ToolRegistry>,
    entries: Box<[ActiveToolEntry]>,
    fallback_name: ToolName,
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
                    ProjectedSlotSource::Registry(index)
                        if registry.entries.get(index as usize).is_some() =>
                    {
                        entries.push(ActiveToolEntry::Registry {
                            index,
                            strict: slot.strict,
                            defer_loading: slot.defer_loading == Some(true),
                        });
                    }
                    ProjectedSlotSource::Departed(dep_idx) => {
                        if let Some((_, d)) =
                            tool_state.departed_schemas.get_index(dep_idx as usize)
                        {
                            entries.push(ActiveToolEntry::Departed(d.clone()));
                        }
                    }
                    ProjectedSlotSource::Registry(_) => {}
                }
            }
        } else {
            entries.reserve(registry.static_tool_indices.len());
            for &index in &registry.static_tool_indices {
                if registry.entries.get(index as usize).is_some() {
                    entries.push(ActiveToolEntry::Registry {
                        index,
                        strict: false,
                        defer_loading: false,
                    });
                }
            }
            if capability == NativeDeferredCapability::AnthropicDeferLoading {
                for name in &tool_state.discovered_tools {
                    if let Some(idx) = registry.find_index_by_str(name.as_ref()) {
                        if registry
                            .entries
                            .get(idx)
                            .is_some_and(|e| e.descriptor().exposure.is_deferred())
                            && let Ok(index) = u32::try_from(idx)
                        {
                            entries.push(ActiveToolEntry::Registry {
                                index,
                                strict: false,
                                defer_loading: true,
                            });
                        }
                    } else if let Some(d) = tool_state.departed_schemas.get(name.as_ref()) {
                        entries.push(ActiveToolEntry::Departed(d.clone()));
                    }
                }
            }
        }
        let fallback_name = match entries.first()? {
            ActiveToolEntry::Registry { index, .. } => registry
                .entries
                .get(*index as usize)?
                .descriptor()
                .name
                .clone(),
            ActiveToolEntry::Departed(d) => d.name.clone(),
        };
        Some(OwnedCompactionTools {
            defs: Arc::new(Self {
                registry,
                entries: entries.into_boxed_slice(),
                fallback_name,
            }),
            precomputed_wire_bytes,
        })
    }

    #[inline]
    fn definition_for<'a>(&'a self, entry: &'a ActiveToolEntry) -> ToolDefinition<'a> {
        match entry {
            ActiveToolEntry::Registry {
                index,
                strict,
                defer_loading,
            } => {
                let idx = *index as usize;
                let Some(tool) = self.registry.entries.get(idx) else {
                    return ToolDefinition::from_raw_schema(&self.fallback_name, None, "{}");
                };
                let desc = tool.descriptor();
                let raw = self
                    .registry
                    .raw_schema_at(idx)
                    .unwrap_or_else(|| tool.raw_schema_json());
                let mut def = ToolDefinition::from_raw_schema(
                    &desc.name,
                    Some(desc.description.as_ref()),
                    raw,
                );
                if *strict {
                    def = def.with_strict(true);
                }
                if *defer_loading {
                    def = def.with_defer_loading(true);
                }
                def
            }
            ActiveToolEntry::Departed(d) => ToolDefinition::from_raw_schema(
                &d.name,
                Some(d.description.as_ref()),
                d.raw_schema_json.as_ref(),
            )
            .with_defer_loading(true),
        }
    }
}

impl ToolDefSource for ActiveCompactionTools {
    #[inline]
    fn tool_len(&self) -> usize {
        self.entries.len()
    }
    #[inline]
    fn tool_at(&self, index: usize) -> ToolDefinition<'_> {
        match self.entries.get(index).or_else(|| self.entries.first()) {
            Some(entry) => self.definition_for(entry),
            None => ToolDefinition::from_raw_schema(&self.fallback_name, None, "{}"),
        }
    }
}
