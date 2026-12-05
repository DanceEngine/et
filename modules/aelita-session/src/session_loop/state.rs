//! `LoopDriver`：单点事件投递、空闲仲裁顺序契约、控制面 Fork 与唯一归还路径 `restore_idle`。

use std::collections::VecDeque;
use std::sync::Arc;

use aelita_agent_loop::prompt_queue::{PromptPendingQueue, drain_and_reduce};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopControlCommand, LoopEnd, LoopError,
};
use aelita_events::{ConfigChange, ConfigScope, Event, HookPoint, ObservationReceiver};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigSource, HookErrorSeverity,
    SessionEndContext, ToolsUpdateAction, ToolsUpdateContext,
};
use aelita_permission::{PermissionMode, PolicyLock, ToolPermissionError};
use aelita_tools::{ToolRegistry, ToolSessionState};
use aelita_types::context::{ConversationItem, ToolResultItem};
use aelita_types::id::{HookName, ModeName, PromptId, SessionId, ToolName};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::oneshot;

use crate::control::SessionControlError;
use crate::data::{DeferredRecord, ForkRequest, build_forked_data, build_forked_data_owned};
use crate::paths::SessionPaths;
use crate::storage::{ensure_session_not_exists, load_session, save_session_atomic};

use super::diff::{diff_active_model, diff_inference_patch, diff_loop_config};
use super::run::{now_timestamp, spawn_agent_loop_run, spawn_manual_compaction_run};
use super::types::{
    DeferredControl, DeferredSetting, Occupancy, PersistedSnapshot, RunCompletion, RunOutcome,
    SessionEvent, SessionExitReason, SessionLoopConfig, SessionLoopError, SessionRunData,
};
use super::usage::{UsageOverflowError, UsageTracker};

pub(super) fn reply_dropped<T>(sent: Result<(), T>, what: &str) {
    if sent.is_err() {
        tracing::debug!("{what} reply receiver dropped");
    }
}

fn has_claimable_prompt(queue: &PromptPendingQueue) -> bool {
    queue.pending.iter().any(|entry| !entry.held)
}

fn collect_discovered_tools(tool_state: &ToolSessionState) -> Vec<ToolName> {
    let mut discovered = Vec::with_capacity(tool_state.discovered_tools.len());
    for name in &tool_state.discovered_tools {
        match ToolName::try_new(Arc::clone(name)) {
            Ok(valid) => discovered.push(valid),
            Err(err) => {
                tracing::warn!(
                    tool_name = %name,
                    error = %err,
                    "skipping invalid discovered tool name when syncing session meta"
                );
            }
        }
    }
    discovered
}

/// 同步内存态持久化事实到 `data.meta`；返回 `discovered_tools` 是否发生变动（无变动零堆分配）。
fn sync_meta_from_idle(data: &mut SessionRunData, usage: &UsageTracker) -> bool {
    data.meta.usage = usage.total;
    data.meta.next_turn = data.loop_state.next_turn;
    let discovered_same = data.meta.discovered_tools.len() == data.tool_state.discovered_tools.len()
        && data
            .meta
            .discovered_tools
            .iter()
            .all(|name| data.tool_state.discovered_tools.contains(name.as_ref()));
    if discovered_same {
        false
    } else {
        data.meta.discovered_tools = collect_discovered_tools(&data.tool_state);
        true
    }
}

/// 控制循环内部独占驱动器（私有类型，仅在 `run_session_loop` 单任务内串行可变访问）。
pub(super) struct LoopDriver {
    pub(super) session_id: SessionId,
    pub(super) paths: Arc<SessionPaths>,
    pub(super) hook_name: HookName,
    pub(super) policy_lock: PolicyLock,
    pub(super) occupancy: Option<Occupancy>,
    pub(super) deferred: DeferredSetting,
    pub(super) usage: UsageTracker,
    pub(super) pending_preempt: Option<PromptId>,
    pub(super) disk_dirty: bool,
    pub(super) deferred_resumed: bool,
    pub(super) owner_closed: bool,
    pub(super) commands_closed: bool,
    pub(super) mail_closed: bool,
    pub(super) evict_reply: Option<oneshot::Sender<Result<(), SessionLoopError>>>,
    pub(super) close_reply: Option<oneshot::Sender<()>>,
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

        let session_id = config.session_id;
        let paths = Arc::clone(&data.paths);
        let hook_name = config.hook_name.clone();
        let policy_lock = data.permission.config.policy_lock;
        let usage = UsageTracker::from_initial(data.meta.usage);
        Ok(Self {
            session_id,
            paths,
            hook_name,
            policy_lock,
            occupancy: Some(Occupancy::Idle(data)),
            deferred: DeferredSetting::default(),
            usage,
            pending_preempt: None,
            disk_dirty: false,
            deferred_resumed: false,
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
    pub(super) fn take_idle(&mut self) -> Option<Box<SessionRunData>> {
        match self.occupancy.take() {
            Some(Occupancy::Idle(data)) => Some(data),
            other => {
                self.occupancy = other;
                None
            }
        }
    }

    /// 发射单条事件至外部注入通道：核销 `preempt` → 权威背压 Fail-Closed / 瞬态 `try_send`。
    pub(super) async fn publish_event(&mut self, event: Event) -> Result<(), SessionLoopError> {
        if let Event::PromptAdded { prompt_id, .. } = &event
            && self.pending_preempt == Some(*prompt_id)
        {
            self.pending_preempt = None;
        }

        let Some(event_tx) = &self.config.event_tx else {
            return Ok(());
        };
        let persistable = event.is_persistable();
        let record = SessionEvent {
            session_id: self.session_id,
            event,
        };

        if persistable {
            event_tx
                .send(record)
                .await
                .map_err(|_closed| SessionLoopError::EventChannelClosed)?;
        } else {
            match event_tx.try_send(record) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    tracing::debug!(
                        session_id = %self.session_id,
                        "transient session event dropped (external event channel full)"
                    );
                }
                Err(TrySendError::Closed(_)) => {
                    return Err(SessionLoopError::EventChannelClosed);
                }
            }
        }
        Ok(())
    }

    /// 控制面 `Fork` 命令：Idle 基于内存最新态、Busy 基于本会话最新已落盘 Turn 级双文件。
    pub(super) async fn handle_fork(
        &mut self,
        request: ForkRequest,
    ) -> Result<SessionPaths, SessionControlError> {
        if request.target_paths.dir == self.paths.dir
            || request.target_paths.meta == self.paths.meta
            || request.target_paths.context == self.paths.context
        {
            return Err(SessionControlError::ForkSamePaths);
        }

        ensure_session_not_exists(&request.target_paths).await?;

        let now = now_timestamp();
        let target_paths = request.target_paths.clone();
        let (forked_meta, forked_context) = match &mut self.occupancy {
            Some(Occupancy::Idle(data)) => {
                let _changed = sync_meta_from_idle(data, &self.usage);
                build_forked_data(&data.meta, &data.context, &request, now)
                    .map_err(|err| SessionControlError::Fork(Box::new(err)))?
            }
            Some(Occupancy::Busy(_)) => {
                let (disk_meta, disk_context) = load_session(&self.paths).await?;
                build_forked_data_owned(disk_meta, disk_context, request, now)
                    .map_err(|err| SessionControlError::Fork(Box::new(err)))?
            }
            None => return Err(SessionControlError::Closed),
        };

        save_session_atomic(&target_paths, &forked_meta, &forked_context).await?;
        Ok(target_paths)
    }

    /// 将 `HookChain` 内部记录的可恢复失败转发为统一 `Event::HookFailed`。
    async fn publish_hook_chain_failures(&mut self) -> Result<(), SessionLoopError> {
        let failures = match &mut self.occupancy {
            Some(Occupancy::Idle(data)) => data.hooks.take_failures(),
            _ => Vec::new(),
        };
        for rec in failures {
            if let Some(hook_point) = rec.point.to_event_hook_point() {
                self.publish_event(Event::HookFailed {
                    turn: rec.turn,
                    hook_name: rec.hook_name,
                    hook_point,
                    failure: rec.kind,
                    message: rec.message,
                })
                .await?;
            }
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
            Ok(outcome) => {
                self.publish_hook_chain_failures().await?;
                Ok(matches!(outcome.action, ConfigChangeAction::Allow))
            }
            Err(err) => {
                if err.severity() == HookErrorSeverity::Fatal {
                    return Err(SessionLoopError::HookFatal(err));
                }
                if let Some(Occupancy::Idle(data)) = &mut self.occupancy {
                    let _ = data.hooks.take_failures();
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
            Ok(outcome) => {
                self.publish_hook_chain_failures().await?;
                Ok(matches!(outcome.action, ToolsUpdateAction::Allow))
            }
            Err(err) => {
                if err.severity() == HookErrorSeverity::Fatal {
                    return Err(SessionLoopError::HookFatal(err));
                }
                if let Some(Occupancy::Idle(data)) = &mut self.occupancy {
                    let _ = data.hooks.take_failures();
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
            diff_inference_patch(&data.config.active_model, &patch)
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
        patch.apply_to(&mut data.config.active_model);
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
            diff_active_model(&data.config.active_model, &next_model)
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
        let prev_window = u64::from(
            data.config
                .active_model
                .window_spec
                .context_window
                .into_inner(),
        );
        let next_window = u64::from(next_model.window_spec.context_window.into_inner());
        data.compaction_state
            .on_model_switched(prev_window, next_window);
        data.config.active_model = *next_model;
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
            diff_loop_config(&data.config.loop_config, &config)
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
        data.config.loop_config = *config;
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
        if data.permission.mode == mode {
            return Ok(Ok(false));
        }
        Ok(data.permission.set_mode(mode).map(|()| true))
    }

    /// 空闲态回填外部工具接管结果：原地替换占位 `ToolResultItem`、清除挂起单、原子落盘并标记续跑。
    pub(super) async fn apply_idle_resolve_deferred(
        &mut self,
        result: ToolResultItem,
    ) -> Result<Result<(), SessionControlError>, SessionLoopError> {
        let Some(Occupancy::Idle(data)) = &mut self.occupancy else {
            return Err(SessionLoopError::OccupancyLost);
        };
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
        let Some(slot) =
            data.context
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
        let _changed = sync_meta_from_idle(data, &self.usage);

        if let Err(storage_err) =
            save_session_atomic(&data.paths, &data.meta, &data.context).await
        {
            self.disk_dirty = true;
            self.config.close_token.cancel();
            return Err(SessionLoopError::Storage(storage_err));
        }

        self.disk_dirty = false;
        self.deferred_resumed = true;
        Ok(Ok(()))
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
            if data.config.mode == next_mode {
                return Ok(false);
            }
            let prev = data.config.mode.clone();
            data.config.mode = next_mode.clone();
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

    /// Idle 顺序契约：
    /// ① 未消费配置同步与延迟切换
    /// ② 若存在 `compact_pending` → 启动 `ManualCompaction`（优先于排队输入）
    /// ③ 排空 `prompt_rx` 执行算法 S 归约（不领取）
    /// ④ 若 `deferred_call` 为 `None` 且存在可领取项 → 启动 `AgentLoop`
    pub(super) async fn apply_and_decide(&mut self) -> Result<(), SessionLoopError> {
        self.apply_deferred().await?;

        if let Some(custom_instructions) = self.deferred.compact_pending.take() {
            let Some(mut data) = self.take_idle() else {
                return Err(SessionLoopError::OccupancyLost);
            };
            let _changed = sync_meta_from_idle(&mut data, &self.usage);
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
                data.meta.deferred_call.is_none()
                    && (self.deferred_resumed || has_claimable_prompt(&data.pending_queue))
            }
            Some(Occupancy::Busy(_)) => false,
            None => return Err(SessionLoopError::OccupancyLost),
        };

        if should_start {
            self.deferred_resumed = false;
            let Some(mut data) = self.take_idle() else {
                return Err(SessionLoopError::OccupancyLost);
            };
            let _changed = sync_meta_from_idle(&mut data, &self.usage);
            self.start_agent_loop(data);
        }
        Ok(())
    }

    #[allow(clippy::boxed_local)]
    pub(super) fn start_agent_loop(&mut self, data: Box<SessionRunData>) {
        let active = spawn_agent_loop_run(data, self.pending_preempt, &self.config);
        self.occupancy = Some(Occupancy::Busy(active));
    }

    #[allow(clippy::boxed_local)]
    pub(super) fn start_manual_compaction(
        &mut self,
        custom_instructions: Option<Arc<str>>,
        data: Box<SessionRunData>,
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
    /// 同步未消费控制命令 → 检出 Turn 级存储/溢出错误 → 更新 `deferred_call` 与用量 →
    /// 原子同步 `context.json` + `meta.json` → 写回 `Idle` → 排空残余观测事件。
    pub(super) async fn restore_idle(
        &mut self,
        completion: Box<RunCompletion>,
        mut obs_rx: ObservationReceiver,
    ) -> Result<(), SessionLoopError> {
        let RunCompletion {
            mut data,
            outcome,
            usage_delta,
            unconsumed_controls,
            persist_error,
            usage_overflow,
            last_persisted,
        } = *completion;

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
        if let Some(storage_err) = persist_error {
            self.config.close_token.cancel();
            fatal_err = Some(SessionLoopError::Storage(storage_err));
        } else if usage_overflow {
            self.config.close_token.cancel();
            fatal_err = Some(SessionLoopError::UsageOverflow(UsageOverflowError));
        }

        let had_deferred_before = data.meta.deferred_call.is_some();
        let clean_turn_converged = matches!(
            &outcome,
            RunOutcome::AgentLoop(Ok(
                LoopEnd::Natural
                    | LoopEnd::MaxTurnsReached
                    | LoopEnd::ToolStopped
                    | LoopEnd::ModelStopped { .. }
            ))
        );

        match outcome {
            RunOutcome::AgentLoop(Ok(LoopEnd::Deferred(suspension))) => {
                data.meta.deferred_call = Some(DeferredRecord::from(*suspension));
            }
            RunOutcome::AgentLoop(Ok(_)) => {
                data.meta.deferred_call = None;
            }
            RunOutcome::AgentLoop(Err(err)) => {
                data.meta.deferred_call = None;
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "agent loop run ended with error"
                );
            }
            RunOutcome::ManualCompactionHookFatal(err) => {
                fatal_err = merge_error(fatal_err, SessionLoopError::HookFatal(err));
            }
            RunOutcome::ManualCompaction(Ok(outcome)) => {
                tracing::debug!(
                    session_id = %self.session_id,
                    kind = ?outcome.kind,
                    before_tokens = outcome.before_tokens,
                    after_tokens = outcome.after_tokens,
                    "manual compaction completed"
                );
            }
            RunOutcome::ManualCompaction(Err(err)) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    error = %err,
                    "manual compaction ended with error"
                );
            }
            RunOutcome::ManualCompactionSkipped => {
                tracing::debug!(session_id = %self.session_id, "manual compaction skipped by hook");
            }
            RunOutcome::ManualCompactionHookAborted(reason) => {
                tracing::info!(
                    session_id = %self.session_id,
                    reason = %reason,
                    "manual compaction aborted by hook"
                );
            }
        }

        if let Some(preempt_id) = self.pending_preempt
            && data.pending_queue.consumed.contains(&preempt_id)
        {
            self.pending_preempt = None;
        }

        if !usage_overflow
            && let Err(err) = self.usage.merge(&usage_delta)
        {
            self.config.close_token.cancel();
            fatal_err = merge_error(fatal_err, SessionLoopError::UsageOverflow(err));
        }

        let deferred_changed = had_deferred_before != data.meta.deferred_call.is_some();
        let discovered_changed = sync_meta_from_idle(&mut data, &self.usage);

        let already_persisted = clean_turn_converged
            && !deferred_changed
            && !discovered_changed
            && last_persisted
                == Some(PersistedSnapshot {
                    usage: data.meta.usage,
                    next_turn: data.meta.next_turn,
                    context_len: data.context.len(),
                });

        // 仅当存在尚未同步到磁盘的变更时原子写双文件，消除 Turn 末与归还期的双重全量写盘。
        if matches!(
            fatal_err,
            Some(SessionLoopError::Storage(_) | SessionLoopError::UsageOverflow(_))
        ) {
            self.disk_dirty = true;
        } else if already_persisted {
            self.disk_dirty = false;
        } else if let Err(storage_err) =
            save_session_atomic(&data.paths, &data.meta, &data.context).await
        {
            self.disk_dirty = true;
            self.config.close_token.cancel();
            fatal_err = merge_error(fatal_err, SessionLoopError::Storage(storage_err));
        } else {
            self.disk_dirty = false;
        }

        // 先写回 `Idle` 再排空事件，确保即使外部事件通道关闭也不丢失 `SessionRunData` 所有权。
        self.occupancy = Some(Occupancy::Idle(data));

        while let Some(event) = obs_rx.recv().await {
            if let Err(err) = self.publish_event(event).await {
                self.config.close_token.cancel();
                fatal_err = merge_error(fatal_err, err);
            }
        }

        match fatal_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// 统一退出收尾：按 `Evicted` / `Closed` 触发收尾钩子、同步最终落盘、发布终态事件并回执所有者。
    pub(super) async fn finish(
        &mut self,
        exit_reason: &SessionExitReason,
        prior_storage_failure: bool,
    ) -> Result<(), SessionLoopError> {
        let mut finish_err: Option<SessionLoopError> = None;

        match exit_reason {
            SessionExitReason::Evicted(reason) => {
                if !prior_storage_failure
                    && let Some(Occupancy::Idle(data)) = &mut self.occupancy
                {
                    sync_meta_from_idle(data, &self.usage);
                    if let Err(err) =
                        save_session_atomic(&data.paths, &data.meta, &data.context).await
                    {
                        finish_err = Some(SessionLoopError::Storage(err));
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
                // `Evict` 已放行（非 Busy），实际退出错误由 `control_task` 完整返回给 `SessionHandle::evict`。
                if let Some(reply) = self.evict_reply.take() {
                    reply_dropped(reply.send(Ok(())), "evict");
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
                match hook_res {
                    Some(Ok(_)) => {
                        if let Err(pub_err) = self.publish_hook_chain_failures().await {
                            finish_err = merge_error(finish_err, pub_err);
                        }
                    }
                    Some(Err(err)) => {
                        if let Some(Occupancy::Idle(data)) = &mut self.occupancy {
                            let _ = data.hooks.take_failures();
                        }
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
                            finish_err = merge_error(finish_err, pub_err);
                        }
                    }
                    None => {}
                }

                if self.disk_dirty
                    && !prior_storage_failure
                    && let Some(Occupancy::Idle(data)) = &mut self.occupancy
                {
                    let _changed = sync_meta_from_idle(data, &self.usage);
                    if let Err(err) =
                        save_session_atomic(&data.paths, &data.meta, &data.context).await
                    {
                        finish_err = merge_error(finish_err, SessionLoopError::Storage(err));
                    } else {
                        self.disk_dirty = false;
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

fn merge_error(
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
