//! 单所有权流式三层工具准入（`PreToolUse -> ToolPermission -> JoinSet Ask -> TurnToolExecutor`）、
//! 严格单工具 `Defer` 边界、1:1 邻接回写与中断抢救。

use crate::{
    control::{LoopControlCommand, LoopControlReceiver},
    error::LoopError,
    runner::{
        apply_hook_injections, elapsed_ms, handle_hook_result, handle_inflight_control,
        now_timestamp, observation::ObservationDispatcher, saturating_u32,
    },
};
use aelita_events::{
    ApprovalStage, Event, PermissionActor, PermissionDecision, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, BatchToolSummary, CoreHookPoint, HookContextInjection,
    PermissionRequestDecision, PermissionRequestHookContext, PostToolBatchAction,
    PostToolBatchContext, PostToolUseContext, PostToolUseDecision, PostToolUseFailureContext,
    PreToolUseAction, PreToolUseContext, ToolCallDenyContext, validate_post_tool_replacement,
};
use aelita_permission::{
    AdmissionDecision, AnswerResolution, PendingAsk, PermissionAnswer, PermissionCheckRequest,
    PermissionRequest, PermissionRequestSender, ToolPermission,
};
use aelita_tools::{
    DeferredToolOutcome, ServiceMap, ToolBatchOutcome, ToolDescriptor, ToolRegistry,
    ToolResultStatus, TurnBatchTail, TurnToolExecutor, TurnToolExecutorExt,
};
use aelita_types::{
    basic_types::{ContentBlock, Text, Thinking, ToolDenialSource, ToolInput, ToolUse},
    context::{
        AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
        UserItem,
    },
    id::{
        DurationMs, HookName, ModelId, PromptId, ResponseId, SessionId, ToolCallId, ToolName,
        TurnIndex,
    },
    prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel},
    protocol::{ReasoningEffort, Usage},
};
use ahash::{AHashMap, AHashSet};
use serde_json::{Map, Value};
use std::{collections::VecDeque, mem, pin::Pin, sync::Arc, time::Instant};
use tokio::{
    sync::{mpsc::error::TrySendError, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

const CALL_INDEX_THRESHOLD: usize = 16;

pub(crate) struct AskReply {
    pub(crate) slot_ordinal: u32,
    pub(crate) pending: PendingAsk,
    pub(crate) exec_call: ToolUse,
    pub(crate) answer: PermissionAnswer,
}

struct DeferredCandidate {
    slot_idx: usize,
    reason: Option<Arc<str>>,
}

enum SlotPhase {
    PendingApproval,
    DeferredCandidate,
    ReadyToDispatch(ToolUse),
    Dispatched {
        started_at: Instant,
    },
    Rejected {
        status: ToolResultStatus,
        item: ToolResultItem,
    },
    Executed {
        status: ToolResultStatus,
        item: ToolResultItem,
        duration_ms: DurationMs,
    },
    DeferredByHook {
        placeholder: ToolResultItem,
    },
    DeferredFromExecutor(Box<DeferredToolOutcome>),
}

struct ToolSlotRecord {
    ordinal: u32,
    original_call: ToolUse,
    effective_input: Option<ToolInput>,
    registry_index: Option<usize>,
    phase: SlotPhase,
}

#[derive(Clone, Copy)]
struct CallView<'a> {
    ordinal: u32,
    id: &'a ToolCallId,
    name: &'a ToolName,
    desc: Option<&'a ToolDescriptor>,
}

pub(crate) struct BatchSettlement {
    pub(crate) deferred: Option<Box<DeferredToolOutcome>>,
    pub(crate) hook_abort_reason: Option<Arc<str>>,
    pub(crate) tools_signal_stop: bool,
}

pub(crate) struct AdmissionEnv<'a, 'obs, H: AgentLoopHook + ?Sized, P: ToolPermission + ?Sized> {
    pub(crate) hooks: &'a mut H,
    pub(crate) hook_name: &'a HookName,
    pub(crate) permission: &'a mut P,
    pub(crate) permission_tx: Option<&'a PermissionRequestSender>,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
    pub(crate) turn_token: &'a CancellationToken,
    pub(crate) batch_token: &'a CancellationToken,
    pub(crate) ask_token: &'a CancellationToken,
    pub(crate) control_rx: &'a mut LoopControlReceiver,
    pub(crate) control_closed: &'a mut bool,
    pub(crate) deferred_controls: &'a mut VecDeque<LoopControlCommand>,
    pub(crate) preempt_target: &'a mut Option<PromptId>,
    pub(crate) received_usage: Usage,
}

pub(crate) struct FinalizeEnv<'a, 'obs, H: AgentLoopHook + ?Sized> {
    pub(crate) context: &'a mut Context,
    pub(crate) hooks: &'a mut H,
    pub(crate) hook_name: &'a HookName,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
    pub(crate) dedup_keys: &'a mut AHashSet<Arc<str>>,
    pub(crate) received_usage: Usage,
}

pub(crate) enum AssistantCommitState<'a> {
    Committed {
        ordered_ids: &'a [ToolCallId],
    },
    Uncommitted {
        partial_text: String,
        partial_thinking: String,
        model_id: &'a ModelId,
        reasoning_effort: ReasoningEffort,
    },
}

pub(crate) struct SalvageEnv<'a, 'obs, P: ToolPermission + ?Sized> {
    pub(crate) ask_token: &'a CancellationToken,
    pub(crate) batch_token: &'a CancellationToken,
    pub(crate) context: &'a mut Context,
    pub(crate) permission: &'a mut P,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
}

pub(crate) struct ToolAdmissionState {
    session_id: SessionId,
    turn: TurnIndex,
    registry: Arc<ToolRegistry>,
    services: Arc<ServiceMap>,
    slots: Vec<ToolSlotRecord>,
    call_index: Option<AHashMap<ToolCallId, usize>>,
    exec_to_slot: Vec<usize>,
    next_dispatch_slot: usize,
    pub(crate) in_flight_exec: usize,
    pub(crate) ask_join_set: JoinSet<AskReply>,
    deferred_candidates: VecDeque<DeferredCandidate>,
    deferred_injections: Vec<HookContextInjection>,
    deferred_followup_items: Vec<UserItem>,
    pub(crate) ends_turn_interrupt: Option<TurnInterruptReason>,
    any_denied: bool,
}

impl ToolAdmissionState {
    #[must_use]
    pub(crate) fn new(
        session_id: SessionId,
        turn: TurnIndex,
        registry: Arc<ToolRegistry>,
        services: Arc<ServiceMap>,
    ) -> Self {
        Self {
            session_id,
            turn,
            registry,
            services,
            slots: Vec::new(),
            call_index: None,
            exec_to_slot: Vec::new(),
            next_dispatch_slot: 0,
            in_flight_exec: 0,
            ask_join_set: JoinSet::new(),
            deferred_candidates: VecDeque::new(),
            deferred_injections: Vec::new(),
            deferred_followup_items: Vec::new(),
            ends_turn_interrupt: None,
            any_denied: false,
        }
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[must_use]
    pub(crate) fn dispatched_tool_count(&self) -> usize {
        self.exec_to_slot.len()
    }

    #[must_use]
    pub(crate) fn contains_call_id(&self, id: &ToolCallId) -> bool {
        match self.call_index.as_ref() {
            Some(map) => map.contains_key(id),
            None => self.slots.iter().any(|s| s.original_call.id == *id),
        }
    }

    fn push_slot(&mut self, record: ToolSlotRecord) -> usize {
        let idx = self.slots.len();
        if let Some(map) = self.call_index.as_mut() {
            let _prev = map.insert(record.original_call.id.clone(), idx);
        } else if idx >= CALL_INDEX_THRESHOLD {
            let mut map = AHashMap::with_capacity(idx + 16);
            for (i, s) in self.slots.iter().enumerate() {
                let _prev = map.insert(s.original_call.id.clone(), i);
            }
            let _prev = map.insert(record.original_call.id.clone(), idx);
            self.call_index = Some(map);
        }
        self.slots.push(record);
        idx
    }

    pub(crate) async fn admit_tool_call<
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    >(
        &mut self,
        original_call: ToolUse,
        context: &Context,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError> {
        if self.contains_call_id(&original_call.id) {
            return Ok(());
        }

        let ordinal = saturating_u32(self.slots.len());
        let unwrapped = resolve_use_tool_target(&self.registry, &original_call);
        let registry_index = unwrapped
            .as_ref()
            .map(|(i, _)| *i)
            .or_else(|| self.registry.find_index_by_str(original_call.name.as_str()));

        if let Some(reason) = self.ends_turn_interrupt {
            let item = ToolResultItem::deny(
                original_call.id.clone(),
                ToolDenialSource::Cancelled,
                &format!("turn ended by prior denial ({reason:?})"),
            );
            self.any_denied = true;
            let _i = self.push_slot(ToolSlotRecord {
                ordinal,
                original_call,
                effective_input: unwrapped.map(|(_, inp)| inp),
                registry_index,
                phase: SlotPhase::Rejected {
                    status: ToolResultStatus::Cancelled,
                    item,
                },
            });
            return Ok(());
        }

        let Some(reg_idx) = registry_index else {
            let _i = self.push_slot(ToolSlotRecord {
                ordinal,
                original_call: original_call.clone(),
                effective_input: None,
                registry_index: None,
                phase: SlotPhase::ReadyToDispatch(original_call),
            });
            self.pump_dispatches(executor);
            return Ok(());
        };

        let registry = Arc::clone(&self.registry);
        let Some(tool_entry) = registry.entries.get(reg_idx) else {
            return Ok(());
        };
        let descriptor = tool_entry.descriptor();
        let is_unwrapped = unwrapped.is_some();
        let unwrapped_input = unwrapped.map(|(_, inp)| inp);
        let eff_name = effective_tool_name(&original_call.name, Some(descriptor));
        let pre_input = unwrapped_input.as_ref().unwrap_or(&original_call.input);

        let pre_res = env
            .hooks
            .on_pre_tool_use(PreToolUseContext {
                session_id: self.session_id,
                turn: self.turn,
                tool_call_id: &original_call.id,
                tool_name: eff_name,
                ordinal,
                descriptor,
                raw_arguments: if is_unwrapped {
                    None
                } else {
                    original_call.raw_arguments.as_deref()
                },
                input: pre_input,
                context,
                subagent: None,
                services: &self.services,
            })
            .await;
        let pre_outcome = handle_hook_result(
            pre_res,
            env.hook_name,
            CoreHookPoint::PreToolUse,
            Some(self.turn),
            env.received_usage,
            env.obs,
        )
        .await?;
        self.deferred_injections
            .extend(pre_outcome.additional_context);

        let view = CallView {
            ordinal,
            id: &original_call.id,
            name: eff_name,
            desc: Some(descriptor),
        };
        let (exec_call, effective_input, hook_ask) = match pre_outcome.action {
            PreToolUseAction::Proceed => (original_call.clone(), unwrapped_input, None),
            PreToolUseAction::Rewrite(r) => (
                build_rewritten_exec(&original_call, is_unwrapped, eff_name, &r),
                Some(r),
                None,
            ),
            PreToolUseAction::Ask {
                reason,
                rewritten_input,
            } => match rewritten_input {
                Some(r) => (
                    build_rewritten_exec(&original_call, is_unwrapped, eff_name, &r),
                    Some(r),
                    Some(reason),
                ),
                None => (original_call.clone(), unwrapped_input, Some(reason)),
            },
            PreToolUseAction::Deny { reason, ends_turn } => {
                let phase = self
                    .settle_denial(
                        view,
                        pre_input,
                        None,
                        ToolDenialSource::Hook,
                        ToolResultStatus::Denied,
                        reason,
                        ends_turn.then_some(TurnInterruptReason::HookAborted),
                        env,
                    )
                    .await?;
                let _i = self.push_slot(ToolSlotRecord {
                    ordinal,
                    original_call,
                    effective_input: unwrapped_input,
                    registry_index: Some(reg_idx),
                    phase,
                });
                self.pump_dispatches(executor);
                return Ok(());
            }
            PreToolUseAction::Defer { reason } => {
                let idx = self.push_slot(ToolSlotRecord {
                    ordinal,
                    original_call,
                    effective_input: unwrapped_input,
                    registry_index: Some(reg_idx),
                    phase: SlotPhase::DeferredCandidate,
                });
                self.deferred_candidates.push_back(DeferredCandidate {
                    slot_idx: idx,
                    reason,
                });
                return Ok(());
            }
        };

        let phase = self
            .evaluate_permission(
                view,
                exec_call,
                effective_input.as_ref(),
                hook_ask.as_deref(),
                context,
                env,
            )
            .await?;
        let _i = self.push_slot(ToolSlotRecord {
            ordinal,
            original_call,
            effective_input,
            registry_index: Some(reg_idx),
            phase,
        });
        self.pump_dispatches(executor);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_permission<H: AgentLoopHook + ?Sized, P: ToolPermission + Send + ?Sized>(
        &mut self,
        view: CallView<'_>,
        exec_call: ToolUse,
        effective_input: Option<&ToolInput>,
        hook_ask: Option<&str>,
        context: &Context,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError> {
        let unwrapped_perm_call = (exec_call.name != *view.name).then(|| ToolUse {
            id: exec_call.id.clone(),
            name: view.name.clone(),
            input: effective_input.unwrap_or(&exec_call.input).clone(),
            raw_arguments: None,
            cache_control: None,
        });
        let perm_tu = unwrapped_perm_call.as_ref().unwrap_or(&exec_call);
        let perm_emits_same = env
            .obs
            .sender()
            .is_some_and(|tx| env.permission.emits_observation_to(tx));

        let decision = env
            .permission
            .request_tool_call(PermissionCheckRequest {
                turn: self.turn,
                ordinal: view.ordinal,
                tool_use: perm_tu,
                descriptor: view.desc,
                context,
                services: &self.services,
                hook_ask,
                cancel: env.batch_token,
            })
            .await;

        match decision {
            AdmissionDecision::Failed { source } => Err(LoopError::Permission {
                source,
                received_usage: env.received_usage,
            }),
            AdmissionDecision::Allow { actor } => {
                if !perm_emits_same {
                    env.obs
                        .emit_persistable(Event::ToolPermissionDecided {
                            turn: self.turn,
                            tool_call_id: view.id.clone(),
                            tool_name: view.name.clone(),
                            ordinal: view.ordinal,
                            actor,
                            decision: PermissionDecision::AllowOnce,
                            reason: None,
                        })
                        .await?;
                }
                Ok(SlotPhase::ReadyToDispatch(exec_call))
            }
            AdmissionDecision::Deny { why, ends_turn } => {
                self.settle_denial(
                    view,
                    &perm_tu.input,
                    (!perm_emits_same).then_some(PermissionActor::Policy),
                    ToolDenialSource::PermissionCheck,
                    ToolResultStatus::Denied,
                    Arc::from(why),
                    ends_turn.then_some(TurnInterruptReason::PermissionRejected),
                    env,
                )
                .await
            }
            AdmissionDecision::Ask { pending, prompt } => {
                let hook_allow_forbidden = view.desc.is_some_and(|d| d.requires_user_interaction)
                    || hook_ask.is_some()
                    || pending.forbids_hook_allow();
                let hook_decision = if let Some(desc) = view.desc {
                    let res = env
                        .hooks
                        .on_permission_request(PermissionRequestHookContext {
                            session_id: self.session_id,
                            turn: self.turn,
                            tool_call_id: view.id,
                            tool_name: view.name,
                            ordinal: view.ordinal,
                            descriptor: desc,
                            input: &perm_tu.input,
                            context,
                            hook_allow_forbidden,
                            subagent: None,
                            services: &self.services,
                        })
                        .await;
                    handle_hook_result(
                        res,
                        env.hook_name,
                        CoreHookPoint::PermissionRequest,
                        Some(self.turn),
                        env.received_usage,
                        env.obs,
                    )
                    .await?
                    .decision
                } else {
                    PermissionRequestDecision::NoDecision
                };

                let perm_input = unwrapped_perm_call.map(|c| c.input);
                match hook_decision {
                    PermissionRequestDecision::Allow if !hook_allow_forbidden => {
                        let res = record_answer(pending, PermissionAnswer::AllowOnce, env).await?;
                        self.apply_resolution(
                            view,
                            exec_call,
                            perm_input.as_ref(),
                            PermissionActor::Hook,
                            PermissionDecision::AllowOnce,
                            perm_emits_same,
                            res,
                            env,
                        )
                        .await
                    }
                    PermissionRequestDecision::Deny { reason, ends_turn } => {
                        let ans = PermissionAnswer::Deny {
                            feedback: Some(reason.as_ref().to_owned()),
                            ends_turn,
                        };
                        let res = record_answer(pending, ans, env).await?;
                        self.apply_resolution(
                            view,
                            exec_call,
                            perm_input.as_ref(),
                            PermissionActor::Hook,
                            PermissionDecision::Deny,
                            perm_emits_same,
                            res,
                            env,
                        )
                        .await
                    }
                    PermissionRequestDecision::NoDecision | PermissionRequestDecision::Allow => {
                        let Some(perm_tx) = env.permission_tx else {
                            let ans = PermissionAnswer::Deny {
                                feedback: Some(
                                    "no interactive approval channel configured".to_owned(),
                                ),
                                ends_turn: false,
                            };
                            let res = record_answer(pending, ans, env).await?;
                            return self
                                .apply_resolution(
                                    view,
                                    exec_call,
                                    perm_input.as_ref(),
                                    PermissionActor::Policy,
                                    PermissionDecision::Deny,
                                    perm_emits_same,
                                    res,
                                    env,
                                )
                                .await;
                        };
                        if !perm_emits_same {
                            env.obs
                                .emit_persistable(Event::ToolPermissionRequested {
                                    turn: self.turn,
                                    tool_call_id: view.id.clone(),
                                    tool_name: view.name.clone(),
                                    ordinal: view.ordinal,
                                    input: perm_input.as_ref().unwrap_or(&exec_call.input).clone(),
                                    stage: ApprovalStage::HumanApproval,
                                    summary: Some(Arc::clone(&prompt.title)),
                                })
                                .await?;
                        }
                        let (respond_to, answer_rx) = oneshot::channel::<PermissionAnswer>();
                        let req = PermissionRequest {
                            turn: self.turn,
                            tool_call_id: view.id.clone(),
                            tool_name: view.name.clone(),
                            ordinal: view.ordinal,
                            prompt: *prompt,
                            respond_to,
                        };
                        match send_permission_request(perm_tx, req, env).await {
                            Ok(()) => {}
                            Err(Some(reason)) => {
                                if let Err(err) = env
                                    .permission
                                    .record_answer(
                                        pending,
                                        PermissionAnswer::Cancel,
                                        env.batch_token,
                                    )
                                    .await
                                {
                                    tracing::warn!(error = %err, "record_answer(Cancel) failed on permission_tx interrupt");
                                }
                                env.obs
                                    .emit_persistable(Event::ToolApprovalWithdrawn {
                                        turn: self.turn,
                                        tool_call_id: view.id.clone(),
                                        tool_name: view.name.clone(),
                                        ordinal: view.ordinal,
                                        reason,
                                    })
                                    .await?;
                                self.ends_turn_interrupt = Some(reason);
                                env.batch_token.cancel();
                                return Ok(SlotPhase::Rejected {
                                    status: ToolResultStatus::Cancelled,
                                    item: ToolResultItem::deny(
                                        view.id.clone(),
                                        ToolDenialSource::Cancelled,
                                        "approval interrupted before delivery to permission channel",
                                    ),
                                });
                            }
                            Err(None) => {
                                let res =
                                    record_answer(pending, PermissionAnswer::Cancel, env).await?;
                                return self
                                    .apply_resolution(
                                        view,
                                        exec_call,
                                        perm_input.as_ref(),
                                        PermissionActor::Policy,
                                        PermissionDecision::Deny,
                                        perm_emits_same,
                                        res,
                                        env,
                                    )
                                    .await;
                            }
                        }
                        let (ask_cancel, slot_ordinal) = (env.ask_token.clone(), view.ordinal);
                        self.ask_join_set.spawn(async move {
                            let answer = tokio::select! {
                                biased;
                                () = ask_cancel.cancelled() => PermissionAnswer::Cancel,
                                res = answer_rx => match res { Ok(ans) => ans, Err(_) => PermissionAnswer::Cancel },
                            };
                            AskReply { slot_ordinal, pending, exec_call, answer }
                        });
                        Ok(SlotPhase::PendingApproval)
                    }
                }
            }
        }
    }

    pub(crate) async fn handle_ask_reply<
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    >(
        &mut self,
        reply: AskReply,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError> {
        let slot_idx = reply.slot_ordinal as usize;
        let Some((ordinal, reg_idx, id, orig_name, eff_input)) =
            self.slots.get(slot_idx).and_then(|s| {
                matches!(s.phase, SlotPhase::PendingApproval).then(|| {
                    (
                        s.ordinal,
                        s.registry_index,
                        s.original_call.id.clone(),
                        s.original_call.name.clone(),
                        s.effective_input.clone(),
                    )
                })
            })
        else {
            return Ok(());
        };
        let perm_emits_same = env
            .obs
            .sender()
            .is_some_and(|tx| env.permission.emits_observation_to(tx));
        let decision = match &reply.answer {
            PermissionAnswer::AllowOnce => PermissionDecision::AllowOnce,
            PermissionAnswer::AllowSession { .. } => PermissionDecision::AllowSession,
            PermissionAnswer::AllowAlways { .. } => PermissionDecision::AllowAlways,
            PermissionAnswer::Deny { .. } | PermissionAnswer::Cancel => PermissionDecision::Deny,
        };
        let resolution = record_answer(reply.pending, reply.answer, env).await?;
        let registry = Arc::clone(&self.registry);
        let desc = reg_idx
            .and_then(|i| registry.entries.get(i))
            .map(|t| t.descriptor());
        let view = CallView {
            ordinal,
            id: &id,
            name: effective_tool_name(&orig_name, desc),
            desc,
        };
        let phase = self
            .apply_resolution(
                view,
                reply.exec_call,
                eff_input.as_ref(),
                PermissionActor::User,
                decision,
                perm_emits_same,
                resolution,
                env,
            )
            .await?;
        if let Some(slot) = self.slots.get_mut(slot_idx) {
            slot.phase = phase;
        }
        self.pump_dispatches(executor);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_resolution<H: AgentLoopHook + ?Sized, P: ToolPermission + Send + ?Sized>(
        &mut self,
        view: CallView<'_>,
        exec_call: ToolUse,
        eff_input: Option<&ToolInput>,
        actor: PermissionActor,
        allow_decision: PermissionDecision,
        perm_emits_same: bool,
        resolution: AnswerResolution,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError> {
        let input = eff_input.unwrap_or(&exec_call.input);
        match resolution {
            AnswerResolution::Allowed => {
                if !perm_emits_same {
                    env.obs
                        .emit_persistable(Event::ToolPermissionDecided {
                            turn: self.turn,
                            tool_call_id: view.id.clone(),
                            tool_name: view.name.clone(),
                            ordinal: view.ordinal,
                            actor,
                            decision: allow_decision,
                            reason: None,
                        })
                        .await?;
                }
                Ok(SlotPhase::ReadyToDispatch(exec_call))
            }
            AnswerResolution::Denied { why, ends_turn } => {
                let source = match actor {
                    PermissionActor::User => ToolDenialSource::User,
                    PermissionActor::Hook => ToolDenialSource::Hook,
                    PermissionActor::Policy | PermissionActor::Reviewer => {
                        ToolDenialSource::PermissionCheck
                    }
                };
                self.settle_denial(
                    view,
                    input,
                    (!perm_emits_same).then_some(actor),
                    source,
                    ToolResultStatus::Denied,
                    Arc::from(why),
                    ends_turn.then_some(TurnInterruptReason::PermissionRejected),
                    env,
                )
                .await
            }
            AnswerResolution::Cancelled { why } => {
                self.settle_denial(
                    view,
                    input,
                    Some(actor),
                    ToolDenialSource::Cancelled,
                    ToolResultStatus::Cancelled,
                    Arc::from(why),
                    None,
                    env,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn settle_denial<H: AgentLoopHook + ?Sized, P: ToolPermission + Send + ?Sized>(
        &mut self,
        view: CallView<'_>,
        input: &ToolInput,
        permission_actor: Option<PermissionActor>,
        source: ToolDenialSource,
        status: ToolResultStatus,
        reason: Arc<str>,
        interrupt_on_end: Option<TurnInterruptReason>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError> {
        self.any_denied = true;
        if let Some(actor) = permission_actor {
            env.obs
                .emit_persistable(Event::ToolPermissionDecided {
                    turn: self.turn,
                    tool_call_id: view.id.clone(),
                    tool_name: view.name.clone(),
                    ordinal: view.ordinal,
                    actor,
                    decision: PermissionDecision::Deny,
                    reason: Some(Arc::clone(&reason)),
                })
                .await?;
        }
        env.obs
            .emit_persistable(Event::ToolCallDenied {
                turn: self.turn,
                tool_call_id: view.id.clone(),
                tool_name: view.name.clone(),
                ordinal: view.ordinal,
                input: input.clone(),
                source,
                reason: Arc::clone(&reason),
            })
            .await?;
        if let Some(desc) = view.desc {
            let res = env
                .hooks
                .on_tool_call_deny(ToolCallDenyContext {
                    session_id: self.session_id,
                    turn: self.turn,
                    tool_call_id: view.id,
                    tool_name: view.name,
                    ordinal: view.ordinal,
                    descriptor: desc,
                    input,
                    source,
                    reason: reason.as_ref(),
                    subagent: None,
                    services: &self.services,
                })
                .await;
            let outcome = handle_hook_result(
                res,
                env.hook_name,
                CoreHookPoint::ToolCallDeny,
                Some(self.turn),
                env.received_usage,
                env.obs,
            )
            .await?;
            self.deferred_injections.extend(outcome.additional_context);
        }
        if let Some(interrupt) = interrupt_on_end {
            self.ends_turn_interrupt = Some(interrupt);
            env.batch_token.cancel();
        }
        Ok(SlotPhase::Rejected {
            status,
            item: ToolResultItem::deny(view.id.clone(), source, reason.as_ref()),
        })
    }

    fn is_slot_concurrency_safe(&self, idx: usize) -> bool {
        self.slots
            .get(idx)
            .and_then(|s| {
                let inp = s.effective_input.as_ref().unwrap_or(&s.original_call.input);
                Some(
                    self.registry
                        .entries
                        .get(s.registry_index?)?
                        .is_concurrency_safe(
                            s.effective_input
                                .is_none()
                                .then_some(s.original_call.raw_arguments.as_deref())
                                .flatten(),
                            inp,
                        ),
                )
            })
            .unwrap_or(false)
    }

    pub(crate) fn pump_dispatches<E: TurnToolExecutor + Unpin>(
        &mut self,
        executor: &mut Pin<&mut E>,
    ) {
        if self.ends_turn_interrupt.is_some() {
            return;
        }
        for idx in self.next_dispatch_slot..self.slots.len() {
            if !self
                .slots
                .get(idx)
                .is_some_and(|s| matches!(s.phase, SlotPhase::ReadyToDispatch(_)))
            {
                continue;
            }
            let (conc_safe, cur_path) = (
                self.is_slot_concurrency_safe(idx),
                self.slots.get(idx).and_then(slot_target_path),
            );
            let blocked = (self.next_dispatch_slot..idx).any(|prev| {
                let Some(ps) = self.slots.get(prev).filter(|ps| {
                    matches!(
                        ps.phase,
                        SlotPhase::PendingApproval
                            | SlotPhase::DeferredCandidate
                            | SlotPhase::ReadyToDispatch(_)
                    )
                }) else {
                    return false;
                };
                !conc_safe
                    || (!self.is_slot_concurrency_safe(prev)
                        && match (slot_target_path(ps), cur_path) {
                            (Some(a), Some(b)) => paths_overlap(a, b),
                            (None, Some(_)) => true,
                            _ => false,
                        })
            });
            if !blocked
                && let Some(slot) = self.slots.get_mut(idx)
                && let SlotPhase::ReadyToDispatch(exec_call) = mem::replace(
                    &mut slot.phase,
                    SlotPhase::Dispatched {
                        started_at: Instant::now(),
                    },
                )
            {
                self.exec_to_slot.push(idx);
                self.in_flight_exec = self.in_flight_exec.saturating_add(1);
                executor.as_mut().push_call(exec_call);
            }
        }
        while self.slots.get(self.next_dispatch_slot).is_some_and(|s| {
            !matches!(
                s.phase,
                SlotPhase::PendingApproval
                    | SlotPhase::DeferredCandidate
                    | SlotPhase::ReadyToDispatch(_)
            )
        }) {
            self.next_dispatch_slot = self.next_dispatch_slot.saturating_add(1);
        }
    }

    pub(crate) fn record_executor_outcome(&mut self, outcome: ToolBatchOutcome) {
        self.in_flight_exec = self.in_flight_exec.saturating_sub(1);
        match outcome {
            ToolBatchOutcome::Result {
                ordinal: exec_ord,
                status,
                item,
            } => {
                let Some(&slot_idx) = self.exec_to_slot.get(exec_ord as usize) else {
                    return;
                };
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    let duration_ms = match &slot.phase {
                        SlotPhase::Dispatched { started_at } => elapsed_ms(*started_at),
                        _ => DurationMs::new(0),
                    };
                    slot.phase = SlotPhase::Executed {
                        status,
                        item,
                        duration_ms,
                    };
                }
            }
            ToolBatchOutcome::Deferred(deferred) => {
                if let Some(&slot_idx) = self.exec_to_slot.get(deferred.ordinal as usize)
                    && let Some(slot) = self.slots.get_mut(slot_idx)
                {
                    slot.phase = SlotPhase::DeferredFromExecutor(deferred);
                }
            }
        }
    }

    /// 撤回全部挂起审批；先完成全部状态回写再视 `best_effort` 决定是否向上返回观测关闭错误（TA-1b）。
    pub(crate) async fn withdraw_pending_asks<P: ToolPermission + Send + ?Sized>(
        &mut self,
        reason: TurnInterruptReason,
        best_effort: bool,
        ask_token: &CancellationToken,
        batch_token: &CancellationToken,
        permission: &mut P,
        obs: &mut ObservationDispatcher<'_>,
    ) -> Result<(), LoopError> {
        ask_token.cancel();
        let registry = Arc::clone(&self.registry);
        let mut first_obs_err: Option<LoopError> = None;
        while let Some(res) = self.ask_join_set.join_next().await {
            match res {
                Ok(reply) => {
                    if let Err(err) = permission
                        .record_answer(reply.pending, PermissionAnswer::Cancel, batch_token)
                        .await
                    {
                        tracing::warn!(error = %err, slot_ordinal = reply.slot_ordinal, "record_answer(Cancel) failed during ask withdrawal");
                    }
                    if let Some(slot) = self.slots.get_mut(reply.slot_ordinal as usize) {
                        withdraw_slot(
                            self.turn,
                            &registry,
                            slot,
                            reason,
                            "approval withdrawn due to stream discard or turn interruption",
                            obs,
                            &mut first_obs_err,
                        )
                        .await;
                    }
                }
                Err(err) => tracing::warn!(%err, "ask task join error during withdrawal"),
            }
        }
        for slot in &mut self.slots {
            withdraw_slot(
                self.turn,
                &registry,
                slot,
                reason,
                "approval task exited unexpectedly before completion",
                obs,
                &mut first_obs_err,
            )
            .await;
        }
        if let Some(err) = first_obs_err {
            if best_effort {
                tracing::debug!(error = %err, "best-effort ask withdrawal observed closed channel");
            } else {
                return Err(err);
            }
        }
        Ok(())
    }

    pub(crate) async fn resolve_deferred_candidates<
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    >(
        &mut self,
        context: &Context,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError> {
        let total = self.slots.len();
        while let Some(cand) = self.deferred_candidates.pop_front() {
            let slot_idx = cand.slot_idx;
            if total == 1 {
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    let text = match cand.reason.as_deref() {
                        Some(r) if !r.trim().is_empty() => {
                            format!("[tool execution deferred: {r}]")
                        }
                        _ => "[tool execution deferred]".to_owned(),
                    };
                    slot.phase = SlotPhase::DeferredByHook {
                        placeholder: ToolResultItem::ok_text(slot.original_call.id.clone(), text),
                    };
                }
                continue;
            }
            let Some((ordinal, reg_idx, id, orig_name, exec_call, eff_input)) = self.slots.get(slot_idx).map(|s| {
                tracing::warn!(turn = self.turn.into_inner(), ordinal = s.ordinal, tool_name = %s.original_call.name, total_tools = total, "PreToolUse::Defer downgraded");
                (s.ordinal, s.registry_index, s.original_call.id.clone(), s.original_call.name.clone(), s.original_call.clone(), s.effective_input.clone())
            }) else { continue; };
            let registry = Arc::clone(&self.registry);
            let desc = reg_idx
                .and_then(|i| registry.entries.get(i))
                .map(|t| t.descriptor());
            let view = CallView {
                ordinal,
                id: &id,
                name: effective_tool_name(&orig_name, desc),
                desc,
            };
            let phase = self
                .evaluate_permission(view, exec_call, eff_input.as_ref(), None, context, env)
                .await?;
            if let Some(slot) = self.slots.get_mut(slot_idx) {
                slot.phase = phase;
            }
            self.pump_dispatches(executor);
        }
        self.pump_dispatches(executor);
        Ok(())
    }

    /// 批末后置 Hook、严格邻接 1:1 `ToolResultItem` 写回与伴生消息追加（TA-1a）。
    pub(crate) async fn finalize_and_write_context<H: AgentLoopHook + ?Sized>(
        mut self,
        ordered_ids: &[ToolCallId],
        batch_tail: TurnBatchTail,
        env: &mut FinalizeEnv<'_, '_, H>,
    ) -> Result<BatchSettlement, LoopError> {
        reorder_slots_by_ids(&mut self.slots, ordered_ids);
        let registry = Arc::clone(&self.registry);
        let (mut hook_abort_reason, mut post_hook_err): (Option<Arc<str>>, Option<LoopError>) =
            (None, None);

        for slot in &mut self.slots {
            let Some(desc) = slot
                .registry_index
                .and_then(|i| registry.entries.get(i))
                .map(|t| t.descriptor())
            else {
                continue;
            };
            let eff_name = effective_tool_name(&slot.original_call.name, Some(desc));
            let effective_in = slot
                .effective_input
                .as_ref()
                .unwrap_or(&slot.original_call.input);
            let SlotPhase::Executed {
                status,
                item,
                duration_ms,
            } = &mut slot.phase
            else {
                continue;
            };

            if matches!(
                *status,
                ToolResultStatus::Success | ToolResultStatus::Backgrounded
            ) {
                let res = env
                    .hooks
                    .on_post_tool_use(PostToolUseContext {
                        session_id: self.session_id,
                        turn: self.turn,
                        tool_call_id: &slot.original_call.id,
                        tool_name: eff_name,
                        ordinal: slot.ordinal,
                        descriptor: desc,
                        input: effective_in,
                        status: *status,
                        output: &item.content,
                        duration_ms: *duration_ms,
                        subagent: None,
                        services: &self.services,
                    })
                    .await;
                let outcome = match handle_hook_result(
                    res,
                    env.hook_name,
                    CoreHookPoint::PostToolUse,
                    Some(self.turn),
                    env.received_usage,
                    env.obs,
                )
                .await
                {
                    Ok(o) => o,
                    Err(e) => {
                        post_hook_err = Some(e);
                        break;
                    }
                };
                if let Some(repl) = outcome.replacement {
                    match validate_post_tool_replacement(&repl) {
                        Ok(()) => item.content = repl.into_vec(),
                        Err(err) => {
                            if let Err(e) = handle_hook_result::<()>(
                                Err(err),
                                env.hook_name,
                                CoreHookPoint::PostToolUse,
                                Some(self.turn),
                                env.received_usage,
                                env.obs,
                            )
                            .await
                            {
                                post_hook_err = Some(e);
                                break;
                            }
                        }
                    }
                }
                match outcome.decision {
                    PostToolUseDecision::Proceed => {}
                    PostToolUseDecision::Block { reason } => {
                        *item = ToolResultItem::deny(
                            slot.original_call.id.clone(),
                            ToolDenialSource::Hook,
                            reason.as_ref(),
                        );
                        *status = ToolResultStatus::Denied;
                        self.any_denied = true;
                    }
                    PostToolUseDecision::AbortTurn { reason } => {
                        if hook_abort_reason.is_none() {
                            hook_abort_reason = Some(reason);
                        }
                    }
                }
                self.deferred_injections.extend(outcome.additional_context);
                self.deferred_followup_items.extend(outcome.followup_items);
            } else if matches!(
                *status,
                ToolResultStatus::Error
                    | ToolResultStatus::TimedOut
                    | ToolResultStatus::Cancelled
                    | ToolResultStatus::CompletionUnknown
            ) {
                let err_text = item.text_content();
                let is_interrupt = matches!(
                    *status,
                    ToolResultStatus::TimedOut
                        | ToolResultStatus::Cancelled
                        | ToolResultStatus::CompletionUnknown
                );
                let res = env
                    .hooks
                    .on_post_tool_use_failure(PostToolUseFailureContext {
                        session_id: self.session_id,
                        turn: self.turn,
                        tool_call_id: &slot.original_call.id,
                        tool_name: eff_name,
                        ordinal: slot.ordinal,
                        descriptor: desc,
                        input: effective_in,
                        status: *status,
                        error_message: &err_text,
                        is_interrupt,
                        duration_ms: *duration_ms,
                        subagent: None,
                        services: &self.services,
                    })
                    .await;
                match handle_hook_result(
                    res,
                    env.hook_name,
                    CoreHookPoint::PostToolUseFailure,
                    Some(self.turn),
                    env.received_usage,
                    env.obs,
                )
                .await
                {
                    Ok(o) => self.deferred_injections.extend(o.additional_context),
                    Err(e) => {
                        post_hook_err = Some(e);
                        break;
                    }
                }
            }
        }

        if post_hook_err.is_none() {
            let summaries: Vec<BatchToolSummary<'_>> = self
                .slots
                .iter()
                .map(|s| {
                    let (status, is_error) = match &s.phase {
                        SlotPhase::Rejected { status, item }
                        | SlotPhase::Executed { status, item, .. } => (*status, item.is_error),
                        SlotPhase::DeferredByHook { .. } | SlotPhase::DeferredFromExecutor(_) => {
                            (ToolResultStatus::Deferred, false)
                        }
                        _ => (ToolResultStatus::Cancelled, true),
                    };
                    let desc = s
                        .registry_index
                        .and_then(|i| registry.entries.get(i))
                        .map(|t| t.descriptor());
                    BatchToolSummary {
                        tool_call_id: &s.original_call.id,
                        tool_name: effective_tool_name(&s.original_call.name, desc),
                        ordinal: s.ordinal,
                        status,
                        is_error,
                    }
                })
                .collect();
            let res = env
                .hooks
                .on_post_tool_batch(PostToolBatchContext {
                    session_id: self.session_id,
                    turn: self.turn,
                    tools: &summaries,
                    context: env.context,
                    subagent: None,
                    services: &self.services,
                })
                .await;
            match handle_hook_result(
                res,
                env.hook_name,
                CoreHookPoint::PostToolBatch,
                Some(self.turn),
                env.received_usage,
                env.obs,
            )
            .await
            {
                Ok(out) => {
                    self.deferred_injections.extend(out.additional_context);
                    if let PostToolBatchAction::AbortTurn { reason } = out.action
                        && hook_abort_reason.is_none()
                    {
                        hook_abort_reason = Some(reason);
                    }
                }
                Err(e) => post_hook_err = Some(e),
            }
        }

        // TA-1a: 无论后置 Hook 是否致命，必须提交全部 1:1 ToolResultItem 至 Context
        let mut deferred_outcome: Option<Box<DeferredToolOutcome>> = None;
        for slot in self.slots {
            let (item, def) =
                settle_slot_for_context(slot, "tool call did not settle before batch close");
            env.context.push(ConversationItem::ToolResult(item));
            if def.is_some() {
                deferred_outcome = def;
            }
        }
        if let Some(err) = post_hook_err {
            return Err(err);
        }

        let _applied = apply_hook_injections(
            env.context,
            Some(self.turn),
            self.deferred_injections,
            env.dedup_keys,
            env.obs,
        )
        .await?;
        for item in self
            .deferred_followup_items
            .into_iter()
            .chain(batch_tail.followup_items)
        {
            env.context.push(ConversationItem::User(item));
        }
        Ok(BatchSettlement {
            deferred: deferred_outcome,
            hook_abort_reason,
            tools_signal_stop: batch_tail.stop_turn && !self.any_denied,
        })
    }

    /// 中断与已提交致命错 1:1 抢救（TA-1b：先完成撤回、排空与模型序 1:1 写盘，再决定是否返回观测关闭错误）。
    pub(crate) async fn salvage_interrupted<
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    >(
        mut self,
        reason: TurnInterruptReason,
        commit_state: AssistantCommitState<'_>,
        best_effort: bool,
        executor: &mut Pin<&mut E>,
        env: &mut SalvageEnv<'_, '_, P>,
    ) -> Result<(), LoopError> {
        let obs_err = self
            .withdraw_pending_asks(
                reason,
                best_effort,
                env.ask_token,
                env.batch_token,
                env.permission,
                env.obs,
            )
            .await
            .err();
        executor.as_mut().finish_stream();
        while let Some(outcome) = executor.as_mut().next_outcome().await {
            self.record_executor_outcome(outcome);
        }

        let wrote_any = match commit_state {
            AssistantCommitState::Committed { ordered_ids } => {
                if self.slots.is_empty() && ordered_ids.is_empty() {
                    false
                } else {
                    reorder_slots_by_ids(&mut self.slots, ordered_ids);
                    let mut slots_iter = self.slots.into_iter().peekable();
                    for id in ordered_ids {
                        let item = if slots_iter.peek().is_some_and(|s| s.original_call.id == *id)
                            && let Some(slot) = slots_iter.next()
                        {
                            into_salvage_pair(slot).1
                        } else {
                            ToolResultItem::deny(
                                id.clone(),
                                ToolDenialSource::Cancelled,
                                "tool call cancelled before admission",
                            )
                        };
                        env.context.push(ConversationItem::ToolResult(item));
                    }
                    for slot in slots_iter {
                        env.context
                            .push(ConversationItem::ToolResult(into_salvage_pair(slot).1));
                    }
                    true
                }
            }
            AssistantCommitState::Uncommitted {
                partial_text,
                partial_thinking,
                model_id,
                reasoning_effort,
            } => {
                if self.slots.is_empty() {
                    false
                } else {
                    let mut blocks = Vec::with_capacity(self.slots.len() + 2);
                    if !partial_thinking.is_empty() {
                        blocks.push(ContentBlock::Thinking(Thinking::from_text(
                            partial_thinking,
                        )));
                    }
                    if !partial_text.is_empty() {
                        blocks.push(ContentBlock::Text(Text::plain(partial_text)));
                    }
                    let mut results = Vec::with_capacity(self.slots.len());
                    for slot in self.slots {
                        let (call, result) = into_salvage_pair(slot);
                        blocks.push(ContentBlock::ToolUse(call));
                        results.push(result);
                    }
                    env.context
                        .push(ConversationItem::Assistant(AssistantItem::new(
                            ResponseId::now_v7(),
                            now_timestamp(),
                            model_id.clone(),
                            reasoning_effort,
                            blocks,
                        )));
                    for r in results {
                        env.context.push(ConversationItem::ToolResult(r));
                    }
                    true
                }
            }
        };

        if wrote_any {
            let prompt = Prompt {
                id: PromptId::now_v7(),
                source: PromptSource::SystemInjection,
                delivery: Delivery::Steering,
                created_at: now_timestamp(),
                trust: TrustLevel::Internal,
                content: vec![PromptContent::text(format!(
                    "Turn interrupted ({reason:?}); tool results above reflect completed and cancelled calls."
                ))],
            };
            env.context.push(ConversationItem::User(UserItem::synthetic(
                prompt,
                SyntheticReason::SystemReminder,
                InputSource::Engine,
            )));
        }
        if let Some(err) = obs_err
            && !best_effort
        {
            return Err(err);
        }
        Ok(())
    }
}

async fn record_answer<H: AgentLoopHook + ?Sized, P: ToolPermission + Send + ?Sized>(
    pending: PendingAsk,
    answer: PermissionAnswer,
    env: &mut AdmissionEnv<'_, '_, H, P>,
) -> Result<AnswerResolution, LoopError> {
    env.permission
        .record_answer(pending, answer, env.batch_token)
        .await
        .map_err(|source| LoopError::Permission {
            source,
            received_usage: env.received_usage,
        })
}

async fn withdraw_slot(
    turn: TurnIndex,
    registry: &ToolRegistry,
    slot: &mut ToolSlotRecord,
    reason: TurnInterruptReason,
    detail: &str,
    obs: &mut ObservationDispatcher<'_>,
    first_obs_err: &mut Option<LoopError>,
) {
    if !matches!(slot.phase, SlotPhase::PendingApproval) {
        return;
    }
    let desc = slot
        .registry_index
        .and_then(|i| registry.entries.get(i))
        .map(|t| t.descriptor());
    let (id, name, ordinal) = (
        slot.original_call.id.clone(),
        effective_tool_name(&slot.original_call.name, desc).clone(),
        slot.ordinal,
    );
    slot.phase = SlotPhase::Rejected {
        status: ToolResultStatus::Cancelled,
        item: ToolResultItem::deny(id.clone(), ToolDenialSource::Cancelled, detail),
    };
    if let Err(err) = obs
        .emit_persistable(Event::ToolApprovalWithdrawn {
            turn,
            tool_call_id: id,
            tool_name: name,
            ordinal,
            reason,
        })
        .await
        && first_obs_err.is_none()
    {
        *first_obs_err = Some(err);
    }
}

fn reorder_slots_by_ids(slots: &mut [ToolSlotRecord], ordered_ids: &[ToolCallId]) {
    if slots.len() == ordered_ids.len()
        && slots
            .iter()
            .zip(ordered_ids.iter())
            .all(|(s, id)| s.original_call.id == *id)
    {
        return;
    }
    if ordered_ids.len() > CALL_INDEX_THRESHOLD {
        let pos_map: AHashMap<&ToolCallId, usize> = ordered_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        slots.sort_by_key(|s| {
            pos_map
                .get(&s.original_call.id)
                .map_or((true, 0), |&p| (false, p))
        });
    } else {
        slots.sort_by_key(|s| {
            ordered_ids
                .iter()
                .position(|id| *id == s.original_call.id)
                .map_or((true, 0), |p| (false, p))
        });
    }
}

fn resolve_use_tool_target(registry: &ToolRegistry, call: &ToolUse) -> Option<(usize, ToolInput)> {
    if call.name.as_str() != "use_tool" || registry.find_by_str("use_tool").is_none() {
        return None;
    }
    let obj = call.input.as_value().as_object()?;
    let target = obj.get("name").and_then(Value::as_str).map(str::trim)?;
    if target.is_empty() || target == "use_tool" || target == "tool_search" {
        return None;
    }
    let idx = registry.find_index_by_str(target)?;
    if registry.entries.get(idx)?.descriptor().exposure.is_hidden() {
        return None;
    }
    let args = match obj.get("arguments") {
        Some(v) if !v.is_null() => v.clone(),
        _ => Value::Object(Map::new()),
    };
    Some((idx, ToolInput::new(args)))
}

fn effective_tool_name<'a>(
    original: &'a ToolName,
    desc: Option<&'a ToolDescriptor>,
) -> &'a ToolName {
    if original.as_str() == "use_tool"
        && let Some(d) = desc
    {
        &d.name
    } else {
        original
    }
}

fn build_rewritten_exec(
    orig: &ToolUse,
    is_unwrapped: bool,
    target_name: &ToolName,
    rewritten: &ToolInput,
) -> ToolUse {
    let input = if is_unwrapped {
        let mut obj = Map::with_capacity(2);
        let _p1 = obj.insert(
            "name".to_owned(),
            Value::String(target_name.as_str().to_owned()),
        );
        let _p2 = obj.insert("arguments".to_owned(), rewritten.as_value().clone());
        ToolInput::new(Value::Object(obj))
    } else {
        rewritten.clone()
    };
    ToolUse {
        id: orig.id.clone(),
        name: orig.name.clone(),
        input,
        raw_arguments: None,
        cache_control: orig.cache_control.clone(),
    }
}

fn settle_slot_for_context(
    slot: ToolSlotRecord,
    msg: &str,
) -> (ToolResultItem, Option<Box<DeferredToolOutcome>>) {
    match slot.phase {
        SlotPhase::Rejected { item, .. } | SlotPhase::Executed { item, .. } => (item, None),
        SlotPhase::DeferredByHook { placeholder } => (
            placeholder.clone(),
            Some(Box::new(DeferredToolOutcome {
                ordinal: slot.ordinal,
                tool_call: slot.original_call,
                placeholder,
            })),
        ),
        SlotPhase::DeferredFromExecutor(def) => (def.placeholder.clone(), Some(def)),
        _ => (
            ToolResultItem::deny(slot.original_call.id, ToolDenialSource::Cancelled, msg),
            None,
        ),
    }
}

fn slot_target_path(slot: &ToolSlotRecord) -> Option<&str> {
    const KEYS: &[&str] = &[
        "path",
        "file_path",
        "file",
        "target",
        "filename",
        "dir",
        "directory",
        "cwd",
    ];
    let obj = slot
        .effective_input
        .as_ref()
        .unwrap_or(&slot.original_call.input)
        .as_value()
        .as_object()?;
    KEYS.iter().find_map(|k| {
        obj.get(*k)?
            .as_str()
            .map(|s| s.trim().trim_start_matches("./").trim_start_matches(".\\"))
    })
}

fn paths_overlap(a: &str, b: &str) -> bool {
    fn comps(s: &str) -> impl Iterator<Item = &str> {
        s.split(['/', '\\']).filter(|c| !c.is_empty() && *c != ".")
    }
    if comps(a).any(|c| c == "..") || comps(b).any(|c| c == "..") {
        return true;
    }
    let (mut ia, mut ib) = (comps(a), comps(b));
    loop {
        match (ia.next(), ib.next()) {
            (Some(x), Some(y)) if x.eq_ignore_ascii_case(y) => {}
            (Some(_), Some(_)) => return false,
            _ => return true,
        }
    }
}

async fn send_permission_request<H: AgentLoopHook + ?Sized, P: ToolPermission + Send + ?Sized>(
    perm_tx: &PermissionRequestSender,
    req: PermissionRequest,
    env: &mut AdmissionEnv<'_, '_, H, P>,
) -> Result<(), Option<TurnInterruptReason>> {
    if env.turn_token.is_cancelled() {
        return Err(Some(TurnInterruptReason::UserAbort));
    }
    if env.ask_token.is_cancelled() {
        return Err(Some(TurnInterruptReason::Cancelled));
    }
    let req = match perm_tx.try_send(req) {
        Ok(()) => return Ok(()),
        Err(TrySendError::Closed(_)) => return Err(None),
        Err(TrySendError::Full(r)) => r,
    };
    loop {
        tokio::select! {
            biased;
            () = env.turn_token.cancelled() => return Err(Some(TurnInterruptReason::UserAbort)),
            () = env.ask_token.cancelled() => return Err(Some(TurnInterruptReason::Cancelled)),
            cmd = env.control_rx.recv(), if !*env.control_closed => if let Some(r) = handle_inflight_control(cmd, env.control_closed, env.deferred_controls, env.preempt_target) { env.turn_token.cancel(); return Err(Some(r)); },
            permit = perm_tx.reserve() => return match permit { Ok(p) => { p.send(req); Ok(()) } Err(_) => Err(None) },
        }
    }
}

fn into_salvage_pair(slot: ToolSlotRecord) -> (ToolUse, ToolResultItem) {
    let call = slot.original_call;
    let item = match slot.phase {
        SlotPhase::Rejected { item, .. } | SlotPhase::Executed { item, .. } => item,
        SlotPhase::DeferredByHook { placeholder } => placeholder,
        SlotPhase::DeferredFromExecutor(def) => def.placeholder,
        _ => ToolResultItem::deny(
            call.id.clone(),
            ToolDenialSource::Cancelled,
            "tool execution was interrupted before completion",
        ),
    };
    (call, item)
}
