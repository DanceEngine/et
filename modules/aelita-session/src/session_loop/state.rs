//! Actor 收件时不借用运行中的窗口。需要独占窗口的命令只在空闲边界应用。

use std::collections::VecDeque;
use std::future::pending;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{LoopState, QueueRecord, QueuedPrompt};
use aelita_compaction::CompactionState;
use aelita_events::{
    ChangeRejected, ChangeTarget, Event, LoopOutcome, ModeChanged, SessionEvictReason,
    SessionForkFailed,
};
use aelita_hooks::{ChangeDecision, ModeChangeParams};
use aelita_permission::PermissionMode;
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{PromptId, SessionId, Timestamp};
use aelita_types::prompt::PromptContent;
use tokio::sync::mpsc::{self, PermitIterator, Receiver, Sender, WeakSender, error::TrySendError};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::run::Completion;
use crate::history;
use crate::mail::reply;
use crate::session::publish;
use crate::storage::{self, WriteMode};
use crate::{
    AnswerBoundary, ConfigUpdate, ForkRange, ForkRequest, HistoryTail, MailAddr, MailError,
    MailReply, ModeAction, ModeChange, ModeInput, ModeRequest, ModeRewind, ModeStatus, ModeStop,
    Receipt, RewindPoint, RewindReceipt, RewindRequest, Session, SessionCommand, SessionConfig,
    SessionError, SessionMail, SessionMode, SessionRuntime, SessionStatus,
};

pub(super) enum Occupancy<'a> {
    Idle(&'a LoopState, &'a mut SessionMode),
    Busy(&'a CancellationToken, &'a ModeStatus),
}

pub(super) enum Action {
    Run,
    Fork,
    Stop(Option<SessionEvictReason>),
}

enum Setting {
    Mode(ModeChange, MailReply),
    Permission(PermissionMode, MailReply),
    Extension(ModeRequest, MailReply<ModeStatus>),
    Rewind(RewindRequest, MailReply<RewindReceipt>),
}

/// 设置或恢复只记启动意图。外部工作优先，确认空闲后再构造提示。
enum Candidate {
    Start,
    FollowUp(QueuedPrompt),
}

pub(super) struct Fork {
    pub request: ForkRequest,
    pub tx: MailReply<AbsolutePathBuf>,
}

impl Fork {
    /// 闲时直接借用父会话窗口，与忙时的磁盘任务共用范围校验。
    pub async fn copy(
        &self,
        context: &Context,
        answers: &[AnswerBoundary],
    ) -> Result<(), MailError> {
        let selection = history::select(context, answers, self.request.range)?;
        storage::save(&self.request.target, &selection, WriteMode::Create, None).await?;
        Ok(())
    }

    pub fn finish(self, result: Result<(), MailError>) -> Event {
        let child_id = self.request.child_id;
        match result {
            Ok(()) => {
                reply(self.tx, Ok(self.request.target));
                Event::SessionForked(child_id)
            }
            Err(error) => {
                let message = error.to_string();
                reply(self.tx, Err(error));
                Event::SessionForkFailed(SessionForkFailed { child_id, message })
            }
        }
    }
}

pub(crate) struct Inbox {
    input: Receiver<SessionMail>,
    control: Receiver<SessionCommand>,
    // 只在卸载判定期间升级，不能延长外部发件地址的生命周期。
    input_sender: WeakSender<SessionMail>,
    control_sender: WeakSender<SessionCommand>,
    pub(crate) stop: CancellationToken,
    pub(super) fork: Option<Fork>,
    pub(super) records: VecDeque<QueueRecord>,
    settings: VecDeque<Setting>,
    pub(super) updates: VecDeque<Box<ConfigUpdate>>,
    pub(super) compact: VecDeque<Option<String>>,
    pub(super) requested: bool,
    pub(super) tail: HistoryTail,
    pub(super) paused: Option<ModeStop>,
    candidate: Option<Candidate>,
    mode_prompt: Option<PromptId>,
}

impl Inbox {
    pub(crate) fn open(config: &SessionConfig, resumed: bool) -> (MailAddr, Self) {
        let (input, mail) = mpsc::channel(config.mail_capacity.into_inner());
        let (control, commands) = mpsc::channel(config.control_capacity.into_inner());
        let inbox = Self {
            input: mail,
            control: commands,
            input_sender: input.downgrade(),
            control_sender: control.downgrade(),
            stop: CancellationToken::new(),
            fork: None,
            records: VecDeque::new(),
            settings: VecDeque::new(),
            updates: VecDeque::new(),
            compact: VecDeque::new(),
            requested: false,
            tail: HistoryTail::fresh(),
            paused: (resumed && config.mode.extension.is_some()).then_some(ModeStop::Restored),
            candidate: None,
            mode_prompt: None,
        };
        (MailAddr { input, control }, inbox)
    }

    fn disconnected(&self) -> bool {
        self.input.is_closed()
            && self.input.is_empty()
            && self.control.is_closed()
            && self.control.is_empty()
    }

    pub(super) fn can_forward(&self) -> bool {
        self.settings.is_empty() && self.updates.is_empty()
    }

    /// 排队操作、在途输入和已挂起的提示都优先于模式续跑，也都需要保留当前实例。
    fn pending_input(&self, state: &LoopState) -> bool {
        !self.records.is_empty()
            || !self.input.is_empty()
            || state.prompts.pending().next().is_some()
    }

    fn pending(&self, state: &LoopState) -> bool {
        self.requested
            || !self.can_forward()
            || !self.compact.is_empty()
            || self.pending_input(state)
    }

    fn can_unload(&self, state: &LoopState, mode: &SessionMode) -> bool {
        !self.pending(state)
            && mode
                .extension
                .as_ref()
                .is_none_or(|extension| extension.can_unload())
    }

    /// 先占住两个邮箱的全部容量，再按当前策略关闭。持有预约期间不等待新的消息。
    fn try_evict(&mut self, policy: &watch::Receiver<Option<Duration>>) -> bool {
        let input = self.input_sender.upgrade();
        let control = self.control_sender.upgrade();
        let Ok(_mail) = reserve_all(input.as_ref()) else {
            return false;
        };
        let Ok(_commands) = reserve_all(control.as_ref()) else {
            return false;
        };
        // 最后一个地址已释放时无法升级弱引用，仍须核对尾信。
        if !self.input.is_empty() || !self.control.is_empty() {
            return false;
        }
        // 重新接入可能和到期同时发生。策略从复核至关停保持不变。
        let current = policy.borrow();
        if current.has_changed() {
            return false;
        }
        self.close();
        true
    }

    /// 先处理已到达的外部变更，再决定是否交付扩展建议。
    pub(super) async fn wait<C>(
        &mut self,
        session: &mut Session,
        config: &mut SessionConfig,
        runtime: &mut SessionRuntime<C>,
        idle_timeout: &mut watch::Receiver<Option<Duration>>,
    ) -> Result<Action, SessionError> {
        let stop = self.stop.clone();
        let mut deadline = None;
        loop {
            if self.fork.is_some() {
                return Ok(Action::Fork);
            }
            if stop.is_cancelled() {
                return Ok(Action::Stop(None));
            }
            let mut budget = self.control.len();
            loop {
                self.collect_controls(session, config, &mut budget);
                if self.settings.is_empty() || stop.is_cancelled() {
                    break;
                }
                self.apply_settings(session, config, runtime).await?;
                deadline = None;
            }
            if self.fork.is_some() || stop.is_cancelled() {
                continue;
            }
            for _ in self.records.len()..self.input.max_capacity() {
                let Ok(mail) = self.input.try_recv() else {
                    break;
                };
                self.accept(mail);
            }
            if self.requested {
                return Ok(Action::Run);
            }
            if self.disconnected() {
                break;
            }
            if self.candidate.is_some() && !self.control.is_empty() {
                continue;
            }
            if self.queue_candidate(&session.state, &config.mode, runtime.now) {
                return Ok(Action::Run);
            }
            // 已完成提交、分支和调度才会走到这里。只读查询不延长空闲时间。
            if deadline.is_none() {
                let timeout = *idle_timeout.borrow_and_update();
                deadline = timeout
                    .filter(|_| self.can_unload(&session.state, &config.mode))
                    .and_then(|delay| Instant::now().checked_add(delay));
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                () = runtime.events.closed() => return Err(SessionError::ObserverClosed),
                Ok(()) = idle_timeout.changed() => deadline = None,
                // 同时就绪时先处理邮件。只读查询沿用原截止时间，写操作在各自的提交边界重新计时。
                () = self.receive(session.id, config.permission_mode, Occupancy::Idle(&session.state, &mut config.mode)) => continue,
                () = async {
                    match deadline {
                        Some(at) => sleep_until(at).await,
                        None => pending().await,
                    }
                } => {
                    if self.can_unload(&session.state, &config.mode) && self.try_evict(idle_timeout) {
                        return Ok(Action::Stop(Some(SessionEvictReason::IdleTimeout)));
                    }
                    // 到期检查中途又有控制邮件入队时，先辨别是否为只读查询。
                    if self.control.is_empty() {
                        deadline = None;
                    }
                }
            }
        }
        Ok(Action::Stop(None))
    }

    /// 热配置在领取新输入时生效。续跑只让位于已有输入，不能等待该配置先应用。
    fn queue_candidate(
        &mut self,
        state: &LoopState,
        mode: &SessionMode,
        now: fn() -> Timestamp,
    ) -> bool {
        let Some(candidate) = self.candidate.take() else {
            return false;
        };
        if self.paused.is_some() || self.pending_input(state) {
            return false;
        }
        let prompt = match candidate {
            Candidate::FollowUp(prompt) => prompt,
            Candidate::Start => {
                let Some(prompt) = mode
                    .extension
                    .as_ref()
                    .and_then(|extension| extension.on_idle(now()))
                else {
                    return false;
                };
                prompt
            }
        };
        let duplicate = state.context.conversations().iter().any(|item| {
            let ConversationItem::User(user) = item else {
                return false;
            };
            user.prompt.id == prompt.prompt.id
        });
        if !valid(&prompt) || duplicate {
            self.paused = Some(ModeStop::Rejected);
            return false;
        }
        self.mode_prompt = Some(prompt.prompt.id);
        self.records.push_back(QueueRecord::Push(prompt));
        true
    }

    fn collect_controls(
        &mut self,
        session: &Session,
        config: &mut SessionConfig,
        budget: &mut usize,
    ) {
        while self.settings.is_empty() && self.fork.is_none() && *budget > 0 {
            let Ok(command) = self.control.try_recv() else {
                break;
            };
            *budget -= 1;
            self.command(
                command,
                session.id,
                config.permission_mode,
                Occupancy::Idle(&session.state, &mut config.mode),
            );
        }
    }

    /// 输入满时仍接收控制邮件。只剩输入地址时，保留对它的等待。
    pub(super) async fn receive(
        &mut self,
        id: SessionId,
        permission_mode: PermissionMode,
        occupancy: Occupancy<'_>,
    ) {
        let space = self.records.len() < self.input.max_capacity();
        let idle = match occupancy {
            Occupancy::Idle(..) => true,
            Occupancy::Busy(..) => false,
        };
        tokio::select! {
            Some(mail) = self.input.recv(), if space || idle => {
                if space {
                    self.accept(mail);
                } else {
                    // 暂停时没有运行会腾出槽位，退信让发件人可以先请求继续。
                    reply(mail.reply, Err(MailError::Full));
                }
            }
            Some(command) = self.control.recv() => self.command(command, id, permission_mode, occupancy),
            else => {
                if !idle {
                    self.stop.cancelled().await;
                }
            }
        }
    }

    fn accept(&mut self, mail: SessionMail) {
        let valid = match &mail.record {
            QueueRecord::Push(input) | QueueRecord::Replace(input) => valid(input),
            QueueRecord::Remove(_)
            | QueueRecord::Hold(_)
            | QueueRecord::Unhold(_)
            | QueueRecord::Preempt(_) => true,
        };
        if !valid {
            reply(mail.reply, Err(MailError::EmptyContent));
            return;
        }
        self.candidate = None;
        self.requested = true;
        self.records.push_back(mail.record);
        reply(mail.reply, Ok(Receipt::Queued));
    }

    fn command(
        &mut self,
        command: SessionCommand,
        id: SessionId,
        permission_mode: PermissionMode,
        occupancy: Occupancy<'_>,
    ) {
        let (name, extended) = match &occupancy {
            Occupancy::Idle(_, mode) => (&mode.name, mode.extension.is_some()),
            Occupancy::Busy(_, status) => (&status.name, status.has_extension),
        };
        let full = self.settings.len() + self.updates.len() + self.compact.len()
            >= self.control.max_capacity();
        match command {
            SessionCommand::Status(tx) => reply(
                tx,
                Ok(SessionStatus {
                    session_id: id,
                    mode: name.clone(),
                    permission_mode,
                    tail: self.tail,
                    busy: match occupancy {
                        Occupancy::Busy(..) => true,
                        Occupancy::Idle(..) => false,
                    },
                }),
            ),
            SessionCommand::Fork(request, tx) => self.fork = Some(Fork { request, tx }),
            SessionCommand::Rewind(request, tx) => match occupancy {
                Occupancy::Busy(..) => reply(tx, Err(MailError::Busy)),
                Occupancy::Idle(state, _) if self.pending(state) => {
                    reply(tx, Err(MailError::PendingWork))
                }
                Occupancy::Idle(..) => self.settings.push_back(Setting::Rewind(request, tx)),
            },
            SessionCommand::Mode(
                ModeRequest {
                    target,
                    action: ModeAction::Query,
                },
                tx,
            ) => {
                let status = match occupancy {
                    _ if target != *name => Err(MailError::ModeChanged),
                    Occupancy::Idle(_, mode) => Ok(mode.status(self.paused.as_ref())),
                    Occupancy::Busy(_, status) => Ok(status.clone()),
                };
                reply(tx, status);
            }
            SessionCommand::Interrupt(tx) => match occupancy {
                Occupancy::Idle(..) => reply(tx, Ok(Receipt::Idle)),
                Occupancy::Busy(cancel, _) => {
                    // 中断可能早于首次领取。归还的旧邮件保留到显式继续或新任务到达。
                    self.requested = false;
                    cancel.cancel();
                    reply(tx, Ok(Receipt::Applied));
                }
            },
            SessionCommand::Continue(tx) => match occupancy {
                Occupancy::Idle(state, _)
                    if state.context.has_pending_history()
                        || !self.records.is_empty()
                        || state.prompts.pending().any(|(_, held)| !held)
                        || !self.compact.is_empty() =>
                {
                    self.requested = true;
                    reply(tx, Ok(Receipt::Queued));
                }
                Occupancy::Idle(..) => reply(tx, Err(MailError::NoPendingHistory)),
                Occupancy::Busy(..) => reply(tx, Err(MailError::Busy)),
            },

            command if full => command.reject(MailError::Full),
            SessionCommand::ForceCompact(instructions, tx) => {
                self.candidate = None;
                self.requested = true;
                self.compact.push_back(instructions);
                reply(tx, Ok(Receipt::Queued));
            }
            SessionCommand::Configure(update, tx) => {
                self.candidate = None;
                self.updates.push_back(update);
                reply(tx, Ok(Receipt::Queued));
            }
            SessionCommand::SwitchMode(change, tx) => {
                self.settings.push_back(Setting::Mode(change, tx))
            }
            SessionCommand::SetPermissionMode(mode, tx) => {
                self.settings.push_back(Setting::Permission(mode, tx))
            }
            SessionCommand::Mode(request, tx) => {
                // 先前存在切换请求时，目标实例由前一封信的门禁结果决定。
                let switching = self.settings.iter().any(|setting| {
                    let Setting::Mode(_, _) = setting else {
                        return false;
                    };
                    true
                });
                if !switching && request.target != *name {
                    reply(tx, Err(MailError::ModeChanged));
                } else if !switching && !extended {
                    reply(tx, Err(MailError::NoExtension));
                } else {
                    self.settings.push_back(Setting::Extension(request, tx));
                }
            }
        }
    }

    async fn apply_settings<C>(
        &mut self,
        session: &mut Session,
        config: &mut SessionConfig,
        runtime: &mut SessionRuntime<C>,
    ) -> Result<(), SessionError> {
        while !self.stop.is_cancelled() {
            let Some(setting) = self.settings.pop_front() else {
                break;
            };
            let (outcome, event, tx) = match setting {
                Setting::Rewind(request, tx) => {
                    let result = self.rewind(session, config, request).await;
                    reply(tx, result);
                    continue;
                }
                Setting::Extension(request, tx) => {
                    let result = config
                        .mode
                        .apply(
                            request,
                            &mut self.paused,
                            session.id,
                            &session.state.context,
                        )
                        .inspect(|status| {
                            self.candidate = (!status.paused).then_some(Candidate::Start);
                        });
                    reply(tx, result);
                    continue;
                }
                Setting::Mode(change, tx) => {
                    let decision = runtime
                        .hooks
                        .on_mode_change(ModeChangeParams {
                            session_id: session.id,
                            previous_mode: &config.mode.name,
                            next_mode: &change.next.name,
                            reason: change.reason.as_deref(),
                            context: &session.state.context,
                        })
                        .await;
                    match decision {
                        ChangeDecision::Allow => {
                            let event = ModeChanged {
                                previous_mode: Some(config.mode.name.clone()),
                                current_mode: change.next.name.clone(),
                                reason: change.reason,
                            };
                            config.mode = change.next;
                            self.paused = None;
                            self.mode_prompt = None;
                            (Ok(Receipt::Applied), Event::ModeChanged(event), tx)
                        }
                        ChangeDecision::Reject(reason) => (
                            Err(MailError::ModeRejected(reason.clone())),
                            Event::ChangeRejected(ChangeRejected {
                                change: ChangeTarget::Mode,
                                reason,
                            }),
                            tx,
                        ),
                    }
                }
                Setting::Permission(mode, tx) => match runtime.permission.set_mode(mode) {
                    Ok(()) => {
                        config.permission_mode = mode;
                        (Ok(Receipt::Applied), Event::PermissionModeChanged(mode), tx)
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        (
                            Err(MailError::Permission(error)),
                            Event::ChangeRejected(ChangeRejected {
                                change: ChangeTarget::PermissionMode,
                                reason,
                            }),
                            tx,
                        )
                    }
                },
            };
            self.candidate = None;
            reply(tx, outcome);
            publish(&runtime.events, &self.stop, event).await?;
        }
        Ok(())
    }

    /// 候选先落盘再安装。原会话的计数、队列和权限不随前缀回退。
    async fn rewind(
        &mut self,
        session: &mut Session,
        config: &mut SessionConfig,
        request: RewindRequest,
    ) -> Result<RewindReceipt, MailError> {
        if request.expected != self.tail {
            return Err(MailError::HistoryChanged);
        }
        let range = match request.point {
            RewindPoint::BeforePrompt(id) => ForkRange::BeforePrompt(id),
            RewindPoint::ThroughPrompt(id) => ForkRange::ThroughPrompt(id),
        };
        let choice = history::select(&session.state.context, &session.answers, range)?;
        let removed = session.state.context.len() - choice.len();
        let prompts = choice.prompts();
        if removed != 0 {
            // 回退只保留连续前缀。写盘成功后才原位截断，失败时整个窗口仍可用。
            let keep = choice.len();
            session.encoded_len =
                storage::save(&config.context_path, &choice, WriteMode::Update, None)
                    .await?
                    .len();
            session.state.context.truncate(keep);
            session.state.compaction = CompactionState::default();
            history::retain_answers(&session.state.context, &mut session.answers);
            self.candidate = None;
            self.tail = HistoryTail::fresh();
            self.paused = config.mode.extension.as_mut().map(|extension| {
                extension.on_rewind(ModeRewind {
                    previous: request.expected,
                    current: self.tail,
                    context: &session.state.context,
                });
                ModeStop::Rewound
            });
        }
        Ok(RewindReceipt {
            point: request.point,
            removed,
            tail: self.tail,
            prompts,
        })
    }

    /// 结果只交给启动该次运行的模式。延迟到下次收件后才交付候选。
    pub(super) fn schedule(
        &mut self,
        session: &Session,
        config: &mut SessionConfig,
        done: &Completion,
        now: Timestamp,
    ) {
        let Some(extension) = config.mode.extension.as_mut() else {
            return;
        };
        let input = ModeInput {
            session_id: session.id,
            context: &session.state.context,
            trigger_prompt_id: done.trigger,
            admitted: &done.admitted,
            finished: &done.finished,
            cancelled: done.cancelled,
            automatic: self.mode_prompt.is_some(),
            paused: self.paused.is_some(),
            now,
        };
        extension.on_result(input);
        let paused = self.paused.is_none() && extension.paused();
        let continue_without_answer =
            done.finished.turn_count > 0 && extension.continue_without_answer();
        let rejected = self
            .mode_prompt
            .is_some_and(|id| !done.admitted.contains(&id));
        self.mode_prompt = None;
        let stop = match &done.finished.outcome {
            _ if done.cancelled => ModeStop::Interrupted,
            _ if rejected => ModeStop::Rejected,
            _ if paused => ModeStop::Paused,
            LoopOutcome::Natural(position) if position.is_some() || continue_without_answer => {
                if self.stop.is_cancelled() || done.result.is_err() {
                    return;
                }
                let mut budget = self.control.len();
                self.collect_controls(session, config, &mut budget);
                if self.paused.is_some()
                    || self.pending(&session.state)
                    || self.disconnected()
                    || !self.control.is_empty()
                {
                    return;
                }
                let Some(extension) = config.mode.extension.as_ref() else {
                    return;
                };
                match extension.next_prompt(input) {
                    Ok(candidate) => {
                        self.candidate = candidate.map(Candidate::FollowUp);
                        return;
                    }
                    Err(reason) => ModeStop::Failed(reason),
                }
            }
            LoopOutcome::Natural(_) => return,
            LoopOutcome::MaxTurnsReached => ModeStop::Limit,
            LoopOutcome::Interrupted(_) => ModeStop::Interrupted,
            LoopOutcome::Failed(failure) => ModeStop::Failed(failure.to_string()),
            LoopOutcome::HookStopped(reason) => ModeStop::Failed(reason.clone()),
            LoopOutcome::ToolStopped | LoopOutcome::ModelStopped(_) | LoopOutcome::Deferred => {
                ModeStop::Stopped
            }
        };
        self.paused = Some(stop);
    }

    pub(super) fn close(&mut self) {
        self.input.close();
        self.control.close();
        for setting in self.settings.drain(..) {
            match setting {
                Setting::Mode(_, tx) | Setting::Permission(_, tx) => {
                    reply(tx, Err(MailError::Closed))
                }
                Setting::Extension(_, tx) => reply(tx, Err(MailError::Closed)),
                Setting::Rewind(_, tx) => reply(tx, Err(MailError::Closed)),
            }
        }
        while let Ok(mail) = self.input.try_recv() {
            reply(mail.reply, Err(MailError::Closed));
        }
        while let Ok(command) = self.control.try_recv() {
            command.reject(MailError::Closed);
        }
    }
}

/// 仍有发送端时，已投邮件和未投递的预约都会阻止取得全部容量。
fn reserve_all<T>(
    sender: Option<&Sender<T>>,
) -> Result<Option<PermitIterator<'_, T>>, TrySendError<()>> {
    sender
        .map(|tx| tx.try_reserve_many(tx.max_capacity()))
        .transpose()
}

fn valid(input: &QueuedPrompt) -> bool {
    input.prompt.content.iter().any(|item| match item {
        PromptContent::Text(text) => !text.as_str().trim().is_empty(),
        PromptContent::Audio(_)
        | PromptContent::Image(_)
        | PromptContent::Video(_)
        | PromptContent::File(_) => true,
    })
}
