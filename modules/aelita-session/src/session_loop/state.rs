//! `LoopDriver`：单点事件投递、命令/邮箱分发、空闲仲裁、协作取消、非阻塞 Busy Fork 与唯一归还路径。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{QueueRecord, QueueRecordKind, drain_and_reduce};
use aelita_agent_loop::{ActiveModelConfig, InferencePatch, LoopControlCommand, LoopEnd, LoopError};
use aelita_events::{
    ConfigChange, ConfigScope, Event, HookPoint, ObservationReceiver, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigSource, HookError,
    HookErrorSeverity, SessionEndContext, ToolsUpdateAction, ToolsUpdateContext,
};
use aelita_permission::PolicyLock;
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::{HookName, PromptId, SessionId, ToolName};
use aelita_types::prompt::PromptContent;
use serde_json::Value;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::control::{
    ControlDisposition, ControlReply, ForkReply, SessionCommand, SessionControlError, json_value,
};
use crate::data::{DeferredRecord, ForkRequest, build_forked_data, build_forked_data_owned};
use crate::mail::{MailReceipt, SessionMail, SessionMailError};
use crate::paths::SessionPaths;
use crate::storage::{
    SessionStorageError, ensure_session_not_exists, load_session, save_new_session_atomic,
    save_session_atomic,
};

use super::run::{now_timestamp, spawn_agent_loop_run, spawn_manual_compaction_run};
use super::types::{
    DeferredOp, Occupancy, OwnerCommand, RunCompletion, RunOutcome, SessionEvent,
    SessionExitReason, SessionLoopConfig, SessionLoopError, SessionRunData,
};
use super::usage::{UsageOverflowError, UsageTracker};

pub(super) enum LoopEffect {
    Continue,
    Exit(SessionExitReason),
    Fail(SessionLoopError),
}

fn reply_dropped<T>(sent: Result<(), T>, what: &str) {
    if sent.is_err() {
        tracing::debug!("{what} reply receiver dropped");
    }
}

pub(super) fn merge_error(
    existing: Option<SessionLoopError>,
    next: SessionLoopError,
) -> Option<SessionLoopError> {
    match existing {
        None => Some(next),
        Some(SessionLoopError::EventChannelClosed)
            if matches!(next, SessionLoopError::EventChannelClosed) =>
        {
            Some(SessionLoopError::EventChannelClosed)
        }
        Some(source) => Some(SessionLoopError::Cleanup {
            source: Box::new(source),
            cleanup: Box::new(next),
        }),
    }
}

pub(crate) fn has_effective_content(content: &[PromptContent]) -> bool {
    content
        .iter()
        .any(|p| !matches!(p, PromptContent::Text(t) if t.as_str().trim().is_empty()))
}

fn inference_patch_changes(
    cur: &ActiveModelConfig,
    patch: &InferencePatch,
) -> Option<Vec<ConfigChange>> {
    let InferencePatch {
        max_output_tokens,
        reasoning_effort,
        reasoning_config,
        temperature,
        top_p,
        text_verbosity,
        service_tier,
        prompt_cache_key,
        store,
        user_id,
        container_id,
        hosted_tools,
        output_format,
        stop_sequences,
        sampler_options,
    } = patch;
    let mut out = Vec::new();
    if let Some(next) = max_output_tokens {
        out.push(ConfigChange {
            key: Arc::from("max_output_tokens"),
            previous: Some(Value::from(cur.window_spec.max_output_tokens.into_inner())),
            current: Some(Value::from(next.into_inner())),
        });
    }
    if let Some(next) = reasoning_effort {
        out.push(ConfigChange {
            key: Arc::from("reasoning_effort"),
            previous: Some(json_value("reasoning_effort", &cur.reasoning_effort)),
            current: Some(json_value("reasoning_effort", next)),
        });
    }
    if let Some(next) = hosted_tools {
        out.push(ConfigChange {
            key: Arc::from("hosted_tools"),
            previous: Some(json_value("hosted_tools", &cur.hosted_tools)),
            current: Some(json_value("hosted_tools", next)),
        });
    }
    if let Some(next) = reasoning_config {
        out.push(ConfigChange {
            key: Arc::from("reasoning_config"),
            previous: cur
                .reasoning_config
                .as_ref()
                .map(|v| Value::String(format!("{v:?}"))),
            current: next.as_ref().map(|v| Value::String(format!("{v:?}"))),
        });
    }
    if let Some(next) = sampler_options {
        out.push(ConfigChange {
            key: Arc::from("sampler_options"),
            previous: Some(Value::String(format!("{:?}", cur.sampler_options))),
            current: Some(Value::String(format!("{next:?}"))),
        });
    }
    macro_rules! push_opt_patch {
        ($(($key:expr, $cur:expr, $patch:expr)),+ $(,)?) => {
            $(if let Some(next) = $patch {
                out.push(ConfigChange {
                    key: Arc::from($key),
                    previous: $cur.as_ref().map(|v| json_value($key, v)),
                    current: next.as_ref().map(|v| json_value($key, v)),
                });
            })+
        };
    }
    push_opt_patch!(
        ("temperature", &cur.temperature, temperature),
        ("top_p", &cur.top_p, top_p),
        ("text_verbosity", &cur.text_verbosity, text_verbosity),
        ("service_tier", &cur.service_tier, service_tier),
        ("prompt_cache_key", &cur.prompt_cache_key, prompt_cache_key),
        ("store", &cur.store, store),
        ("user_id", &cur.user_id, user_id),
        ("container_id", &cur.container_id, container_id),
        ("output_format", &cur.output_format, output_format),
        ("stop_sequences", &cur.stop_sequences, stop_sequences),
    );
    (!out.is_empty()).then_some(out)
}

fn model_switch_changes(prev: &ActiveModelConfig, next: &ActiveModelConfig) -> Vec<ConfigChange> {
    let redact_ep = |m: &ActiveModelConfig| {
        Value::String(format!(
            "{} ({:?})",
            m.endpoint.base_url.as_str(),
            m.endpoint.auth_scheme
        ))
    };
    vec![
        ConfigChange {
            key: Arc::from("model_id"),
            previous: Some(Value::String(prev.window_spec.model_id.as_str().to_owned())),
            current: Some(Value::String(next.window_spec.model_id.as_str().to_owned())),
        },
        ConfigChange {
            key: Arc::from("protocol"),
            previous: Some(json_value("protocol", &prev.window_spec.protocol)),
            current: Some(json_value("protocol", &next.window_spec.protocol)),
        },
        ConfigChange {
            key: Arc::from("endpoint"),
            previous: Some(redact_ep(prev)),
            current: Some(redact_ep(next)),
        },
    ]
}

fn same_paths(a: &SessionPaths, b: &SessionPaths) -> bool {
    a.dir == b.dir || a.meta == b.meta || a.context == b.context
}

fn sync_meta_from_idle(data: &mut SessionRunData, usage: &UsageTracker) -> bool {
    data.meta.usage = usage.total;
    data.meta.next_turn = data.loop_state.next_turn;
    let same = data.meta.discovered_tools.len() == data.tool_state.discovered_tools.len()
        && data
            .tool_state
            .discovered_tools
            .iter()
            .all(|n| data.meta.discovered_tools.iter().any(|m| m.as_ref() == n));
    if same {
        return false;
    }
    data.meta.discovered_tools = data
        .tool_state
        .discovered_tools
        .iter()
        .filter_map(|name| match ToolName::try_new(Arc::clone(name)) {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::warn!(tool_name = %name, error = %err, "skipping invalid tool name");
                None
            }
        })
        .collect();
    true
}

pub(super) struct LoopDriver {
    pub(super) session_id: SessionId,
    pub(super) paths: Arc<SessionPaths>,
    pub(super) hook_name: HookName,
    pub(super) policy_lock: PolicyLock,
    pub(super) occupancy: Option<Occupancy>,
    pub(super) deferred_ops: VecDeque<DeferredOp>,
    pub(super) compact_pending: Option<Option<Arc<str>>>,
    pub(super) usage: UsageTracker,
    pub(super) pending_preempt: Option<PromptId>,
    pub(super) disk_dirty: bool,
    pub(super) deferred_resumed: bool,
    pub(super) owner_closed: bool,
    pub(super) commands_closed: bool,
    pub(super) mail_closed: bool,
    pub(super) evict_reply: Option<oneshot::Sender<Result<(), SessionLoopError>>>,
    pub(super) close_reply: Option<oneshot::Sender<()>>,
    pub(super) in_flight_forks: Vec<(SessionPaths, JoinHandle<()>)>,
    pub(super) config: SessionLoopConfig,
}

impl LoopDriver {
    pub(super) fn try_new(
        config: SessionLoopConfig,
        data: Box<SessionRunData>,
    ) -> Result<Self, SessionLoopError> {
        if data.meta.identity.id != config.session_id {
            return Err(SessionLoopError::InvalidConfig(Box::new(
                LoopError::InvalidConfig {
                    detail: format!(
                        "session_id mismatch: config={} data={}",
                        config.session_id, data.meta.identity.id
                    ),
                },
            )));
        }
        data.config
            .loop_config
            .validate()
            .map_err(|err| SessionLoopError::InvalidConfig(Box::new(err)))?;
        let (session_id, paths, hook_name, policy_lock, usage) = (
            config.session_id,
            Arc::clone(&data.paths),
            config.hook_name.clone(),
            data.permission.config.policy_lock,
            UsageTracker::from_initial(data.meta.usage),
        );
        Ok(Self {
            session_id,
            paths,
            hook_name,
            policy_lock,
            occupancy: Some(Occupancy::Idle(data)),
            deferred_ops: VecDeque::new(),
            compact_pending: None,
            usage,
            pending_preempt: None,
            disk_dirty: false,
            deferred_resumed: false,
            owner_closed: false,
            commands_closed: false,
            mail_closed: false,
            evict_reply: None,
            close_reply: None,
            in_flight_forks: Vec::new(),
            config,
        })
    }

    pub(super) fn has_active_run(&self) -> bool {
        matches!(self.occupancy, Some(Occupancy::Busy(_)))
    }
    pub(super) fn all_inputs_closed(&self) -> bool {
        self.owner_closed && self.commands_closed && self.mail_closed
    }

    fn idle(&self) -> Result<&SessionRunData, SessionLoopError> {
        match &self.occupancy {
            Some(Occupancy::Idle(d)) => Ok(d),
            _ => Err(SessionLoopError::OccupancyLost),
        }
    }
    fn idle_mut(&mut self) -> Result<&mut SessionRunData, SessionLoopError> {
        match &mut self.occupancy {
            Some(Occupancy::Idle(d)) => Ok(d),
            _ => Err(SessionLoopError::OccupancyLost),
        }
    }
    pub(super) fn take_idle(&mut self) -> Option<Box<SessionRunData>> {
        match self.occupancy.take() {
            Some(Occupancy::Idle(d)) => Some(d),
            other => {
                self.occupancy = other;
                None
            }
        }
    }

    #[inline]
    pub(super) async fn publish_event(&mut self, event: Event) -> Result<(), SessionLoopError> {
        if let Event::PromptAdded { prompt_id, .. } = &event
            && self.pending_preempt == Some(*prompt_id)
        {
            self.pending_preempt = None;
        }
        let Some(tx) = &self.config.event_tx else {
            return Ok(());
        };
        let persistable = event.is_persistable();
        let rec = SessionEvent {
            session_id: self.session_id,
            event,
        };
        if persistable {
            tx.send(rec)
                .await
                .map_err(|_closed| SessionLoopError::EventChannelClosed)
        } else {
            match tx.try_send(rec) {
                Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
                Err(TrySendError::Closed(_)) => Err(SessionLoopError::EventChannelClosed),
            }
        }
    }

    async fn settle_hook<T>(
        &mut self,
        point: HookPoint,
        res: Result<T, HookError>,
        on_ok: impl FnOnce(T) -> bool,
    ) -> Result<bool, SessionLoopError> {
        match res {
            Ok(outcome) => {
                let failures = match &mut self.occupancy {
                    Some(Occupancy::Idle(d)) => d.hooks.take_failures(),
                    _ => Vec::new(),
                };
                for rec in failures {
                    if let Some(hp) = rec.point.to_event_hook_point() {
                        self.publish_event(Event::HookFailed {
                            turn: rec.turn,
                            hook_name: rec.hook_name,
                            hook_point: hp,
                            failure: rec.kind,
                            message: rec.message,
                        })
                        .await?;
                    }
                }
                Ok(on_ok(outcome))
            }
            Err(err) => {
                if let Some(Occupancy::Idle(d)) = &mut self.occupancy {
                    let _ = d.hooks.take_failures();
                }
                if err.severity() == HookErrorSeverity::Fatal {
                    return Err(SessionLoopError::HookFatal(err));
                }
                self.publish_event(Event::HookFailed {
                    turn: None,
                    hook_name: self.hook_name.clone(),
                    hook_point: point,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                })
                .await?;
                Ok(true)
            }
        }
    }

    pub(super) fn handle_mail(&mut self, mail: SessionMail) {
        let (prompt_id, kind, record, reply) = match mail {
            SessionMail::Push {
                prompt,
                follow_up,
                reply,
            } => {
                if !has_effective_content(&prompt.content) {
                    reply_dropped(reply.send(Err(SessionMailError::EmptyContent)), "mail_push");
                    return;
                }
                (
                    prompt.id,
                    QueueRecordKind::Push,
                    QueueRecord::Push { prompt, follow_up },
                    reply,
                )
            }
            SessionMail::Replace {
                prompt,
                follow_up,
                reply,
            } => {
                if !has_effective_content(&prompt.content) {
                    reply_dropped(
                        reply.send(Err(SessionMailError::EmptyContent)),
                        "mail_replace",
                    );
                    return;
                }
                (
                    prompt.id,
                    QueueRecordKind::Replace,
                    QueueRecord::Replace { prompt, follow_up },
                    reply,
                )
            }
            SessionMail::Remove { id, at, reply } => (
                id,
                QueueRecordKind::Remove,
                QueueRecord::Remove { id, at },
                reply,
            ),
            SessionMail::Hold { id, at, reply } => (
                id,
                QueueRecordKind::Hold,
                QueueRecord::Hold { id, at },
                reply,
            ),
            SessionMail::Unhold { id, at, reply } => (
                id,
                QueueRecordKind::Unhold,
                QueueRecord::Unhold { id, at },
                reply,
            ),
        };
        let res = self
            .config
            .prompt_tx
            .send(record)
            .map(|()| MailReceipt {
                prompt_id,
                record: kind,
            })
            .map_err(|_closed| SessionMailError::Closed);
        reply_dropped(reply.send(res), "session_mail");
    }

    pub(super) fn handle_owner_command(&mut self, command: OwnerCommand) -> LoopEffect {
        match command {
            OwnerCommand::Evict { reason, reply } => match &self.occupancy {
                Some(Occupancy::Idle(_)) => {
                    self.evict_reply = Some(reply);
                    LoopEffect::Exit(SessionExitReason::Evicted(reason))
                }
                Some(Occupancy::Busy(_)) => {
                    reply_dropped(reply.send(Err(SessionLoopError::Busy)), "owner_evict");
                    LoopEffect::Continue
                }
                None => {
                    reply_dropped(
                        reply.send(Err(SessionLoopError::OccupancyLost)),
                        "owner_evict",
                    );
                    LoopEffect::Fail(SessionLoopError::OccupancyLost)
                }
            },
            OwnerCommand::Close {
                reason,
                message,
                reply,
            } => {
                self.close_reply = Some(reply);
                LoopEffect::Exit(SessionExitReason::Closed { reason, message })
            }
        }
    }

    async fn dispatch_deferrable(&mut self, op: DeferredOp, reply: ControlReply) -> LoopEffect {
        match &self.occupancy {
            Some(Occupancy::Idle(_)) => match self.apply_idle_op(op).await {
                Ok(Ok(changed)) => {
                    reply_dropped(
                        reply.send(Ok(if changed {
                            ControlDisposition::Applied
                        } else {
                            ControlDisposition::NoOp
                        })),
                        "ctrl",
                    );
                    LoopEffect::Continue
                }
                Ok(Err(err)) => {
                    reply_dropped(reply.send(Err(err)), "ctrl");
                    LoopEffect::Continue
                }
                Err(err) => {
                    reply_dropped(reply.send(Err(SessionControlError::Closed)), "ctrl");
                    LoopEffect::Fail(err)
                }
            },
            Some(Occupancy::Busy(_)) => {
                self.deferred_ops.push_back(op);
                reply_dropped(reply.send(Ok(ControlDisposition::Deferred)), "ctrl");
                LoopEffect::Continue
            }
            None => {
                reply_dropped(reply.send(Err(SessionControlError::Closed)), "ctrl");
                LoopEffect::Continue
            }
        }
    }

    pub(super) async fn handle_command(&mut self, command: SessionCommand) -> LoopEffect {
        if !self.has_active_run()
            && let Err(err) = self.apply_deferred().await
        {
            reply_closed_cmd(command);
            return LoopEffect::Fail(err);
        }
        match command {
            SessionCommand::Interrupt { reason, reply } => match self.cancel_active(reason).await {
                Ok(changed) => {
                    reply_dropped(
                        reply.send(Ok(if changed {
                            ControlDisposition::Applied
                        } else {
                            ControlDisposition::NoOp
                        })),
                        "interrupt",
                    );
                    LoopEffect::Continue
                }
                Err(err) => {
                    reply_dropped(
                        reply.send(Err(SessionControlError::ActiveRunUnavailable)),
                        "interrupt",
                    );
                    LoopEffect::Fail(err)
                }
            },
            SessionCommand::Preempt { prompt_id, reply } => {
                let res = match &self.occupancy {
                    Some(Occupancy::Idle(_)) => {
                        self.pending_preempt = Some(prompt_id);
                        Ok(ControlDisposition::Applied)
                    }
                    Some(Occupancy::Busy(a)) => match &a.control_tx {
                        Some(tx) if tx.send(LoopControlCommand::Preempt { prompt_id }).is_ok() => {
                            Ok(ControlDisposition::Forwarded)
                        }
                        Some(_) => {
                            self.pending_preempt = Some(prompt_id);
                            Ok(ControlDisposition::Deferred)
                        }
                        None => {
                            self.pending_preempt = Some(prompt_id);
                            a.cancel.cancel();
                            Ok(ControlDisposition::Deferred)
                        }
                    },
                    None => Err(SessionControlError::Closed),
                };
                reply_dropped(reply.send(res), "preempt");
                LoopEffect::Continue
            }
            SessionCommand::UpdateInference {
                source,
                patch,
                reply,
            } => {
                self.dispatch_deferrable(DeferredOp::UpdateInference { source, patch }, reply)
                    .await
            }
            SessionCommand::SwitchModel {
                source,
                next_model,
                reply,
            } => {
                self.dispatch_deferrable(DeferredOp::SwitchModel { source, next_model }, reply)
                    .await
            }
            SessionCommand::SwapToolRegistry {
                next_registry,
                activated,
                deactivated,
                reply,
            } => {
                self.dispatch_deferrable(
                    DeferredOp::SwapToolRegistry {
                        next_registry,
                        activated,
                        deactivated,
                    },
                    reply,
                )
                .await
            }
            SessionCommand::UpdateLoopConfig {
                source,
                patch,
                reply,
            } => {
                if let Err(err) = patch.validate() {
                    reply_dropped(
                        reply.send(Err(SessionControlError::InvalidLoopConfig(err))),
                        "loop_cfg",
                    );
                    return LoopEffect::Continue;
                }
                self.dispatch_deferrable(DeferredOp::UpdateLoopConfig { source, patch }, reply)
                    .await
            }
            SessionCommand::SetPermissionMode { mode, reply } => {
                if let Err(err) = self.policy_lock.check_mode(mode) {
                    reply_dropped(
                        reply.send(Err(SessionControlError::Permission(err))),
                        "perm_mode",
                    );
                    return LoopEffect::Continue;
                }
                self.dispatch_deferrable(DeferredOp::SetPermissionMode(mode), reply)
                    .await
            }
            SessionCommand::SwitchMode {
                mode,
                reason,
                reply,
            } => {
                self.dispatch_deferrable(DeferredOp::SwitchMode { mode, reason }, reply)
                    .await
            }
            SessionCommand::ForceCompact {
                custom_instructions,
                reply,
            } => {
                let res = match self.occupancy.as_ref() {
                    Some(Occupancy::Idle(_)) => match self.take_idle() {
                        Some(mut data) => {
                            let _ = sync_meta_from_idle(&mut data, &self.usage);
                            let active = spawn_manual_compaction_run(
                                data,
                                custom_instructions,
                                self.hook_name.clone(),
                                &self.config,
                            );
                            self.occupancy = Some(Occupancy::Busy(active));
                            Ok(ControlDisposition::Applied)
                        }
                        None => Err(SessionControlError::Closed),
                    },
                    Some(Occupancy::Busy(_)) => {
                        self.compact_pending = Some(custom_instructions);
                        Ok(ControlDisposition::Deferred)
                    }
                    None => Err(SessionControlError::Closed),
                };
                reply_dropped(reply.send(res), "force_compact");
                LoopEffect::Continue
            }
            SessionCommand::ResolveDeferred { result, reply } => match &self.occupancy {
                Some(Occupancy::Idle(_)) => match self.apply_idle_resolve_deferred(*result).await {
                    Ok(Ok(())) => {
                        reply_dropped(
                            reply.send(Ok(ControlDisposition::Applied)),
                            "resolve_deferred",
                        );
                        LoopEffect::Continue
                    }
                    Ok(Err(err)) => {
                        reply_dropped(reply.send(Err(err)), "resolve_deferred");
                        LoopEffect::Continue
                    }
                    Err(err) => {
                        reply_dropped(
                            reply.send(Err(SessionControlError::Closed)),
                            "resolve_deferred",
                        );
                        LoopEffect::Fail(err)
                    }
                },
                Some(Occupancy::Busy(_)) => {
                    reply_dropped(
                        reply.send(Err(SessionControlError::DeferredBusy)),
                        "resolve_deferred",
                    );
                    LoopEffect::Continue
                }
                None => {
                    reply_dropped(
                        reply.send(Err(SessionControlError::Closed)),
                        "resolve_deferred",
                    );
                    LoopEffect::Continue
                }
            },
            SessionCommand::Fork { request, reply } => {
                self.handle_fork(*request, reply).await;
                LoopEffect::Continue
            }
        }
    }

    async fn handle_fork(&mut self, request: ForkRequest, reply: ForkReply) {
        if same_paths(&request.target_paths, &self.paths) {
            reply_dropped(reply.send(Err(SessionControlError::ForkSamePaths)), "fork");
            return;
        }
        self.in_flight_forks.retain(|(_, h)| !h.is_finished());
        if self
            .in_flight_forks
            .iter()
            .any(|(p, _)| same_paths(p, &request.target_paths))
        {
            reply_dropped(
                reply.send(Err(SessionControlError::Storage(
                    SessionStorageError::AlreadyExists {
                        path: request.target_paths.meta.to_path_buf(),
                    },
                ))),
                "fork",
            );
            return;
        }
        match &mut self.occupancy {
            Some(Occupancy::Idle(data)) => {
                let res = async {
                    ensure_session_not_exists(&request.target_paths).await?;
                    let _ = sync_meta_from_idle(data, &self.usage);
                    let (meta, ctx) =
                        build_forked_data(&data.meta, &data.context, &request, now_timestamp())
                            .map_err(|err| SessionControlError::Fork(Box::new(err)))?;
                    save_new_session_atomic(&request.target_paths, &meta, &ctx).await?;
                    Ok(request.target_paths)
                }
                .await;
                reply_dropped(reply.send(res), "fork");
            }
            Some(Occupancy::Busy(_)) => {
                let src = Arc::clone(&self.paths);
                let target_track = request.target_paths.clone();
                let handle = tokio::spawn(async move {
                    let res = async {
                        let target = request.target_paths.clone();
                        ensure_session_not_exists(&target).await?;
                        let (disk_meta, disk_ctx) = load_session(&src).await?;
                        let (meta, ctx) =
                            build_forked_data_owned(disk_meta, disk_ctx, request, now_timestamp())
                                .map_err(|err| SessionControlError::Fork(Box::new(err)))?;
                        save_new_session_atomic(&target, &meta, &ctx).await?;
                        Ok(target)
                    }
                    .await;
                    reply_dropped(reply.send(res), "fork");
                });
                self.in_flight_forks.push((target_track, handle));
            }
            None => reply_dropped(reply.send(Err(SessionControlError::Closed)), "fork"),
        }
    }

    async fn apply_config_change(
        &mut self,
        source: ConfigSource,
        changes: Option<Vec<ConfigChange>>,
        mutate: impl FnOnce(&mut SessionRunData),
    ) -> Result<bool, SessionLoopError> {
        let Some(changes) = changes else {
            return Ok(false);
        };
        let sid = self.session_id;
        let res = {
            let d = self.idle_mut()?;
            d.hooks
                .on_config_change(ConfigChangeContext {
                    session_id: sid,
                    scope: ConfigScope::Runtime,
                    source,
                    changes: &changes,
                    services: &d.services,
                })
                .await
        };
        if !self
            .settle_hook(HookPoint::ConfigChange, res, |o| {
                source == ConfigSource::ManagedPolicy
                    || matches!(o.action, ConfigChangeAction::Allow)
            })
            .await?
        {
            return Ok(false);
        }
        mutate(self.idle_mut()?);
        self.publish_event(Event::SessionConfigChanged {
            scope: ConfigScope::Runtime,
            changes,
        })
        .await?;
        Ok(true)
    }

    async fn apply_idle_op(
        &mut self,
        op: DeferredOp,
    ) -> Result<Result<bool, SessionControlError>, SessionLoopError> {
        match op {
            DeferredOp::UpdateInference { source, patch } => {
                let changes = inference_patch_changes(&self.idle()?.config.active_model, &patch);
                self.apply_config_change(source, changes, |d| {
                    patch.apply_to(&mut d.config.active_model)
                })
                .await
                .map(Ok)
            }
            DeferredOp::SwitchModel { source, next_model } => {
                let changes = Some(model_switch_changes(
                    &self.idle()?.config.active_model,
                    &next_model,
                ));
                self.apply_config_change(source, changes, |d| {
                    let prev_w = u64::from(
                        d.config
                            .active_model
                            .window_spec
                            .context_window
                            .into_inner(),
                    );
                    let next_w = u64::from(next_model.window_spec.context_window.into_inner());
                    d.compaction_state.guard.on_model_http_200();
                    d.compaction_state.on_model_switched(prev_w, next_w);
                    d.config.active_model = *next_model;
                })
                .await
                .map(Ok)
            }
            DeferredOp::UpdateLoopConfig { source, patch } => {
                let changes = patch.changes(&self.idle()?.config.loop_config);
                self.apply_config_change(source, changes, |d| {
                    patch.apply_to(&mut d.config.loop_config)
                })
                .await
                .map(Ok)
            }
            DeferredOp::SwapToolRegistry {
                next_registry,
                activated,
                deactivated,
            } => {
                let sid = self.session_id;
                let res = {
                    let d = self.idle_mut()?;
                    d.hooks
                        .on_tools_update(ToolsUpdateContext {
                            session_id: sid,
                            turn: None,
                            revision: next_registry.revision,
                            activated: &activated,
                            deactivated: &deactivated,
                            services: &d.services,
                        })
                        .await
                };
                if !self
                    .settle_hook(HookPoint::ToolsUpdate, res, |o| {
                        matches!(o.action, ToolsUpdateAction::Allow)
                    })
                    .await?
                {
                    return Ok(Ok(false));
                }
                self.idle_mut()?.tool_state.swap_registry(next_registry);
                self.publish_event(Event::DynamicToolsActivated {
                    turn: None,
                    activated,
                    deactivated,
                })
                .await?;
                Ok(Ok(true))
            }
            DeferredOp::SetPermissionMode(mode) => {
                let d = self.idle_mut()?;
                if d.permission.mode == mode {
                    return Ok(Ok(false));
                }
                Ok(d.permission
                    .set_mode(mode)
                    .map(|()| true)
                    .map_err(SessionControlError::Permission))
            }
            DeferredOp::SwitchMode { mode, reason } => {
                let d = self.idle_mut()?;
                if d.config.mode == mode {
                    return Ok(Ok(false));
                }
                let prev = d.config.mode.clone();
                d.config.mode = mode.clone();
                self.publish_event(Event::ModeChanged {
                    previous_mode: Some(prev),
                    current_mode: mode,
                    reason,
                })
                .await?;
                Ok(Ok(true))
            }
        }
    }

    async fn apply_idle_resolve_deferred(
        &mut self,
        result: ToolResultItem,
    ) -> Result<Result<(), SessionControlError>, SessionLoopError> {
        let usage = self.usage;
        let data = self.idle_mut()?;
        let Some(deferred) = &data.meta.deferred_call else {
            return Ok(Err(SessionControlError::NoDeferredCall));
        };
        if result.tool_call_id != deferred.tool_call.id {
            return Ok(Err(SessionControlError::DeferredCallMismatch {
                expected: deferred.tool_call.id.clone(),
                actual: result.tool_call_id,
            }));
        }
        let target_id = deferred.tool_call.id.clone();
        let Some(slot) = data
            .context
            .conversations_mut()
            .iter_mut()
            .rev()
            .find_map(|item| match item {
                ConversationItem::ToolResult(tr) if tr.tool_call_id == target_id => Some(tr),
                _ => None,
            })
        else {
            return Ok(Err(SessionControlError::DeferredPlaceholderNotFound {
                tool_call_id: target_id,
            }));
        };
        *slot = result;
        data.meta.deferred_call = None;
        let _ = sync_meta_from_idle(data, &usage);
        if let Err(err) = save_session_atomic(&data.paths, &data.meta, &data.context).await {
            self.disk_dirty = true;
            self.config.close_token.cancel();
            return Err(SessionLoopError::Storage(err));
        }
        self.disk_dirty = false;
        self.deferred_resumed = true;
        Ok(Ok(()))
    }

    async fn apply_deferred(&mut self) -> Result<(), SessionLoopError> {
        if !matches!(self.occupancy, Some(Occupancy::Idle(_))) {
            return Ok(());
        }
        while let Some(op) = self.deferred_ops.pop_front() {
            match self.apply_idle_op(op).await? {
                Ok(_) => {}
                Err(SessionControlError::Permission(err)) => {
                    return Err(SessionLoopError::Permission(err));
                }
                Err(err) => tracing::warn!(%err, "deferred session operation skipped"),
            }
        }
        Ok(())
    }

    pub(super) async fn apply_and_decide(&mut self) -> Result<(), SessionLoopError> {
        self.apply_deferred().await?;
        if let Some(instructions) = self.compact_pending.take() {
            let mut data = self.take_idle().ok_or(SessionLoopError::OccupancyLost)?;
            let _ = sync_meta_from_idle(&mut data, &self.usage);
            let active = spawn_manual_compaction_run(
                data,
                instructions,
                self.hook_name.clone(),
                &self.config,
            );
            self.occupancy = Some(Occupancy::Busy(active));
            return Ok(());
        }
        let should_start = {
            let (preempt, resumed) = (self.pending_preempt, self.deferred_resumed);
            let data = self.idle_mut()?;
            let _ = drain_and_reduce(&mut data.prompt_rx, &mut data.pending_queue);
            let clear_preempt = preempt.is_some_and(|id| data.pending_queue.consumed.contains(&id));
            let ready = data.meta.deferred_call.is_none()
                && (resumed || data.pending_queue.pending.iter().any(|e| !e.held));
            if clear_preempt {
                self.pending_preempt = None;
            }
            ready
        };
        if should_start {
            self.deferred_resumed = false;
            let preempt = self.pending_preempt.take();
            let mut data = self.take_idle().ok_or(SessionLoopError::OccupancyLost)?;
            let _ = sync_meta_from_idle(&mut data, &self.usage);
            let active = spawn_agent_loop_run(data, preempt, &self.config);
            self.occupancy = Some(Occupancy::Busy(active));
        }
        Ok(())
    }

    pub(super) async fn cancel_active(
        &mut self,
        reason: TurnInterruptReason,
    ) -> Result<bool, SessionLoopError> {
        let Some(Occupancy::Busy(active)) = &self.occupancy else {
            return Ok(false);
        };
        if let Some(tx) = &active.control_tx
            && let Err(err) = tx.send(LoopControlCommand::Interrupt { reason })
        {
            tracing::debug!(%err, "active loop control channel closed before interrupt");
        }
        active.cancel.cancel();

        let mut publish_err = None;
        let completion = loop {
            let Some(Occupancy::Busy(a)) = &mut self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            if let Some(obs_rx) = a.obs_rx.as_mut() {
                tokio::select! {
                    biased;
                    ev = obs_rx.recv() => match ev {
                        Some(event) => if let Err(err) = self.publish_event(event).await {
                            self.config.close_token.cancel();
                            publish_err = merge_error(publish_err, err);
                        },
                        None => a.obs_rx = None,
                    },
                    res = &mut a.handle => break res,
                }
            } else {
                break (&mut a.handle).await;
            }
        };

        let Some(Occupancy::Busy(active)) = self.occupancy.take() else {
            return Err(SessionLoopError::OccupancyLost);
        };
        let restore_res = match completion {
            Ok(comp) => self.restore_idle(comp, active.obs_rx).await.map(|()| true),
            Err(join_err) => Err(SessionLoopError::ActiveTaskLost(join_err)),
        };
        match (publish_err, restore_res) {
            (None, res) => res,
            (Some(err), Ok(_)) => Err(err),
            (Some(src), Err(cleanup)) => match merge_error(Some(src), cleanup) {
                Some(e) => Err(e),
                None => Ok(true),
            },
        }
    }

    pub(super) async fn restore_idle(
        &mut self,
        completion: Box<RunCompletion>,
        obs_rx: Option<ObservationReceiver>,
    ) -> Result<(), SessionLoopError> {
        let RunCompletion {
            mut data,
            outcome,
            usage_delta,
            unconsumed_controls,
            persist_error,
            usage_overflow,
        } = *completion;
        if !unconsumed_controls.is_empty() {
            let mut merged = VecDeque::new();
            let (mut unconsumed_compact, mut unconsumed_preempt) = (None, None);
            for cmd in unconsumed_controls {
                match cmd {
                    LoopControlCommand::UpdateInference { source, patch, .. } => {
                        merged.push_back(DeferredOp::UpdateInference { source, patch })
                    }
                    LoopControlCommand::SwitchModel {
                        source, next_model, ..
                    } => merged.push_back(DeferredOp::SwitchModel { source, next_model }),
                    LoopControlCommand::SwapToolRegistry {
                        next_registry,
                        activated,
                        deactivated,
                    } => merged.push_back(DeferredOp::SwapToolRegistry {
                        next_registry,
                        activated,
                        deactivated,
                    }),
                    LoopControlCommand::ForceCompact {
                        custom_instructions,
                    } => unconsumed_compact = Some(custom_instructions),
                    LoopControlCommand::Preempt { prompt_id } => {
                        unconsumed_preempt = Some(prompt_id)
                    }
                    LoopControlCommand::Interrupt { .. } => {}
                }
            }
            if self.compact_pending.is_none() {
                self.compact_pending = unconsumed_compact;
            }
            if self.pending_preempt.is_none() {
                self.pending_preempt = unconsumed_preempt;
            }
            merged.append(&mut self.deferred_ops);
            self.deferred_ops = merged;
        }

        let had_persist_err = persist_error.is_some();
        let mut fatal_err = match (persist_error, usage_overflow) {
            (Some(err), _) => {
                self.config.close_token.cancel();
                Some(SessionLoopError::Storage(err))
            }
            (None, true) => {
                self.config.close_token.cancel();
                Some(SessionLoopError::UsageOverflow(UsageOverflowError))
            }
            (None, false) => None,
        };

        let mut hook_fatal = false;
        match outcome {
            RunOutcome::AgentLoop(Ok(LoopEnd::Deferred(s))) => {
                data.meta.deferred_call = Some(DeferredRecord::from(*s))
            }
            RunOutcome::AgentLoop(Ok(_)) => data.meta.deferred_call = None,
            RunOutcome::AgentLoop(Err(err)) => {
                data.meta.deferred_call = None;
                if !had_persist_err && err.is_fatal() {
                    self.config.close_token.cancel();
                    let mapped = match err {
                        LoopError::HookFatal { source, .. } => {
                            hook_fatal = true;
                            SessionLoopError::HookFatal(source)
                        }
                        LoopError::ObservationClosed(_) => SessionLoopError::EventChannelClosed,
                        LoopError::Permission { source, .. } => {
                            SessionLoopError::Permission(source)
                        }
                        LoopError::InvalidConfig { detail } => {
                            SessionLoopError::InvalidConfig(Box::new(LoopError::InvalidConfig {
                                detail,
                            }))
                        }
                        other => SessionLoopError::AgentLoop(Box::new(other)),
                    };
                    fatal_err = merge_error(fatal_err, mapped);
                } else {
                    tracing::warn!(session_id = %self.session_id, error = %err, "agent loop error");
                }
            }
            RunOutcome::ManualCompactionHookFatal(err) => {
                hook_fatal = true;
                self.config.close_token.cancel();
                fatal_err = merge_error(fatal_err, SessionLoopError::HookFatal(err));
            }
            RunOutcome::ManualCompaction(Ok(o)) => {
                tracing::debug!(session_id = %self.session_id, kind = ?o.kind, before = o.before_tokens, after = o.after_tokens, "manual compaction ok")
            }
            RunOutcome::ManualCompaction(Err(err)) => {
                tracing::warn!(session_id = %self.session_id, error = %err, "manual compaction err")
            }
            RunOutcome::ManualCompactionSkipped => {
                tracing::debug!(session_id = %self.session_id, "manual compaction skipped")
            }
            RunOutcome::ManualCompactionHookAborted(reason) => {
                tracing::info!(session_id = %self.session_id, %reason, "manual compaction aborted")
            }
        }
        let hook_failures = if had_persist_err || hook_fatal {
            let _ = data.hooks.take_failures();
            Vec::new()
        } else {
            data.hooks.take_failures()
        };

        if let Some(id) = self.pending_preempt
            && data.pending_queue.consumed.contains(&id)
        {
            self.pending_preempt = None;
        }
        if !usage_overflow && let Err(err) = self.usage.merge(&usage_delta) {
            self.config.close_token.cancel();
            fatal_err = merge_error(fatal_err, SessionLoopError::UsageOverflow(err));
        }

        let _ = sync_meta_from_idle(&mut data, &self.usage);
        if matches!(
            fatal_err,
            Some(SessionLoopError::Storage(_) | SessionLoopError::UsageOverflow(_))
        ) {
            self.disk_dirty = true;
        } else if let Err(err) = save_session_atomic(&data.paths, &data.meta, &data.context).await {
            self.disk_dirty = true;
            self.config.close_token.cancel();
            fatal_err = merge_error(fatal_err, SessionLoopError::Storage(err));
        } else {
            self.disk_dirty = false;
        }

        self.occupancy = Some(Occupancy::Idle(data));
        if let Some(mut obs_rx) = obs_rx {
            while let Some(event) = obs_rx.recv().await {
                if let Err(err) = self.publish_event(event).await {
                    self.config.close_token.cancel();
                    fatal_err = merge_error(fatal_err, err);
                }
            }
        }
        for rec in hook_failures {
            if let Some(hp) = rec.point.to_event_hook_point()
                && let Err(err) = self
                    .publish_event(Event::HookFailed {
                        turn: rec.turn,
                        hook_name: rec.hook_name,
                        hook_point: hp,
                        failure: rec.kind,
                        message: rec.message,
                    })
                    .await
            {
                self.config.close_token.cancel();
                fatal_err = merge_error(fatal_err, err);
            }
        }
        match fatal_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub(super) async fn finish(
        &mut self,
        exit_reason: &SessionExitReason,
        skip_persist: bool,
    ) -> Result<(), SessionLoopError> {
        let mut finish_err = None;
        for (_, handle) in self.in_flight_forks.drain(..) {
            if let Err(err) = handle.await {
                tracing::warn!(%err, "in-flight fork task failed during session shutdown");
            }
        }
        match exit_reason {
            SessionExitReason::Evicted(reason) => {
                if self.disk_dirty
                    && !skip_persist
                    && let Some(Occupancy::Idle(d)) = &mut self.occupancy
                {
                    let _ = sync_meta_from_idle(d, &self.usage);
                    if let Err(err) = save_session_atomic(&d.paths, &d.meta, &d.context).await {
                        finish_err = merge_error(finish_err, SessionLoopError::Storage(err));
                    } else {
                        self.disk_dirty = false;
                    }
                }
                if let Err(err) = self
                    .publish_event(Event::SessionEvicted {
                        session_id: self.session_id,
                        reason: *reason,
                    })
                    .await
                {
                    finish_err = merge_error(finish_err, err);
                }
                if let Some(reply) = self.evict_reply.take() {
                    reply_dropped(reply.send(Ok(())), "evict");
                }
            }
            SessionExitReason::Closed { reason, message } => {
                let sid = self.session_id;
                let hook_res = match &mut self.occupancy {
                    Some(Occupancy::Idle(d)) => Some(
                        d.hooks
                            .on_session_end(SessionEndContext {
                                session_id: sid,
                                reason: *reason,
                                message: message.as_deref(),
                                services: &d.services,
                            })
                            .await,
                    ),
                    _ => None,
                };
                if let Some(res) = hook_res
                    && let Err(err) = self.settle_hook(HookPoint::SessionEnd, res, |_| true).await
                {
                    finish_err = merge_error(finish_err, err);
                }
                if self.disk_dirty
                    && !skip_persist
                    && let Some(Occupancy::Idle(d)) = &mut self.occupancy
                {
                    let _ = sync_meta_from_idle(d, &self.usage);
                    if let Err(err) = save_session_atomic(&d.paths, &d.meta, &d.context).await {
                        finish_err = merge_error(finish_err, SessionLoopError::Storage(err));
                    } else {
                        self.disk_dirty = false;
                    }
                }
                if let Err(err) = self
                    .publish_event(Event::SessionClosed {
                        session_id: sid,
                        reason: *reason,
                        message: message.clone(),
                    })
                    .await
                {
                    finish_err = merge_error(finish_err, err);
                }
                if let Some(reply) = self.close_reply.take() {
                    reply_dropped(reply.send(()), "close");
                }
            }
        }
        if let Some(reply) = self.evict_reply.take() {
            reply_dropped(reply.send(Err(SessionLoopError::OccupancyLost)), "evict");
        }
        if let Some(reply) = self.close_reply.take() {
            reply_dropped(reply.send(()), "close");
        }
        match finish_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn reply_closed_cmd(command: SessionCommand) {
    match command {
        SessionCommand::Fork { reply, .. } => {
            reply_dropped(reply.send(Err(SessionControlError::Closed)), "fork")
        }
        SessionCommand::Interrupt { reply, .. }
        | SessionCommand::Preempt { reply, .. }
        | SessionCommand::UpdateInference { reply, .. }
        | SessionCommand::SwitchModel { reply, .. }
        | SessionCommand::SwapToolRegistry { reply, .. }
        | SessionCommand::ForceCompact { reply, .. }
        | SessionCommand::UpdateLoopConfig { reply, .. }
        | SessionCommand::SetPermissionMode { reply, .. }
        | SessionCommand::SwitchMode { reply, .. }
        | SessionCommand::ResolveDeferred { reply, .. } => {
            reply_dropped(reply.send(Err(SessionControlError::Closed)), "cmd")
        }
    }
}
