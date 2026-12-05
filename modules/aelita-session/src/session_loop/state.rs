//! `SessionLoopState`：单点定序扇出、空闲仲裁顺序契约与唯一归还路径 `restore_idle`。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{PromptPendingQueue, drain_and_reduce};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopControlCommand, LoopEnd, LoopError,
};
use aelita_compaction::CompactionStrategy;
use aelita_events::{ConfigChange, ConfigScope, Event, HookPoint, ObservationReceiver};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigSource, HookErrorSeverity,
    SessionEndContext, ToolsUpdateAction, ToolsUpdateContext,
};
use aelita_permission::{PermissionMode, PolicyLock, ToolPermissionError};
use aelita_tools::{ToolRegistry, ToolRuntime};
use aelita_types::id::{HookName, ModeName, PromptId, SessionId, ToolName};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot;

use super::diff::{diff_active_model, diff_inference_patch, diff_loop_config};
use super::run::{spawn_agent_loop_run, spawn_manual_compaction_run};
use super::types::{
    DeferredControl, DeferredSetting, ObservationRecord, Occupancy, RunCompletion, RunOutcome,
    SessionExitReason, SessionLoopConfig, SessionLoopError, SessionPermission, SessionRunData,
};
use super::usage::UsageTracker;

pub(super) fn reply_dropped<T>(sent: Result<(), T>, what: &str) {
    if sent.is_err() {
        tracing::debug!("{what} reply receiver dropped");
    }
}

fn has_claimable_prompt(queue: &PromptPendingQueue) -> bool {
    queue.pending.iter().any(|entry| !entry.held)
}

/// 控制循环内部独占状态（仅在 `run_session_loop` 单任务内串行可变访问）。
pub struct SessionLoopState<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub(super) session_id: SessionId,
    pub(super) hook_name: HookName,
    pub(super) policy_lock: PolicyLock,
    pub(super) occupancy: Option<Occupancy<R, C, H, P>>,
    pub(super) deferred: DeferredSetting,
    pub(super) seq: u64,
    pub(super) usage: UsageTracker,
    pub(super) pending_preempt: Option<PromptId>,
    pub(super) owner_closed: bool,
    pub(super) commands_closed: bool,
    pub(super) mail_closed: bool,
    pub(super) evict_reply: Option<oneshot::Sender<Result<(), SessionLoopError>>>,
    pub(super) close_reply: Option<oneshot::Sender<()>>,
    pub(super) config: SessionLoopConfig,
}

impl<R, C, H, P> SessionLoopState<R, C, H, P>
where
    R: ToolRuntime + 'static,
    for<'e> R::Executor<'e>: Unpin,
    C: CompactionStrategy + 'static,
    H: AgentLoopHook + 'static,
    P: SessionPermission,
{
    pub(super) fn try_new(
        config: SessionLoopConfig,
        data: Box<SessionRunData<R, C, H, P>>,
    ) -> Result<Self, SessionLoopError> {
        if data.session_id != config.session_id {
            return Err(SessionLoopError::InvalidConfig(Box::new(
                LoopError::InvalidConfig {
                    detail: format!(
                        "session_id mismatch: config={} data={}",
                        config.session_id, data.session_id
                    ),
                },
            )));
        }
        data.loop_config
            .validate()
            .map_err(|err| SessionLoopError::InvalidConfig(Box::new(err)))?;
        let raw_hook_name = data.hooks.name();
        let hook_name = HookName::try_new(Arc::<str>::from(raw_hook_name)).map_err(|err| {
            SessionLoopError::InvalidConfig(Box::new(LoopError::InvalidConfig {
                detail: format!("invalid hook name `{raw_hook_name}`: {err}"),
            }))
        })?;

        let session_id = config.session_id;
        let policy_lock = data.permission.policy_lock();
        let seq = config.initial_seq;
        let usage = UsageTracker::from_initial(config.initial_usage);
        Ok(Self {
            session_id,
            hook_name,
            policy_lock,
            occupancy: Some(Occupancy::Idle(data)),
            deferred: DeferredSetting::default(),
            seq,
            usage,
            pending_preempt: None,
            owner_closed: false,
            commands_closed: false,
            mail_closed: false,
            evict_reply: None,
            close_reply: None,
            config,
        })
    }

    pub(super) fn has_active_run(&self) -> bool {
        matches!(self.occupancy, Some(Occupancy::Busy(_)))
    }

    pub(super) fn all_inputs_closed(&self) -> bool {
        self.owner_closed && self.commands_closed && self.mail_closed
    }

    /// 仅在确认要开工或终态回收时拿走 `Idle`；`Busy` 原样放回避免卸掉活跃 `JoinHandle`。
    pub(super) fn take_idle(&mut self) -> Option<Box<SessionRunData<R, C, H, P>>> {
        match self.occupancy.take() {
            Some(Occupancy::Idle(data)) => Some(data),
            other => {
                self.occupancy = other;
                None
            }
        }
    }

    /// 单点定序扇出：核销 `preempt` → 分配单调 `seq` → 扇出 `persist_tx` 与 `broadcast`。
    pub(super) async fn publish_event(&mut self, event: Event) -> Result<(), SessionLoopError> {
        if let Event::PromptAdded { prompt_id, .. } = &event
            && self.pending_preempt == Some(*prompt_id)
        {
            self.pending_preempt = None;
        }

        let next_seq = self
            .seq
            .checked_add(1)
            .ok_or(SessionLoopError::SeqOverflow)?;
        let persistable = event.is_persistable();
        let record = Arc::new(ObservationRecord {
            session_id: self.session_id,
            seq: next_seq,
            event,
        });

        if let Some(persist_tx) = &self.config.persist_tx {
            if persistable {
                persist_tx
                    .send(Arc::clone(&record))
                    .await
                    .map_err(|_closed| SessionLoopError::PersistenceClosed)?;
            } else if let Err(TrySendError::Closed(_)) = persist_tx.try_send(Arc::clone(&record)) {
                return Err(SessionLoopError::PersistenceClosed);
            }
        }

        self.seq = next_seq;
        if self.config.event_tx.send(record).is_err() {
            tracing::debug!(
                session_id = %self.session_id,
                seq = next_seq,
                "session observation broadcast has no subscribers"
            );
        }
        Ok(())
    }

    /// 空闲态配置变更 Hook 门禁（非致命错误记录 `HookFailed` 并放行，致命错误上抛）。
    async fn check_idle_config_change(
        &mut self,
        source: ConfigSource,
        changes: &[ConfigChange],
    ) -> Result<bool, SessionLoopError> {
        let res = {
            let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            data.hooks
                .on_config_change(ConfigChangeContext {
                    session_id: self.session_id,
                    scope: ConfigScope::Runtime,
                    source,
                    changes,
                    services: &data.services,
                })
                .await
        };
        match res {
            Ok(outcome) => Ok(matches!(outcome.action, ConfigChangeAction::Allow)),
            Err(err) => {
                if err.severity() == HookErrorSeverity::Fatal {
                    return Err(SessionLoopError::HookFatal(err));
                }
                self.publish_event(Event::HookFailed {
                    turn: None,
                    hook_name: self.hook_name.clone(),
                    hook_point: HookPoint::ConfigChange,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                })
                .await?;
                Ok(true)
            }
        }
    }

    /// 空闲态工具表替换 Hook 门禁。
    async fn check_idle_tools_update(
        &mut self,
        revision: u64,
        activated: &[ToolName],
        deactivated: &[ToolName],
    ) -> Result<bool, SessionLoopError> {
        let res = {
            let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            data.hooks
                .on_tools_update(ToolsUpdateContext {
                    session_id: self.session_id,
                    turn: None,
                    revision,
                    activated,
                    deactivated,
                    services: &data.services,
                })
                .await
        };
        match res {
            Ok(outcome) => Ok(matches!(outcome.action, ToolsUpdateAction::Allow)),
            Err(err) => {
                if err.severity() == HookErrorSeverity::Fatal {
                    return Err(SessionLoopError::HookFatal(err));
                }
                self.publish_event(Event::HookFailed {
                    turn: None,
                    hook_name: self.hook_name.clone(),
                    hook_point: HookPoint::ToolsUpdate,
                    failure: err.failure_kind(),
                    message: Arc::from(err.to_string()),
                })
                .await?;
                Ok(true)
            }
        }
    }

    pub(super) async fn apply_idle_inference(
        &mut self,
        source: ConfigSource,
        patch: Box<InferencePatch>,
    ) -> Result<bool, SessionLoopError> {
        let changes = {
            let Some(Occupancy::Idle(data)) = &self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            diff_inference_patch(&data.active_model, &patch)
        };
        if changes.is_empty() {
            return Ok(false);
        }
        if !self.check_idle_config_change(source, &changes).await? {
            return Ok(false);
        }
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
        patch.apply_to(&mut data.active_model);
        self.publish_event(Event::SessionConfigChanged {
            scope: ConfigScope::Runtime,
            changes,
        })
        .await?;
        Ok(true)
    }

    pub(super) async fn apply_idle_switch_model(
        &mut self,
        source: ConfigSource,
        next_model: Box<ActiveModelConfig>,
    ) -> Result<bool, SessionLoopError> {
        let changes = {
            let Some(Occupancy::Idle(data)) = &self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            diff_active_model(&data.active_model, &next_model)
        };
        if changes.is_empty() {
            return Ok(false);
        }
        if !self.check_idle_config_change(source, &changes).await? {
            return Ok(false);
        }
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
        let prev_window = u64::from(data.active_model.window_spec.context_window.into_inner());
        let next_window = u64::from(next_model.window_spec.context_window.into_inner());
        data.compaction_state
            .on_model_switched(prev_window, next_window);
        data.active_model = *next_model;
        self.publish_event(Event::SessionConfigChanged {
            scope: ConfigScope::Runtime,
            changes,
        })
        .await?;
        Ok(true)
    }

    pub(super) async fn apply_idle_swap_tools(
        &mut self,
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
    ) -> Result<bool, SessionLoopError> {
        if !self
            .check_idle_tools_update(next_registry.revision, &activated, &deactivated)
            .await?
        {
            return Ok(false);
        }
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
        data.tool_state.swap_registry(next_registry);
        self.publish_event(Event::DynamicToolsActivated {
            turn: None,
            activated,
            deactivated,
        })
        .await?;
        Ok(true)
    }

    pub(super) async fn apply_idle_loop_config(
        &mut self,
        source: ConfigSource,
        config: Box<AgentLoopConfig>,
    ) -> Result<bool, SessionLoopError> {
        let changes = {
            let Some(Occupancy::Idle(data)) = &self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            diff_loop_config(&data.loop_config, &config)
        };
        if changes.is_empty() {
            return Ok(false);
        }
        if !self.check_idle_config_change(source, &changes).await? {
            return Ok(false);
        }
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
        data.loop_config = *config;
        self.publish_event(Event::SessionConfigChanged {
            scope: ConfigScope::Runtime,
            changes,
        })
        .await?;
        Ok(true)
    }

    pub(super) fn apply_idle_permission_mode(
        &mut self,
        mode: PermissionMode,
    ) -> Result<Result<bool, ToolPermissionError>, SessionLoopError> {
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
        Ok(data.permission.set_permission_mode(mode))
    }

    pub(super) async fn apply_idle_switch_mode(
        &mut self,
        next_mode: ModeName,
        reason: Option<Arc<str>>,
    ) -> Result<bool, SessionLoopError> {
        let previous = {
            let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
                return Err(SessionLoopError::OccupancyLost);
            };
            if data.mode == next_mode {
                return Ok(false);
            }
            let prev = data.mode.clone();
            data.mode = next_mode.clone();
            prev
        };
        self.publish_event(Event::ModeChanged {
            previous_mode: Some(previous),
            current_mode: next_mode,
            reason,
        })
        .await?;
        Ok(true)
    }

    /// Idle 顺序契约第①步：未消费配置同步 → 延迟运行配置/权限模式 → 延迟 `SwitchMode`。
    pub(super) async fn apply_deferred(&mut self) -> Result<(), SessionLoopError> {
        if !matches!(self.occupancy, Some(Occupancy::Idle(_))) {
            return Ok(());
        }

        while let Some(cmd) = self.deferred.deferred_controls.pop_front() {
            match cmd {
                DeferredControl::UpdateInference { source, patch } => {
                    let _applied = self.apply_idle_inference(source, patch).await?;
                }
                DeferredControl::SwitchModel { source, next_model } => {
                    let _applied = self.apply_idle_switch_model(source, next_model).await?;
                }
                DeferredControl::SwapToolRegistry {
                    next_registry,
                    activated,
                    deactivated,
                } => {
                    let _applied = self
                        .apply_idle_swap_tools(next_registry, activated, deactivated)
                        .await?;
                }
            }
        }

        if let Some((source, config)) = self.deferred.loop_config.take() {
            let _applied = self.apply_idle_loop_config(source, config).await?;
        }
        if let Some(mode) = self.deferred.permission_mode.take() {
            let _changed = self.apply_idle_permission_mode(mode)??;
        }
        if let Some((mode, reason)) = self.deferred.switch_mode.take() {
            let _changed = self.apply_idle_switch_mode(mode, reason).await?;
        }
        Ok(())
    }

    /// Idle 顺序契约（对齐 `session_loop.md` 步骤 2）：
    /// ① 未消费配置同步与延迟切换
    /// ② 若存在 `compact_pending` → 启动 `ManualCompaction`（优先于排队输入）
    /// ③ 排空 `prompt_rx` 执行算法 S 归约（不领取）
    /// ④ 若 `deferred_call` 为 `None` 且存在可领取项 → 启动 `AgentLoop`
    pub(super) async fn apply_and_decide(&mut self) -> Result<(), SessionLoopError> {
        self.apply_deferred().await?;

        if let Some(custom_instructions) = self.deferred.compact_pending.take() {
            let Some(data) = self.take_idle() else {
                return Err(SessionLoopError::OccupancyLost);
            };
            self.start_manual_compaction(custom_instructions, data);
            return Ok(());
        }

        let should_start = match &mut self.occupancy {
            Some(Occupancy::Idle(data)) => {
                let _drops = drain_and_reduce(&mut data.prompt_rx, &mut data.pending_queue);
                if let Some(preempt_id) = self.pending_preempt
                    && data.pending_queue.consumed.contains(&preempt_id)
                {
                    self.pending_preempt = None;
                }
                data.deferred_call.is_none() && has_claimable_prompt(&data.pending_queue)
            }
            Some(Occupancy::Busy(_)) => false,
            None => return Err(SessionLoopError::OccupancyLost),
        };

        if should_start {
            let Some(data) = self.take_idle() else {
                return Err(SessionLoopError::OccupancyLost);
            };
            self.start_agent_loop(data);
        }
        Ok(())
    }

    #[allow(clippy::boxed_local)]
    pub(super) fn start_agent_loop(&mut self, data: Box<SessionRunData<R, C, H, P>>) {
        let active = spawn_agent_loop_run(data, self.pending_preempt, &self.config);
        self.occupancy = Some(Occupancy::Busy(active));
    }

    #[allow(clippy::boxed_local)]
    pub(super) fn start_manual_compaction(
        &mut self,
        custom_instructions: Option<Arc<str>>,
        data: Box<SessionRunData<R, C, H, P>>,
    ) {
        let active = spawn_manual_compaction_run(
            data,
            custom_instructions,
            self.hook_name.clone(),
            &self.config,
        );
        self.occupancy = Some(Occupancy::Busy(active));
    }

    /// 唯一归还路径（正常完成 / 主动取消 / 关闭收尾均走此处）：
    /// 同步未消费控制命令 → 更新 `deferred_call` → 写回 `Idle` → 受检合并用量 → 排空残余观测事件。
    pub(super) async fn restore_idle(
        &mut self,
        completion: Box<RunCompletion<R, C, H, P>>,
        mut obs_rx: ObservationReceiver,
    ) -> Result<(), SessionLoopError> {
        let RunCompletion {
            mut data,
            outcome,
            usage_delta,
            unconsumed_controls,
        } = *completion;

        // 归还的未消费控制命令转换为 `DeferredControl` 并排在更晚暂存命令之前，保持到达顺序。
        if !unconsumed_controls.is_empty() {
            let mut merged = VecDeque::new();
            for cmd in unconsumed_controls {
                match cmd {
                    LoopControlCommand::UpdateInference { source, patch, .. } => {
                        merged.push_back(DeferredControl::UpdateInference { source, patch });
                    }
                    LoopControlCommand::SwitchModel {
                        source, next_model, ..
                    } => {
                        merged.push_back(DeferredControl::SwitchModel { source, next_model });
                    }
                    LoopControlCommand::SwapToolRegistry {
                        next_registry,
                        activated,
                        deactivated,
                    } => {
                        merged.push_back(DeferredControl::SwapToolRegistry {
                            next_registry,
                            activated,
                            deactivated,
                        });
                    }
                    LoopControlCommand::ForceCompact {
                        custom_instructions,
                    } => {
                        self.deferred.compact_pending = Some(custom_instructions);
                    }
                    LoopControlCommand::Preempt { prompt_id } => {
                        self.pending_preempt = Some(prompt_id);
                    }
                    LoopControlCommand::Interrupt { .. } => {}
                }
            }
            merged.append(&mut self.deferred.deferred_controls);
            self.deferred.deferred_controls = merged;
        }

        let mut fatal_err: Option<SessionLoopError> = None;
        match outcome {
            RunOutcome::AgentLoop(Ok(LoopEnd::Deferred(suspension))) => {
                data.deferred_call = Some(*suspension);
            }
            RunOutcome::AgentLoop(Ok(_)) => {
                data.deferred_call = None;
            }
            RunOutcome::AgentLoop(Err(err)) => {
                data.deferred_call = None;
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "agent loop run ended with error"
                );
            }
            RunOutcome::ManualCompactionHookFatal(err) => {
                fatal_err = Some(SessionLoopError::HookFatal(err));
            }
            RunOutcome::ManualCompaction(_)
            | RunOutcome::ManualCompactionSkipped
            | RunOutcome::ManualCompactionHookAborted(_) => {}
        }

        if let Some(preempt_id) = self.pending_preempt
            && data.pending_queue.consumed.contains(&preempt_id)
        {
            self.pending_preempt = None;
        }

        // 先写回 `Idle` 再排空事件，确保即使持久化通道报错也不丢失 `SessionRunData` 所有权。
        self.occupancy = Some(Occupancy::Idle(data));

        if let Err(err) = self.usage.merge(&usage_delta) {
            self.config.close_token.cancel();
            fatal_err = Some(match fatal_err {
                Some(source) => SessionLoopError::Cleanup {
                    source: Box::new(source),
                    cleanup: Box::new(SessionLoopError::UsageOverflow(err)),
                },
                None => SessionLoopError::UsageOverflow(err),
            });
        }

        while let Some(event) = obs_rx.recv().await {
            if let Err(err) = self.publish_event(event).await {
                self.config.close_token.cancel();
                fatal_err = match fatal_err {
                    None => Some(err),
                    Some(SessionLoopError::PersistenceClosed)
                        if matches!(err, SessionLoopError::PersistenceClosed) =>
                    {
                        Some(SessionLoopError::PersistenceClosed)
                    }
                    Some(source) => Some(SessionLoopError::Cleanup {
                        source: Box::new(source),
                        cleanup: Box::new(err),
                    }),
                };
            }
        }

        match fatal_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 统一退出收尾：按 `Evicted` / `Closed` 触发收尾钩子、发布终态事件并回执所有者。
    pub(super) async fn finish(
        &mut self,
        exit_reason: &SessionExitReason,
    ) -> Result<(), SessionLoopError> {
        let mut finish_err: Option<SessionLoopError> = None;

        match exit_reason {
            SessionExitReason::Evicted(reason) => {
                if let Err(err) = self
                    .publish_event(Event::SessionEvicted {
                        session_id: self.session_id,
                        reason: *reason,
                    })
                    .await
                {
                    finish_err = Some(err);
                }
                if let Some(reply) = self.evict_reply.take() {
                    let reply_val = match &finish_err {
                        Some(_) => Err(SessionLoopError::PersistenceClosed),
                        None => Ok(()),
                    };
                    reply_dropped(reply.send(reply_val), "evict");
                }
            }
            SessionExitReason::Closed { reason, message } => {
                let hook_res = match &mut self.occupancy {
                    Some(Occupancy::Idle(data)) => Some(
                        data.hooks
                            .on_session_end(SessionEndContext {
                                session_id: self.session_id,
                                reason: *reason,
                                message: message.as_deref(),
                                services: &data.services,
                            })
                            .await,
                    ),
                    _ => None,
                };
                if let Some(Err(err)) = hook_res {
                    if err.severity() == HookErrorSeverity::Fatal {
                        finish_err = Some(SessionLoopError::HookFatal(err));
                    } else if let Err(pub_err) = self
                        .publish_event(Event::HookFailed {
                            turn: None,
                            hook_name: self.hook_name.clone(),
                            hook_point: HookPoint::SessionEnd,
                            failure: err.failure_kind(),
                            message: Arc::from(err.to_string()),
                        })
                        .await
                    {
                        finish_err = Some(pub_err);
                    }
                }

                if let Err(err) = self
                    .publish_event(Event::SessionClosed {
                        session_id: self.session_id,
                        reason: *reason,
                        message: message.clone(),
                    })
                    .await
                {
                    finish_err = Some(match finish_err {
                        Some(source) => SessionLoopError::Cleanup {
                            source: Box::new(source),
                            cleanup: Box::new(err),
                        },
                        None => err,
                    });
                }

                if let Some(reply) = self.close_reply.take() {
                    reply_dropped(reply.send(()), "close");
                }
            }
        }

        // 若因异常退出而尚未回复挂起的另一方回执，显式结束等待（不静默挂死）。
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
