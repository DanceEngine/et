//! 单所有权流式三层工具准入（`PreToolUse -> ToolPermission -> JoinSet Ask -> TurnToolExecutor`）、
//! 严格单工具 `Defer` 边界、1:1 邻接回写与中断抢救。

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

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
    PermissionPrompt, PermissionRequest, PermissionRequestSender, ToolPermission,
};
use aelita_tools::{
    DeferredToolOutcome, ServiceMap, ToolBatchOutcome, ToolDescriptor, ToolRegistry,
    ToolResultStatus, TurnBatchTail, TurnToolExecutor, TurnToolExecutorExt,
};
use aelita_types::basic_types::{
    ContentBlock, Text, Thinking, ToolDenialSource, ToolInput, ToolUse,
};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    DurationMs, ModelId, PromptId, ResponseId, SessionId, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ReasoningEffort, Usage};
use ahash::AHashSet;
use tokio::sync::oneshot;
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::error::LoopError;
use crate::runner::observation::ObservationDispatcher;
use crate::runner::sampling::validate_tool_raw_arguments;
use crate::runner::{
    apply_hook_injections, elapsed_ms, handle_hook_result, now_timestamp, saturating_u32,
};

/// 并发人工审批任务返回载荷：按值归还 `PendingAsk` 与待执行 `ToolUse`，零 `mem::replace`。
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
    /// 已通过 `permission_tx` 发出人工审批请求，由 `ask_join_set` 持有 `PendingAsk` 与 `exec_call`。
    PendingApproval,
    /// 流开期命中 `PreToolUse::Defer`，候选载荷存于 `deferred_candidates`，待流闭合裁决。
    DeferredCandidate,
    /// 已放行进入 `TurnToolExecutor` 执行。
    Dispatched { started_at: Instant },
    /// 准入拒绝或尚未执行即取消（未经过执行器，无执行耗时，不跑 `PostToolUse*`）。
    Rejected {
        status: ToolResultStatus,
        item: ToolResultItem,
    },
    /// 执行器真实产出结算结果（携带真实执行耗时，触发互斥 `PostToolUse` / `PostToolUseFailure`）。
    Executed {
        status: ToolResultStatus,
        item: ToolResultItem,
        duration_ms: DurationMs,
    },
    /// 流闭合确认为单工具 `PreToolUse::Defer` 挂起（写回时按值移出 `original_call`，零克隆）。
    DeferredByHook { placeholder: ToolResultItem },
    /// 执行器自身产出的 `Defer` 挂起载荷。
    DeferredFromExecutor(Box<DeferredToolOutcome>),
}

struct ToolSlotRecord {
    ordinal: u32,
    original_call: ToolUse,
    /// 仅当 `PreToolUse` 改写了输入参数时存储改写副本；未改写时为 `None`（直接借用 `original_call.input`，零深拷贝）。
    rewritten_input: Option<ToolInput>,
    registry_index: Option<usize>,
    phase: SlotPhase,
}

/// 批次结算输出。
pub(crate) struct BatchSettlement {
    pub(crate) deferred: Option<Box<DeferredToolOutcome>>,
    pub(crate) hook_abort_reason: Option<Arc<str>>,
    pub(crate) tools_signal_stop: bool,
}

/// 准入阶段借用环境。
pub(crate) struct AdmissionEnv<'a, 'obs, H: AgentLoopHook + ?Sized, P: ToolPermission + ?Sized> {
    pub(crate) hooks: &'a mut H,
    pub(crate) permission: &'a mut P,
    pub(crate) permission_tx: Option<&'a PermissionRequestSender>,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
    pub(crate) batch_token: &'a CancellationToken,
    pub(crate) ask_token: &'a CancellationToken,
    pub(crate) received_usage: Usage,
}

/// 批次收尾写回借用环境。
pub(crate) struct FinalizeEnv<'a, 'obs, H: AgentLoopHook + ?Sized> {
    pub(crate) context: &'a mut Context,
    pub(crate) hooks: &'a mut H,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
    pub(crate) dedup_keys: &'a mut AHashSet<Arc<str>>,
    pub(crate) received_usage: Usage,
}

/// 中断抢救时本轮 `AssistantItem` 是否已提交至 `Context`。
pub(crate) enum AssistantCommitState<'a> {
    /// `AssistantItem` 已写入 `Context`，按模型原始 `ordered_ids` 补齐全部 `ToolResultItem`。
    Committed { ordered_ids: &'a [ToolCallId] },
    /// 流中在 `Completed` 前被中断，若存在已准入工具需补写半截 `AssistantItem`。
    Uncommitted {
        partial_text: Vec<Arc<str>>,
        partial_thinking: Vec<Arc<str>>,
        model_id: &'a ModelId,
        reasoning_effort: ReasoningEffort,
    },
}

/// 中断抢救借用环境。
pub(crate) struct SalvageEnv<'a, 'obs, P: ToolPermission + ?Sized> {
    pub(crate) ask_token: &'a CancellationToken,
    pub(crate) batch_token: &'a CancellationToken,
    pub(crate) context: &'a mut Context,
    pub(crate) permission: &'a mut P,
    pub(crate) obs: &'a mut ObservationDispatcher<'obs>,
}

struct SlotMeta<'a> {
    slot_idx: usize,
    ordinal: u32,
    original_id: &'a ToolCallId,
    original_name: &'a ToolName,
    descriptor: Option<&'a ToolDescriptor>,
}

struct DenialInfo<'a> {
    ordinal: u32,
    original_id: &'a ToolCallId,
    original_name: &'a ToolName,
    descriptor: Option<&'a ToolDescriptor>,
    input: &'a ToolInput,
    actor: PermissionActor,
    source: ToolDenialSource,
    why: String,
    ends_turn: bool,
}

struct ToolDenyHookInput<'a> {
    tool_call_id: &'a ToolCallId,
    tool_name: &'a ToolName,
    ordinal: u32,
    descriptor: &'a ToolDescriptor,
    input: &'a ToolInput,
    source: ToolDenialSource,
    reason: &'a str,
}

/// 单轮工具准入与结果对齐状态机（全链路零 `HashMap`、零锁、零 `mem::replace`）。
pub(crate) struct ToolAdmissionState {
    session_id: SessionId,
    turn: TurnIndex,
    registry: Arc<ToolRegistry>,
    services: Arc<ServiceMap>,
    slots: Vec<ToolSlotRecord>,
    /// 执行器内序号 `exec_ordinal` -> 模型槽位序号 `slot_ordinal` 的连续 O(1) 映射表。
    exec_to_slot: Vec<usize>,
    in_flight_exec: usize,
    ask_join_set: JoinSet<AskReply>,
    deferred_candidates: VecDeque<DeferredCandidate>,
    deferred_injections: Vec<HookContextInjection>,
    deferred_followup_items: Vec<UserItem>,
    pub(crate) ends_turn_interrupt: Option<TurnInterruptReason>,
    pub(crate) malformed_tool_error: Option<(String, String)>,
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
            exec_to_slot: Vec::new(),
            in_flight_exec: 0,
            ask_join_set: JoinSet::new(),
            deferred_candidates: VecDeque::new(),
            deferred_injections: Vec::new(),
            deferred_followup_items: Vec::new(),
            ends_turn_interrupt: None,
            malformed_tool_error: None,
            any_denied: false,
        }
    }

    #[must_use]
    pub(crate) fn total_tools(&self) -> usize {
        self.slots.len()
    }

    #[must_use]
    pub(crate) fn has_pending_asks(&self) -> bool {
        !self.ask_join_set.is_empty()
    }

    #[must_use]
    pub(crate) fn has_in_flight_exec(&self) -> bool {
        self.in_flight_exec > 0
    }

    #[must_use]
    pub(crate) fn contains_call_id(&self, id: &ToolCallId) -> bool {
        self.slots.iter().any(|slot| slot.original_call.id == *id)
    }

    /// 接收单个已闭合的 `ToolUse`，按三层准入（`PreToolUse -> ToolPermission -> Ask/Executor`）即时处理。
    pub(crate) async fn admit_tool_call<H, P, E>(
        &mut self,
        tool_use: ToolUse,
        context: &Context,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        if self.contains_call_id(&tool_use.id) {
            return Ok(());
        }

        // 绝不执行参数 JSON 畸形的工具调用（§8.1）
        if let Some(detail) = validate_tool_raw_arguments(tool_use.raw_arguments.as_deref()) {
            if self.malformed_tool_error.is_none() {
                self.malformed_tool_error = Some((tool_use.name.as_str().to_owned(), detail));
            }
            return Ok(());
        }

        let ordinal = saturating_u32(self.slots.len());
        let registry_index = self.registry.find_index_by_str(tool_use.name.as_str());
        let original_call = tool_use;

        // 若早先调用已触发 ends_turn 终止，后续调用立即记为 Cancelled，不再执行
        if let Some(reason) = self.ends_turn_interrupt {
            let item = ToolResultItem::deny(
                original_call.id.clone(),
                ToolDenialSource::Cancelled,
                &format!("turn ended by prior denial ({reason:?})"),
            );
            self.any_denied = true;
            self.slots.push(ToolSlotRecord {
                ordinal,
                original_call,
                rewritten_input: None,
                registry_index,
                phase: SlotPhase::Rejected {
                    status: ToolResultStatus::Cancelled,
                    item,
                },
            });
            return Ok(());
        }

        // 未注册工具：按 §6.1 跳过 Hook/Perm 直接交执行器输出标准 NotFound 错误
        let Some(reg_idx) = registry_index else {
            let exec_call = original_call.clone();
            let slot_idx = self.slots.len();
            self.exec_to_slot.push(slot_idx);
            self.in_flight_exec = self.in_flight_exec.saturating_add(1);
            executor.as_mut().push_call(exec_call);
            self.slots.push(ToolSlotRecord {
                ordinal,
                original_call,
                rewritten_input: None,
                registry_index: None,
                phase: SlotPhase::Dispatched {
                    started_at: Instant::now(),
                },
            });
            return Ok(());
        };

        let registry = Arc::clone(&self.registry);
        let Some(tool_entry) = registry.entries.get(reg_idx) else {
            return Ok(());
        };
        let descriptor = tool_entry.descriptor();

        // Layer 1: hooks.on_pre_tool_use（单所有权 &mut H，Context 全程只读）
        let pre_res = env
            .hooks
            .on_pre_tool_use(PreToolUseContext {
                session_id: self.session_id,
                turn: self.turn,
                tool_call_id: &original_call.id,
                tool_name: &original_call.name,
                ordinal,
                descriptor,
                raw_arguments: original_call.raw_arguments.as_deref(),
                input: &original_call.input,
                context,
                subagent: None,
                services: &self.services,
            })
            .await;
        let pre_outcome = handle_hook_result(
            pre_res,
            env.hooks.name(),
            CoreHookPoint::PreToolUse,
            Some(self.turn),
            env.received_usage,
            env.obs,
        )
        .await?;
        self.deferred_injections
            .extend(pre_outcome.additional_context);

        let (exec_call, rewritten_input, hook_ask) = match pre_outcome.action {
            PreToolUseAction::Proceed => (original_call.clone(), None, None),
            PreToolUseAction::Rewrite(rewritten) => {
                // 不变量 L2：仅构造改写后的执行副本，original_call 保持模型原文
                let exec = ToolUse {
                    id: original_call.id.clone(),
                    name: original_call.name.clone(),
                    input: rewritten.clone(),
                    raw_arguments: None,
                    cache_control: original_call.cache_control.clone(),
                };
                (exec, Some(rewritten), None)
            }
            PreToolUseAction::Ask {
                reason,
                rewritten_input,
            } => match rewritten_input {
                Some(rewritten) => {
                    let exec = ToolUse {
                        id: original_call.id.clone(),
                        name: original_call.name.clone(),
                        input: rewritten.clone(),
                        raw_arguments: None,
                        cache_control: original_call.cache_control.clone(),
                    };
                    (exec, Some(rewritten), Some(reason))
                }
                None => (original_call.clone(), None, Some(reason)),
            },
            PreToolUseAction::Deny { reason, ends_turn } => {
                self.any_denied = true;
                let item = ToolResultItem::deny(
                    original_call.id.clone(),
                    ToolDenialSource::Hook,
                    reason.as_ref(),
                );
                env.obs
                    .emit_persistable(Event::ToolCallDenied {
                        turn: self.turn,
                        tool_call_id: original_call.id.clone(),
                        tool_name: original_call.name.clone(),
                        ordinal,
                        input: original_call.input.clone(),
                        source: ToolDenialSource::Hook,
                        reason: Arc::clone(&reason),
                    })
                    .await?;
                self.invoke_tool_call_deny_hook(
                    ToolDenyHookInput {
                        tool_call_id: &original_call.id,
                        tool_name: &original_call.name,
                        ordinal,
                        descriptor,
                        input: &original_call.input,
                        source: ToolDenialSource::Hook,
                        reason: reason.as_ref(),
                    },
                    env,
                )
                .await?;
                if ends_turn {
                    self.ends_turn_interrupt = Some(TurnInterruptReason::HookAborted);
                    env.batch_token.cancel();
                }
                self.slots.push(ToolSlotRecord {
                    ordinal,
                    original_call,
                    rewritten_input: None,
                    registry_index: Some(reg_idx),
                    phase: SlotPhase::Rejected {
                        status: ToolResultStatus::Denied,
                        item,
                    },
                });
                return Ok(());
            }
            PreToolUseAction::Defer { reason } => {
                // 流未闭合前先入队 DeferredCandidate，零克隆 original_call；待流闭合按 slots.len() 裁决
                let slot_idx = self.slots.len();
                self.slots.push(ToolSlotRecord {
                    ordinal,
                    original_call,
                    rewritten_input: None,
                    registry_index: Some(reg_idx),
                    phase: SlotPhase::DeferredCandidate,
                });
                self.deferred_candidates
                    .push_back(DeferredCandidate { slot_idx, reason });
                return Ok(());
            }
        };

        let slot_idx = self.slots.len();
        let phase = self
            .evaluate_permission_for_call(
                SlotMeta {
                    slot_idx,
                    ordinal,
                    original_id: &original_call.id,
                    original_name: &original_call.name,
                    descriptor: Some(descriptor),
                },
                exec_call,
                hook_ask.as_deref(),
                context,
                executor,
                env,
            )
            .await?;

        self.slots.push(ToolSlotRecord {
            ordinal,
            original_call,
            rewritten_input,
            registry_index: Some(reg_idx),
            phase,
        });
        Ok(())
    }

    /// 对单个工具调用执行 Layer 2 (`ToolPermission`) 与 Layer 2a (`PermissionRequest` / `JoinSet Ask`)，
    /// 直接返回最终真实 `SlotPhase`（零中间占位态）。
    async fn evaluate_permission_for_call<H, P, E>(
        &mut self,
        meta: SlotMeta<'_>,
        exec_call: ToolUse,
        hook_ask: Option<&str>,
        context: &Context,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        let decision = env
            .permission
            .request_tool_call(PermissionCheckRequest {
                turn: self.turn,
                ordinal: meta.ordinal,
                tool_use: &exec_call,
                descriptor: meta.descriptor,
                context,
                services: &self.services,
                hook_ask,
                cancel: env.batch_token,
            })
            .await;

        match decision {
            AdmissionDecision::Failed { source } => {
                // 不变量 L7：权限存储/分析器故障必须立即向上传播，严禁退化为拒绝文案
                Err(LoopError::Permission {
                    source,
                    received_usage: env.received_usage,
                })
            }
            AdmissionDecision::Allow { actor } => {
                env.obs
                    .emit_persistable(Event::ToolPermissionDecided {
                        turn: self.turn,
                        tool_call_id: meta.original_id.clone(),
                        tool_name: meta.original_name.clone(),
                        ordinal: meta.ordinal,
                        actor,
                        decision: PermissionDecision::AllowOnce,
                        reason: None,
                    })
                    .await?;
                Ok(self.dispatch_to_executor(meta.slot_idx, exec_call, executor))
            }
            AdmissionDecision::Deny { why, ends_turn } => {
                self.settle_permission_denial(
                    DenialInfo {
                        ordinal: meta.ordinal,
                        original_id: meta.original_id,
                        original_name: meta.original_name,
                        descriptor: meta.descriptor,
                        input: &exec_call.input,
                        actor: PermissionActor::Policy,
                        source: ToolDenialSource::PermissionCheck,
                        why,
                        ends_turn,
                    },
                    env,
                )
                .await
            }
            AdmissionDecision::Ask { pending, prompt } => {
                let hook_allow_forbidden = meta
                    .descriptor
                    .is_some_and(|d| d.requires_user_interaction)
                    || hook_ask.is_some()
                    || prompt_forbids_hook_allow(&prompt);
                let hook_decision = if let Some(desc) = meta.descriptor {
                    let perm_hook_res = env
                        .hooks
                        .on_permission_request(PermissionRequestHookContext {
                            session_id: self.session_id,
                            turn: self.turn,
                            tool_call_id: meta.original_id,
                            tool_name: meta.original_name,
                            ordinal: meta.ordinal,
                            descriptor: desc,
                            input: &exec_call.input,
                            context,
                            hook_allow_forbidden,
                            subagent: None,
                            services: &self.services,
                        })
                        .await;
                    let outcome = handle_hook_result(
                        perm_hook_res,
                        env.hooks.name(),
                        CoreHookPoint::PermissionRequest,
                        Some(self.turn),
                        env.received_usage,
                        env.obs,
                    )
                    .await?;
                    outcome.decision
                } else {
                    PermissionRequestDecision::NoDecision
                };

                match hook_decision {
                    PermissionRequestDecision::Allow if !hook_allow_forbidden => {
                        let resolution = env
                            .permission
                            .record_answer(pending, PermissionAnswer::AllowOnce, env.batch_token)
                            .await
                            .map_err(|source| LoopError::Permission {
                                source,
                                received_usage: env.received_usage,
                            })?;
                        self.apply_answer_resolution(
                            meta,
                            exec_call,
                            (PermissionActor::Hook, PermissionDecision::AllowOnce),
                            resolution,
                            executor,
                            env,
                        )
                        .await
                    }
                    PermissionRequestDecision::Deny { reason, ends_turn } => {
                        let resolution = env
                            .permission
                            .record_answer(
                                pending,
                                PermissionAnswer::Deny {
                                    feedback: Some(reason.as_ref().to_owned()),
                                    ends_turn,
                                },
                                env.batch_token,
                            )
                            .await
                            .map_err(|source| LoopError::Permission {
                                source,
                                received_usage: env.received_usage,
                            })?;
                        self.apply_answer_resolution(
                            meta,
                            exec_call,
                            (PermissionActor::Hook, PermissionDecision::Deny),
                            resolution,
                            executor,
                            env,
                        )
                        .await
                    }
                    PermissionRequestDecision::NoDecision
                    | PermissionRequestDecision::Allow => {
                        // 需要人工交互审批
                        let Some(perm_tx) = env.permission_tx else {
                            let resolution = env
                                .permission
                                .record_answer(
                                    pending,
                                    PermissionAnswer::Deny {
                                        feedback: Some(
                                            "no interactive approval channel configured".to_owned(),
                                        ),
                                        ends_turn: false,
                                    },
                                    env.batch_token,
                                )
                                .await
                                .map_err(|source| LoopError::Permission {
                                    source,
                                    received_usage: env.received_usage,
                                })?;
                            return self
                                .apply_answer_resolution(
                                    meta,
                                    exec_call,
                                    (PermissionActor::Policy, PermissionDecision::Deny),
                                    resolution,
                                    executor,
                                    env,
                                )
                                .await;
                        };

                        env.obs
                            .emit_persistable(Event::ToolPermissionRequested {
                                turn: self.turn,
                                tool_call_id: meta.original_id.clone(),
                                tool_name: meta.original_name.clone(),
                                ordinal: meta.ordinal,
                                input: exec_call.input.clone(),
                                stage: ApprovalStage::HumanApproval,
                                summary: Some(Arc::clone(&prompt.title)),
                            })
                            .await?;

                        let (respond_to, answer_rx) = oneshot::channel::<PermissionAnswer>();
                        let req = PermissionRequest {
                            turn: self.turn,
                            tool_call_id: meta.original_id.clone(),
                            tool_name: meta.original_name.clone(),
                            ordinal: meta.ordinal,
                            prompt: *prompt,
                            respond_to,
                        };

                        if perm_tx.send(req).await.is_err() {
                            let resolution = env
                                .permission
                                .record_answer(pending, PermissionAnswer::Cancel, env.batch_token)
                                .await
                                .map_err(|source| LoopError::Permission {
                                    source,
                                    received_usage: env.received_usage,
                                })?;
                            return self
                                .apply_answer_resolution(
                                    meta,
                                    exec_call,
                                    (PermissionActor::Policy, PermissionDecision::Deny),
                                    resolution,
                                    executor,
                                    env,
                                )
                                .await;
                        }

                        let ask_cancel = env.ask_token.clone();
                        let slot_ordinal = meta.ordinal;
                        self.ask_join_set.spawn(async move {
                            let answer = tokio::select! {
                                biased;
                                () = ask_cancel.cancelled() => PermissionAnswer::Cancel,
                                res = answer_rx => match res {
                                    Ok(ans) => ans,
                                    Err(_) => PermissionAnswer::Cancel,
                                },
                            };
                            AskReply {
                                slot_ordinal,
                                pending,
                                exec_call,
                                answer,
                            }
                        });
                        Ok(SlotPhase::PendingApproval)
                    }
                }
            }
        }
    }

    /// 并发等待下一条人工审批答复（供 `select!` 驱动）。
    pub(crate) async fn join_next_ask(&mut self) -> Option<Result<AskReply, JoinError>> {
        self.ask_join_set.join_next().await
    }

    /// 在单任务内顺序调用 `permission.record_answer` 结算已到达的人工审批答复并派发或拒绝。
    pub(crate) async fn handle_ask_reply<H, P, E>(
        &mut self,
        reply: AskReply,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        let slot_idx = reply.slot_ordinal as usize;
        let Some((ordinal, registry_index, original_id, original_name)) =
            self.slots.get(slot_idx).and_then(|s| {
                matches!(s.phase, SlotPhase::PendingApproval).then(|| {
                    (
                        s.ordinal,
                        s.registry_index,
                        s.original_call.id.clone(),
                        s.original_call.name.clone(),
                    )
                })
            })
        else {
            return Ok(());
        };

        let event_decision = match &reply.answer {
            PermissionAnswer::AllowOnce => PermissionDecision::AllowOnce,
            PermissionAnswer::AllowSession { .. } => PermissionDecision::AllowSession,
            PermissionAnswer::AllowAlways { .. } => PermissionDecision::AllowAlways,
            PermissionAnswer::Deny { .. } | PermissionAnswer::Cancel => PermissionDecision::Deny,
        };

        let resolution = env
            .permission
            .record_answer(reply.pending, reply.answer, env.batch_token)
            .await
            .map_err(|source| LoopError::Permission {
                source,
                received_usage: env.received_usage,
            })?;

        let registry = Arc::clone(&self.registry);
        let descriptor = registry_index
            .and_then(|idx| registry.entries.get(idx))
            .map(|t| t.descriptor());
        let phase = self
            .apply_answer_resolution(
                SlotMeta {
                    slot_idx,
                    ordinal,
                    original_id: &original_id,
                    original_name: &original_name,
                    descriptor,
                },
                reply.exec_call,
                (PermissionActor::User, event_decision),
                resolution,
                executor,
                env,
            )
            .await?;
        if let Some(slot) = self.slots.get_mut(slot_idx) {
            slot.phase = phase;
        }
        Ok(())
    }

    async fn apply_answer_resolution<H, P, E>(
        &mut self,
        meta: SlotMeta<'_>,
        exec_call: ToolUse,
        actor_and_decision: (PermissionActor, PermissionDecision),
        resolution: AnswerResolution,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        let (actor, allow_decision) = actor_and_decision;

        match resolution {
            AnswerResolution::Allowed => {
                env.obs
                    .emit_persistable(Event::ToolPermissionDecided {
                        turn: self.turn,
                        tool_call_id: meta.original_id.clone(),
                        tool_name: meta.original_name.clone(),
                        ordinal: meta.ordinal,
                        actor,
                        decision: allow_decision,
                        reason: None,
                    })
                    .await?;
                Ok(self.dispatch_to_executor(meta.slot_idx, exec_call, executor))
            }
            AnswerResolution::Denied { why, ends_turn } => {
                let source = match actor {
                    PermissionActor::User => ToolDenialSource::User,
                    PermissionActor::Hook => ToolDenialSource::Hook,
                    PermissionActor::Policy | PermissionActor::Reviewer => {
                        ToolDenialSource::PermissionCheck
                    }
                };
                self.settle_permission_denial(
                    DenialInfo {
                        ordinal: meta.ordinal,
                        original_id: meta.original_id,
                        original_name: meta.original_name,
                        descriptor: meta.descriptor,
                        input: &exec_call.input,
                        actor,
                        source,
                        why,
                        ends_turn,
                    },
                    env,
                )
                .await
            }
            AnswerResolution::Cancelled { why } => {
                self.any_denied = true;
                let reason_arc: Arc<str> = Arc::from(why.as_str());
                env.obs
                    .emit_persistable(Event::ToolPermissionDecided {
                        turn: self.turn,
                        tool_call_id: meta.original_id.clone(),
                        tool_name: meta.original_name.clone(),
                        ordinal: meta.ordinal,
                        actor,
                        decision: PermissionDecision::Deny,
                        reason: Some(Arc::clone(&reason_arc)),
                    })
                    .await?;
                env.obs
                    .emit_persistable(Event::ToolCallDenied {
                        turn: self.turn,
                        tool_call_id: meta.original_id.clone(),
                        tool_name: meta.original_name.clone(),
                        ordinal: meta.ordinal,
                        input: exec_call.input.clone(),
                        source: ToolDenialSource::Cancelled,
                        reason: Arc::clone(&reason_arc),
                    })
                    .await?;
                if let Some(desc) = meta.descriptor {
                    self.invoke_tool_call_deny_hook(
                        ToolDenyHookInput {
                            tool_call_id: meta.original_id,
                            tool_name: meta.original_name,
                            ordinal: meta.ordinal,
                            descriptor: desc,
                            input: &exec_call.input,
                            source: ToolDenialSource::Cancelled,
                            reason: &why,
                        },
                        env,
                    )
                    .await?;
                }
                let item =
                    ToolResultItem::deny(meta.original_id.clone(), ToolDenialSource::Cancelled, &why);
                Ok(SlotPhase::Rejected {
                    status: ToolResultStatus::Cancelled,
                    item,
                })
            }
        }
    }

    async fn settle_permission_denial<H, P>(
        &mut self,
        info: DenialInfo<'_>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<SlotPhase, LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
    {
        self.any_denied = true;
        let reason_arc: Arc<str> = Arc::from(info.why.as_str());
        env.obs
            .emit_persistable(Event::ToolPermissionDecided {
                turn: self.turn,
                tool_call_id: info.original_id.clone(),
                tool_name: info.original_name.clone(),
                ordinal: info.ordinal,
                actor: info.actor,
                decision: PermissionDecision::Deny,
                reason: Some(Arc::clone(&reason_arc)),
            })
            .await?;
        env.obs
            .emit_persistable(Event::ToolCallDenied {
                turn: self.turn,
                tool_call_id: info.original_id.clone(),
                tool_name: info.original_name.clone(),
                ordinal: info.ordinal,
                input: info.input.clone(),
                source: info.source,
                reason: Arc::clone(&reason_arc),
            })
            .await?;
        if let Some(desc) = info.descriptor {
            self.invoke_tool_call_deny_hook(
                ToolDenyHookInput {
                    tool_call_id: info.original_id,
                    tool_name: info.original_name,
                    ordinal: info.ordinal,
                    descriptor: desc,
                    input: info.input,
                    source: info.source,
                    reason: &info.why,
                },
                env,
            )
            .await?;
        }
        if info.ends_turn {
            self.ends_turn_interrupt = Some(TurnInterruptReason::PermissionRejected);
            env.batch_token.cancel();
        }
        let item = ToolResultItem::deny(info.original_id.clone(), info.source, &info.why);
        Ok(SlotPhase::Rejected {
            status: ToolResultStatus::Denied,
            item,
        })
    }

    async fn invoke_tool_call_deny_hook<H, P>(
        &mut self,
        input: ToolDenyHookInput<'_>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
    {
        let res = env
            .hooks
            .on_tool_call_deny(ToolCallDenyContext {
                session_id: self.session_id,
                turn: self.turn,
                tool_call_id: input.tool_call_id,
                tool_name: input.tool_name,
                ordinal: input.ordinal,
                descriptor: input.descriptor,
                input: input.input,
                source: input.source,
                reason: input.reason,
                subagent: None,
                services: &self.services,
            })
            .await;
        let outcome = handle_hook_result(
            res,
            env.hooks.name(),
            CoreHookPoint::ToolCallDeny,
            Some(self.turn),
            env.received_usage,
            env.obs,
        )
        .await?;
        self.deferred_injections.extend(outcome.additional_context);
        Ok(())
    }

    fn dispatch_to_executor<E: TurnToolExecutor + Unpin>(
        &mut self,
        slot_idx: usize,
        exec_call: ToolUse,
        executor: &mut Pin<&mut E>,
    ) -> SlotPhase {
        self.exec_to_slot.push(slot_idx);
        self.in_flight_exec = self.in_flight_exec.saturating_add(1);
        executor.as_mut().push_call(exec_call);
        SlotPhase::Dispatched {
            started_at: Instant::now(),
        }
    }

    /// 回收执行器产出的一条结算结果并按 `exec_ordinal -> slot_ordinal` 回填。
    pub(crate) fn record_executor_outcome(&mut self, outcome: ToolBatchOutcome) {
        self.in_flight_exec = self.in_flight_exec.saturating_sub(1);
        match outcome {
            ToolBatchOutcome::Result {
                ordinal: exec_ordinal,
                status,
                item,
            } => {
                let Some(&slot_idx) = self.exec_to_slot.get(exec_ordinal as usize) else {
                    tracing::warn!(
                        exec_ordinal,
                        "received tool outcome for unknown executor ordinal"
                    );
                    return;
                };
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    let duration_ms = match &slot.phase {
                        SlotPhase::Dispatched { started_at } => elapsed_ms(*started_at),
                        _ => {
                            tracing::warn!(
                                exec_ordinal,
                                slot_ordinal = slot.ordinal,
                                "received executor outcome for slot not in Dispatched phase"
                            );
                            DurationMs::new(0)
                        }
                    };
                    slot.phase = SlotPhase::Executed {
                        status,
                        item,
                        duration_ms,
                    };
                }
            }
            ToolBatchOutcome::Deferred(deferred) => {
                let exec_ordinal = deferred.ordinal;
                let Some(&slot_idx) = self.exec_to_slot.get(exec_ordinal as usize) else {
                    return;
                };
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    slot.phase = SlotPhase::DeferredFromExecutor(deferred);
                }
            }
        }
    }

    /// 撤回所有挂起审批（用于流回退 `discard_stream()`、致命错误清理或中断抢救），发射 `ToolApprovalWithdrawn`。
    pub(crate) async fn withdraw_pending_asks<P: ToolPermission + ?Sized>(
        &mut self,
        reason: TurnInterruptReason,
        ask_token: &CancellationToken,
        batch_token: &CancellationToken,
        permission: &mut P,
        obs: &mut ObservationDispatcher<'_>,
    ) -> Result<(), LoopError> {
        ask_token.cancel();
        while let Some(res) = self.ask_join_set.join_next().await {
            match res {
                Ok(reply) => {
                    let slot_idx = reply.slot_ordinal as usize;
                    if let Err(err) = permission
                        .record_answer(reply.pending, PermissionAnswer::Cancel, batch_token)
                        .await
                    {
                        tracing::warn!(
                            error = %err,
                            slot_ordinal = reply.slot_ordinal,
                            "permission.record_answer(Cancel) failed during ask withdrawal"
                        );
                    }
                    if let Some(slot) = self.slots.get_mut(slot_idx)
                        && matches!(slot.phase, SlotPhase::PendingApproval)
                    {
                        let id = slot.original_call.id.clone();
                        let name = slot.original_call.name.clone();
                        let ordinal = slot.ordinal;
                        slot.phase = SlotPhase::Rejected {
                            status: ToolResultStatus::Cancelled,
                            item: ToolResultItem::deny(
                                id.clone(),
                                ToolDenialSource::Cancelled,
                                "approval withdrawn due to stream discard or turn interruption",
                            ),
                        };
                        obs.emit_persistable(Event::ToolApprovalWithdrawn {
                            turn: self.turn,
                            tool_call_id: id,
                            tool_name: name,
                            ordinal,
                            reason,
                        })
                        .await?;
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "ask task ended with join error during withdrawal");
                }
            }
        }
        // 兜底任何因 ask 任务异常退出仍停留在 PendingApproval 的槽位
        for slot in &mut self.slots {
            if matches!(slot.phase, SlotPhase::PendingApproval) {
                let id = slot.original_call.id.clone();
                let name = slot.original_call.name.clone();
                let ordinal = slot.ordinal;
                slot.phase = SlotPhase::Rejected {
                    status: ToolResultStatus::Cancelled,
                    item: ToolResultItem::deny(
                        id.clone(),
                        ToolDenialSource::Cancelled,
                        "approval task exited unexpectedly before completion",
                    ),
                };
                obs.emit_persistable(Event::ToolApprovalWithdrawn {
                    turn: self.turn,
                    tool_call_id: id,
                    tool_name: name,
                    ordinal,
                    reason,
                })
                .await?;
            }
        }
        Ok(())
    }

    /// 致命错误退出路径上的最佳努力审批撤回（不掩盖原始致命错误）。
    pub(crate) async fn withdraw_pending_asks_best_effort<P: ToolPermission + ?Sized>(
        &mut self,
        ask_token: &CancellationToken,
        batch_token: &CancellationToken,
        permission: &mut P,
        obs: &mut ObservationDispatcher<'_>,
    ) {
        if !self.has_pending_asks() {
            return;
        }
        if let Err(err) = self
            .withdraw_pending_asks(
                TurnInterruptReason::Cancelled,
                ask_token,
                batch_token,
                permission,
                obs,
            )
            .await
        {
            tracing::debug!(
                error = %err,
                "best-effort ask withdrawal failed while propagating fatal error"
            );
        }
    }

    /// 流闭合后第一步：依据 `slots.len()` 精确裁决所有 `DeferredCandidate`（§6.3）。
    ///
    /// - `slots.len() == 1`：确认挂起并生成 1:1 占位结果（零克隆 `original_call`）；
    /// - `slots.len() > 1`：记 `tracing::warn!` 并自动降级走标准 `ToolPermission` 准入。
    pub(crate) async fn resolve_deferred_candidates<H, P, E>(
        &mut self,
        context: &Context,
        executor: &mut Pin<&mut E>,
        env: &mut AdmissionEnv<'_, '_, H, P>,
    ) -> Result<(), LoopError>
    where
        H: AgentLoopHook + ?Sized,
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        let total = self.slots.len();
        while let Some(candidate) = self.deferred_candidates.pop_front() {
            let slot_idx = candidate.slot_idx;
            if total == 1 {
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    let text = match candidate.reason.as_deref() {
                        Some(r) if !r.trim().is_empty() => {
                            format!("[tool execution deferred: {r}]")
                        }
                        _ => "[tool execution deferred]".to_owned(),
                    };
                    let placeholder = ToolResultItem::ok_text(slot.original_call.id.clone(), text);
                    slot.phase = SlotPhase::DeferredByHook { placeholder };
                }
            } else {
                let Some((ordinal, registry_index, original_id, original_name, exec_call)) =
                    self.slots.get(slot_idx).map(|slot| {
                        tracing::warn!(
                            turn = self.turn.into_inner(),
                            ordinal = slot.ordinal,
                            tool_name = %slot.original_call.name,
                            total_tools = total,
                            "PreToolUse::Defer in multi-tool batch downgraded to standard ToolPermission admission"
                        );
                        (
                            slot.ordinal,
                            slot.registry_index,
                            slot.original_call.id.clone(),
                            slot.original_call.name.clone(),
                            slot.original_call.clone(),
                        )
                    })
                else {
                    continue;
                };
                let registry = Arc::clone(&self.registry);
                let descriptor = registry_index
                    .and_then(|idx| registry.entries.get(idx))
                    .map(|t| t.descriptor());
                let phase = self
                    .evaluate_permission_for_call(
                        SlotMeta {
                            slot_idx,
                            ordinal,
                            original_id: &original_id,
                            original_name: &original_name,
                            descriptor,
                        },
                        exec_call,
                        None,
                        context,
                        executor,
                        env,
                    )
                    .await?;
                if let Some(slot) = self.slots.get_mut(slot_idx) {
                    slot.phase = phase;
                }
            }
        }
        Ok(())
    }

    /// 流闭合后第 5–7 步：互斥执行 `on_post_tool_use` / `on_post_tool_use_failure`、
    /// `on_post_tool_batch`，按模型原始顺序紧邻写入全部 `ToolResultItem`，最后统一追加伴生消息。
    pub(crate) async fn finalize_and_write_context<H>(
        mut self,
        ordered_ids: &[ToolCallId],
        batch_tail: TurnBatchTail,
        env: &mut FinalizeEnv<'_, '_, H>,
    ) -> Result<BatchSettlement, LoopError>
    where
        H: AgentLoopHook + ?Sized,
    {
        let mut hook_abort_reason: Option<Arc<str>> = None;
        let registry = Arc::clone(&self.registry);

        // 仅当槽位顺序与模型原始发射顺序不一致时原地重排（常规有序场景零分配）
        let already_ordered = self.slots.len() == ordered_ids.len()
            && self
                .slots
                .iter()
                .zip(ordered_ids.iter())
                .all(|(slot, id)| slot.original_call.id == *id);
        if !already_ordered {
            self.slots.sort_by_key(|slot| {
                match ordered_ids.iter().position(|id| *id == slot.original_call.id) {
                    Some(pos) => (false, pos),
                    None => (true, 0),
                }
            });
        }

        // Step 5: 按模型序执行互斥 on_post_tool_use / on_post_tool_use_failure（仅限真实经执行器产出的槽位）
        for slot in &mut self.slots {
            let descriptor = slot
                .registry_index
                .and_then(|idx| registry.entries.get(idx))
                .map(|t| t.descriptor());
            let Some(desc) = descriptor else {
                continue;
            };

            let effective_in = match slot.rewritten_input.as_ref() {
                Some(rewritten) => rewritten,
                None => &slot.original_call.input,
            };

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
                let post_res = env
                    .hooks
                    .on_post_tool_use(PostToolUseContext {
                        session_id: self.session_id,
                        turn: self.turn,
                        tool_call_id: &slot.original_call.id,
                        tool_name: &slot.original_call.name,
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
                let outcome = handle_hook_result(
                    post_res,
                    env.hooks.name(),
                    CoreHookPoint::PostToolUse,
                    Some(self.turn),
                    env.received_usage,
                    env.obs,
                )
                .await?;

                if let Some(repl) = outcome.replacement {
                    match validate_post_tool_replacement(&repl) {
                        Ok(()) => {
                            item.content = repl.into_vec();
                        }
                        Err(err) => {
                            handle_hook_result::<()>(
                                Err(err),
                                env.hooks.name(),
                                CoreHookPoint::PostToolUse,
                                Some(self.turn),
                                env.received_usage,
                                env.obs,
                            )
                            .await?;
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
                self.deferred_injections
                    .extend(outcome.additional_context);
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
                let fail_res = env
                    .hooks
                    .on_post_tool_use_failure(PostToolUseFailureContext {
                        session_id: self.session_id,
                        turn: self.turn,
                        tool_call_id: &slot.original_call.id,
                        tool_name: &slot.original_call.name,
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
                let outcome = handle_hook_result(
                    fail_res,
                    env.hooks.name(),
                    CoreHookPoint::PostToolUseFailure,
                    Some(self.turn),
                    env.received_usage,
                    env.obs,
                )
                .await?;
                self.deferred_injections
                    .extend(outcome.additional_context);
            }
        }

        // Step 6: 整批 on_post_tool_batch（Context 此时已含本轮 AssistantItem）
        let summaries: Vec<BatchToolSummary<'_>> = self
            .slots
            .iter()
            .map(|slot| {
                let (status, is_error) = match &slot.phase {
                    SlotPhase::Rejected { status, item }
                    | SlotPhase::Executed { status, item, .. } => (*status, item.is_error),
                    SlotPhase::DeferredByHook { .. } | SlotPhase::DeferredFromExecutor(_) => {
                        (ToolResultStatus::Deferred, false)
                    }
                    SlotPhase::PendingApproval
                    | SlotPhase::DeferredCandidate
                    | SlotPhase::Dispatched { .. } => (ToolResultStatus::Cancelled, true),
                };
                BatchToolSummary {
                    tool_call_id: &slot.original_call.id,
                    tool_name: &slot.original_call.name,
                    ordinal: slot.ordinal,
                    status,
                    is_error,
                }
            })
            .collect();

        let batch_res = env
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
        let batch_outcome = handle_hook_result(
            batch_res,
            env.hooks.name(),
            CoreHookPoint::PostToolBatch,
            Some(self.turn),
            env.received_usage,
            env.obs,
        )
        .await?;
        self.deferred_injections
            .extend(batch_outcome.additional_context);
        if let PostToolBatchAction::AbortTurn { reason } = batch_outcome.action
            && hook_abort_reason.is_none()
        {
            hook_abort_reason = Some(reason);
        }

        // Step 7: 按值消费 self.slots，严格邻接写入全部 ToolResultItem（中间绝不穿插任何 UserItem）
        let mut deferred_outcome: Option<Box<DeferredToolOutcome>> = None;
        for slot in self.slots {
            match slot.phase {
                SlotPhase::Rejected { item, .. } | SlotPhase::Executed { item, .. } => {
                    env.context.push(ConversationItem::ToolResult(item));
                }
                SlotPhase::DeferredByHook { placeholder } => {
                    env.context
                        .push(ConversationItem::ToolResult(placeholder.clone()));
                    deferred_outcome = Some(Box::new(DeferredToolOutcome {
                        ordinal: slot.ordinal,
                        tool_call: slot.original_call,
                        placeholder,
                    }));
                }
                SlotPhase::DeferredFromExecutor(def) => {
                    env.context
                        .push(ConversationItem::ToolResult(def.placeholder.clone()));
                    deferred_outcome = Some(def);
                }
                SlotPhase::PendingApproval
                | SlotPhase::DeferredCandidate
                | SlotPhase::Dispatched { .. } => {
                    env.context
                        .push(ConversationItem::ToolResult(ToolResultItem::deny(
                            slot.original_call.id,
                            ToolDenialSource::Cancelled,
                            "tool call did not settle before batch close",
                        )));
                }
            }
        }

        // Step 8: 整批 ToolResultItem 写入后再统一追加 deferred_injections / followup_items / TurnBatchTail
        if !self.deferred_injections.is_empty() {
            apply_hook_injections(
                env.context,
                Some(self.turn),
                self.deferred_injections,
                env.dedup_keys,
                env.obs,
            )
            .await?;
        }
        for item in self.deferred_followup_items {
            env.context.push(ConversationItem::User(item));
        }
        for item in batch_tail.followup_items {
            env.context.push(ConversationItem::User(item));
        }

        Ok(BatchSettlement {
            deferred: deferred_outcome,
            hook_abort_reason,
            tools_signal_stop: batch_tail.stop_turn && !self.any_denied,
        })
    }

    /// 中断抢救（路径 B，§7.2）：
    /// - 撤销全部等待中审批并发 `ToolApprovalWithdrawn`；
    /// - 放行 `finish_stream()` 并排空 `executor.next_outcome()`（保留 `cancel_grace` 内真实完成结果）；
    /// - 若存在 >= 1 条 `ToolUse`：必要时写入半截 `AssistantItem`（按值移入 `original_call` 零克隆），
    ///   为全部 `ToolUse` 按序 1:1 补齐 `ToolResultItem`，再追加事实性中断说明；
    /// - 若 0 条 `ToolUse`：绝不写入半截纯文本！
    pub(crate) async fn salvage_interrupted<P, E>(
        mut self,
        reason: TurnInterruptReason,
        commit_state: AssistantCommitState<'_>,
        executor: &mut Pin<&mut E>,
        env: &mut SalvageEnv<'_, '_, P>,
    ) -> Result<(), LoopError>
    where
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        self.withdraw_pending_asks(
            reason,
            env.ask_token,
            env.batch_token,
            env.permission,
            env.obs,
        )
        .await?;

        executor.as_mut().finish_stream();
        while let Some(outcome) = executor.as_mut().next_outcome().await {
            self.record_executor_outcome(outcome);
        }

        match commit_state {
            AssistantCommitState::Committed { ordered_ids } => {
                if self.slots.is_empty() && ordered_ids.is_empty() {
                    return Ok(());
                }
                let mut written_ids: Vec<ToolCallId> = Vec::with_capacity(self.slots.len());
                for slot in self.slots {
                    written_ids.push(slot.original_call.id.clone());
                    env.context
                        .push(ConversationItem::ToolResult(settle_interrupted_slot(slot)));
                }
                for id in ordered_ids {
                    if !written_ids.contains(id) {
                        env.context
                            .push(ConversationItem::ToolResult(ToolResultItem::deny(
                                id.clone(),
                                ToolDenialSource::Cancelled,
                                "tool call cancelled before admission",
                            )));
                    }
                }
            }
            AssistantCommitState::Uncommitted {
                partial_text,
                partial_thinking,
                model_id,
                reasoning_effort,
            } => {
                if self.slots.is_empty() {
                    // 0 个 ToolUse：不写半截纯文本，保持已领取 Prompt 不可逆留存
                    return Ok(());
                }
                let mut blocks: Vec<ContentBlock> = Vec::with_capacity(self.slots.len() + 2);
                if let Some(thinking) = join_arc_chunks(&partial_thinking) {
                    blocks.push(ContentBlock::Thinking(Thinking::from_text(thinking)));
                }
                if let Some(text) = join_arc_chunks(&partial_text) {
                    blocks.push(ContentBlock::Text(Text::plain(text)));
                }
                let mut results: Vec<ToolResultItem> = Vec::with_capacity(self.slots.len());
                for slot in self.slots {
                    let result = match slot.phase {
                        SlotPhase::Rejected { item, .. } | SlotPhase::Executed { item, .. } => item,
                        SlotPhase::DeferredByHook { placeholder } => placeholder,
                        SlotPhase::DeferredFromExecutor(def) => def.placeholder,
                        SlotPhase::PendingApproval
                        | SlotPhase::DeferredCandidate
                        | SlotPhase::Dispatched { .. } => ToolResultItem::deny(
                            slot.original_call.id.clone(),
                            ToolDenialSource::Cancelled,
                            "tool execution was interrupted before completion",
                        ),
                    };
                    // 按值移入 original_call，零深拷贝 ToolInput
                    blocks.push(ContentBlock::ToolUse(slot.original_call));
                    results.push(result);
                }
                let partial_assistant = AssistantItem::new(
                    ResponseId::now_v7(),
                    now_timestamp(),
                    model_id.clone(),
                    reasoning_effort,
                    blocks,
                );
                env.context
                    .push(ConversationItem::Assistant(partial_assistant));
                for result in results {
                    env.context.push(ConversationItem::ToolResult(result));
                }
            }
        }

        let notice = format!(
            "Turn interrupted ({reason:?}); tool results above reflect completed and cancelled calls."
        );
        let prompt = Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::SystemInjection,
            delivery: Delivery::Steering,
            created_at: now_timestamp(),
            trust: TrustLevel::Internal,
            content: vec![PromptContent::text(notice)],
        };
        env.context.push(ConversationItem::User(UserItem::synthetic(
            prompt,
            SyntheticReason::SystemReminder,
            InputSource::Engine,
        )));

        Ok(())
    }

    /// `AssistantItem` 已写入 `Context` 后若遇致命错误，按模型原始 `ordered_ids` 补齐全部 1:1 `ToolResultItem` 配对
    /// 与审批撤回（含尚未进入 `slots` 的剩余工具），且不掩盖原始致命错误。
    pub(crate) async fn salvage_committed_best_effort<P, E>(
        self,
        ordered_ids: &[ToolCallId],
        executor: &mut Pin<&mut E>,
        env: &mut SalvageEnv<'_, '_, P>,
    ) where
        P: ToolPermission + Send + ?Sized,
        E: TurnToolExecutor + Unpin,
    {
        if let Err(err) = self
            .salvage_interrupted(
                TurnInterruptReason::Cancelled,
                AssistantCommitState::Committed { ordered_ids },
                executor,
                env,
            )
            .await
        {
            tracing::debug!(
                error = %err,
                "best-effort committed salvage failed while propagating fatal error"
            );
        }
    }
}

#[must_use]
fn prompt_forbids_hook_allow(prompt: &PermissionPrompt) -> bool {
    prompt.reasons.iter().any(|(_, detail)| {
        let lower = detail.to_ascii_lowercase();
        lower.contains("human-only")
            || lower.contains("human confirmation")
            || lower.contains("circuit breaker")
    })
}

fn settle_interrupted_slot(slot: ToolSlotRecord) -> ToolResultItem {
    match slot.phase {
        SlotPhase::Rejected { item, .. } | SlotPhase::Executed { item, .. } => item,
        SlotPhase::DeferredByHook { placeholder } => placeholder,
        SlotPhase::DeferredFromExecutor(def) => def.placeholder,
        SlotPhase::PendingApproval
        | SlotPhase::DeferredCandidate
        | SlotPhase::Dispatched { .. } => ToolResultItem::deny(
            slot.original_call.id,
            ToolDenialSource::Cancelled,
            "tool execution was interrupted before completion",
        ),
    }
}

fn join_arc_chunks(chunks: &[Arc<str>]) -> Option<String> {
    let total_len: usize = chunks.iter().map(|c| c.len()).sum();
    if total_len == 0 {
        return None;
    }
    let mut joined = String::with_capacity(total_len);
    for chunk in chunks {
        joined.push_str(chunk);
    }
    Some(joined)
}
