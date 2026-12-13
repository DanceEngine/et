//! Actor 独占两个有界收件端。忙时只接收输入和控制意图，不访问运行数据。

use std::collections::VecDeque;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{LoopState, QueueRecord};
use aelita_events::{
    AgentLoopFinished, ChangeRejected, ChangeTarget, Event, LoopOutcome, ModeChanged,
    SessionForkFailed,
};
use aelita_hooks::{ChangeDecision, ModeChangeParams};
use aelita_permission::PermissionMode;
use aelita_types::id::{ModeName, SessionId};
use aelita_types::prompt::PromptContent;
use tokio::sync::mpsc::{self, Receiver};
use tokio_util::sync::CancellationToken;

use crate::mail::reply;
use crate::session::publish;
use crate::{
    ConfigUpdate, MailAddr, MailError, MailReply, ModeChange, ModeInput, Receipt, Session,
    SessionCommand, SessionConfig, SessionError, SessionMail, SessionRuntime, SessionStatus,
    StorageError,
};

/// 空闲时可检查工作窗口。忙时运行独占窗口，控制面只能取消本次运行。
pub(super) enum Occupancy<'a> {
    Idle(&'a LoopState),
    Busy(&'a CancellationToken),
}

/// 空闲时一次只移交一项工作，分支命令不会触发 AgentLoop。
pub(super) enum Action {
    Run,
    Fork(Fork),
    Stop,
}

enum Setting {
    Mode(ModeChange),
    Permission(PermissionMode),
}

/// 分支只回信文件路径。创建成功或失败的观测事件都归原会话。
pub(super) struct Fork {
    pub id: SessionId,
    pub target: AbsolutePathBuf,
    pub tx: MailReply<AbsolutePathBuf>,
}

impl Fork {
    pub(super) fn finish(self, result: Result<(), StorageError>) -> Event {
        match result {
            Ok(()) => {
                reply(self.tx, Ok(self.target));
                Event::SessionForked(self.id)
            }
            Err(error) => {
                let message = error.to_string();
                reply(self.tx, Err(error.into()));
                Event::SessionForkFailed(SessionForkFailed {
                    child_id: self.id,
                    message,
                })
            }
        }
    }
}

pub(crate) struct Inbox {
    input: Receiver<SessionMail>,
    control: Receiver<SessionCommand>,
    pub(crate) stop: CancellationToken,
    pub(super) forks: VecDeque<Fork>,
    pub(super) records: VecDeque<QueueRecord>,
    settings: VecDeque<(Setting, MailReply)>,
    pub(super) updates: VecDeque<Box<ConfigUpdate>>,
    pub(super) compact: VecDeque<Option<String>>,
    /// 只有新任务或显式继续才能唤醒被中断的工作。
    pub(super) requested: bool,
}

impl Inbox {
    pub(crate) fn open(config: &SessionConfig) -> (MailAddr, Self) {
        let (input, mail) = mpsc::channel(config.mail_capacity.into_inner());
        let (control, commands) = mpsc::channel(config.control_capacity.into_inner());
        let inbox = Self {
            input: mail,
            control: commands,
            stop: CancellationToken::new(),
            forks: VecDeque::new(),
            records: VecDeque::new(),
            settings: VecDeque::new(),
            updates: VecDeque::new(),
            compact: VecDeque::new(),
            requested: false,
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

    /// 每次只处理已到达的一批信。遇到权限或模式切换，先应用再处理后续状态查询。
    pub(super) async fn wait<C>(
        &mut self,
        session: &Session,
        config: &mut SessionConfig,
        runtime: &mut SessionRuntime<C>,
    ) -> Result<Action, SessionError> {
        let stop = self.stop.clone();
        while !stop.is_cancelled() {
            let mut budget = self.control.len();
            loop {
                self.collect_controls(session, config, &mut budget);
                if self.settings.is_empty() {
                    break;
                }
                self.apply_settings(session, config, runtime).await?;
            }
            for _ in self.records.len()..self.input.max_capacity() {
                let Ok(mail) = self.input.try_recv() else {
                    break;
                };
                self.accept(mail);
            }
            if stop.is_cancelled() {
                break;
            }
            match self.forks.pop_front() {
                Some(request) => return Ok(Action::Fork(request)),
                None if self.requested => return Ok(Action::Run),
                None if self.disconnected() => break,
                None => tokio::select! {
                    () = stop.cancelled() => break,
                    () = runtime.events.closed() => return Err(SessionError::ObserverClosed),
                    () = self.receive(session.id, &config.mode.name, config.permission_mode, Occupancy::Idle(&session.state)) => continue,
                },
            }
        }
        Ok(Action::Stop)
    }

    fn collect_controls(&mut self, session: &Session, config: &SessionConfig, budget: &mut usize) {
        // 同批的分支请求不能遮住后续的模式切换，导致旧模式误发下一条输入。
        while self.settings.is_empty()
            && self.forks.len() < self.control.max_capacity()
            && *budget > 0
        {
            let Ok(command) = self.control.try_recv() else {
                break;
            };
            *budget -= 1;
            self.command(
                command,
                session.id,
                &config.mode.name,
                config.permission_mode,
                Occupancy::Idle(&session.state),
            );
        }
    }

    /// 输入满时仍接收控制邮件。只剩输入地址时，保留对它的等待。
    pub(super) async fn receive(
        &mut self,
        id: SessionId,
        mode: &ModeName,
        permission_mode: PermissionMode,
        occupancy: Occupancy<'_>,
    ) {
        let space = self.records.len() < self.input.max_capacity();
        let idle = match occupancy {
            Occupancy::Idle(_) => true,
            Occupancy::Busy(_) => false,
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
            Some(command) = self.control.recv() => self.command(command, id, mode, permission_mode, occupancy),
            else => {
                if !idle {
                    self.stop.cancelled().await;
                }
            }
        }
    }

    fn accept(&mut self, mail: SessionMail) {
        let valid = match &mail.record {
            QueueRecord::Push(input) | QueueRecord::Replace(input) => {
                input.prompt.content.iter().any(|item| match item {
                    PromptContent::Text(text) => !text.as_str().trim().is_empty(),
                    PromptContent::Audio(_)
                    | PromptContent::Image(_)
                    | PromptContent::Video(_)
                    | PromptContent::File(_) => true,
                })
            }
            QueueRecord::Remove(_)
            | QueueRecord::Hold(_)
            | QueueRecord::Unhold(_)
            | QueueRecord::Preempt(_) => true,
        };
        if !valid {
            reply(mail.reply, Err(MailError::EmptyContent));
            return;
        }
        self.requested = true;
        self.records.push_back(mail.record);
        reply(mail.reply, Ok(Receipt::Queued));
    }

    fn command(
        &mut self,
        command: SessionCommand,
        id: SessionId,
        mode: &ModeName,
        permission_mode: PermissionMode,
        occupancy: Occupancy<'_>,
    ) {
        let full = self.settings.len() + self.updates.len() + self.compact.len()
            >= self.control.max_capacity();
        match command {
            SessionCommand::Status(tx) => reply(
                tx,
                Ok(SessionStatus {
                    session_id: id,
                    mode: mode.clone(),
                    permission_mode,
                    busy: match occupancy {
                        Occupancy::Busy(_) => true,
                        Occupancy::Idle(_) => false,
                    },
                }),
            ),
            SessionCommand::Fork(target, tx) => {
                self.forks.push_back(Fork {
                    id: SessionId::now_v7(),
                    target,
                    tx,
                });
            }
            SessionCommand::Interrupt(tx) => match occupancy {
                Occupancy::Idle(_) => reply(tx, Ok(Receipt::Idle)),
                Occupancy::Busy(cancel) => {
                    // 中断可能早于首次领取。归还的旧邮件保留到显式继续或新任务到达。
                    self.requested = false;
                    cancel.cancel();
                    reply(tx, Ok(Receipt::Applied));
                }
            },
            SessionCommand::Continue(tx) => match occupancy {
                Occupancy::Idle(state)
                    if state.context.has_pending_history()
                        || !self.records.is_empty()
                        || state.prompts.pending().any(|(_, held)| !held)
                        || !self.compact.is_empty() =>
                {
                    self.requested = true;
                    reply(tx, Ok(Receipt::Queued));
                }
                Occupancy::Idle(_) => reply(tx, Err(MailError::NoPendingHistory)),
                Occupancy::Busy(_) => reply(tx, Err(MailError::Busy)),
            },
            command if full => command.reject(MailError::Full),
            SessionCommand::ForceCompact(instructions, tx) => {
                self.requested = true;
                self.compact.push_back(instructions);
                reply(tx, Ok(Receipt::Queued));
            }
            SessionCommand::Configure(update, tx) => {
                self.updates.push_back(update);
                reply(tx, Ok(Receipt::Queued));
            }
            SessionCommand::SwitchMode(change, tx) => {
                self.settings.push_back((Setting::Mode(change), tx))
            }
            SessionCommand::SetPermissionMode(mode, tx) => {
                self.settings.push_back((Setting::Permission(mode), tx))
            }
        }
    }

    /// 归还独占数据后，按接收顺序执行门禁。回执对应实际生效或拒绝。
    async fn apply_settings<C>(
        &mut self,
        session: &Session,
        config: &mut SessionConfig,
        runtime: &mut SessionRuntime<C>,
    ) -> Result<(), SessionError> {
        while let Some((setting, tx)) = self.settings.pop_front() {
            let (outcome, event) = match setting {
                Setting::Mode(change) => {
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
                            (Ok(Receipt::Applied), Event::ModeChanged(event))
                        }
                        ChangeDecision::Reject(reason) => (
                            Err(MailError::ModeRejected(reason.clone())),
                            Event::ChangeRejected(ChangeRejected {
                                change: ChangeTarget::Mode,
                                reason,
                            }),
                        ),
                    }
                }
                Setting::Permission(mode) => match runtime.permission.set_mode(mode) {
                    Ok(()) => {
                        config.permission_mode = mode;
                        (Ok(Receipt::Applied), Event::PermissionModeChanged(mode))
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        (
                            Err(MailError::Permission(error)),
                            Event::ChangeRejected(ChangeRejected {
                                change: ChangeTarget::PermissionMode,
                                reason,
                            }),
                        )
                    }
                },
            };
            reply(tx, outcome);
            publish(&runtime.events, &self.stop, event).await?;
        }
        Ok(())
    }

    /// 已到达的外部邮件优先，模式只在正常回答后且没有待办时续跑。
    pub(super) fn schedule(
        &mut self,
        session: &Session,
        config: &mut SessionConfig,
        finished: &AgentLoopFinished,
    ) {
        match &finished.outcome {
            LoopOutcome::HookStopped(_) => {
                self.requested = false;
                return;
            }
            LoopOutcome::Natural(Some(_)) => {
                // 只有完整回答可以触发模式扩展。
            }
            LoopOutcome::Natural(None)
            | LoopOutcome::MaxTurnsReached
            | LoopOutcome::ToolStopped
            | LoopOutcome::ModelStopped(_)
            | LoopOutcome::Deferred
            | LoopOutcome::Interrupted(_)
            | LoopOutcome::Failed(_) => return,
        }
        let mut budget = self.control.len();
        self.collect_controls(session, config, &mut budget);
        if self.requested
            || !self.can_forward()
            || self.disconnected()
            || !self.input.is_empty()
            || self.stop.is_cancelled()
            || session.state.prompts.pending().next().is_some()
        {
            return;
        }
        let Some(extension) = &mut config.mode.extension else {
            return;
        };
        let Some(prompt) = extension.next_prompt(ModeInput {
            session_id: session.id,
            context: &session.state.context,
            finished,
        }) else {
            return;
        };
        self.records.push_back(QueueRecord::Push(prompt));
        self.requested = true;
    }

    pub(super) fn close(&mut self) {
        self.input.close();
        self.control.close();
        for (_, tx) in self.settings.drain(..) {
            reply(tx, Err(MailError::Closed));
        }
        while let Ok(mail) = self.input.try_recv() {
            reply(mail.reply, Err(MailError::Closed));
        }
        while let Ok(command) = self.control.try_recv() {
            command.reject(MailError::Closed);
        }
        for request in self.forks.drain(..) {
            reply(request.tx, Err(MailError::Closed));
        }
    }
}
