//! 忙态只在此作用域内存在。AgentLoop 独占可变数据，收件与转发可在等待模型时继续。

use std::ptr;

use super::persist::Persist;
use crate::history::{self, AnswerBoundary};
use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{
    AgentLoop, ConfigUpdate as LoopUpdate, LoopCommand, LoopTools, QueueRecord, run_agent_loop,
};
use aelita_events::{
    AgentLoopFinished, CompactionResult, Continuation, Event, LoopOutcome, Observation,
    StreamEvent, observation_channel,
};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{PromptId, RequestId, ResponseId, TurnIndex};
use aelita_types::protocol::Usage;
use tokio::sync::mpsc;
use tokio::task::{JoinSet, spawn_blocking};
use tokio_util::sync::CancellationToken;

use super::state::{Fork, Inbox, Occupancy};
use crate::mail::reply;
use crate::session::{publish, reserve_event};
use crate::storage;
use crate::{
    ConfigUpdate, HistoryTail, MailError, ModeStop, Session, SessionConfig, SessionError,
    SessionRuntime,
};

pub(super) struct Completion {
    pub finished: AgentLoopFinished,
    pub result: Result<(), SessionError>,
    pub cancelled: bool,
    pub trigger: Option<PromptId>,
    pub admitted: Vec<PromptId>,
}

/// 单次运行只记输入和已确认的回答边界，不保存事件副本。
#[derive(Default)]
struct Trace {
    // 只有扩展的结果回调需要整批输入 ID，基础模式只维护人工回答边界。
    admitted: Option<Vec<PromptId>>,
    humans: Vec<(TurnIndex, PromptId)>,
    response: Option<(TurnIndex, RequestId, ResponseId)>,
    compaction_cost: Usage,
}

impl Trace {
    /// 只跟踪实际收到的末条响应。工具、截断和暂停的续写不会提前结束本组。
    async fn observe(
        &mut self,
        event: &Event,
        answers: &mut Vec<AnswerBoundary>,
        meter: Option<&mpsc::Sender<(TurnIndex, Usage)>>,
    ) -> Result<(), SessionError> {
        match event {
            Event::PromptAdded(added) => {
                let id = added.item.prompt.id;
                for admitted in self.admitted.iter_mut() {
                    admitted.push(id);
                }
                if added.item.synthetic_reason.is_human() {
                    self.humans.extend(added.turn.map(|turn| (turn, id)));
                }
            }
            // 压缩可能先于报告完成的工具。把它计入该次回执，轮末再以累计值核对。
            Event::CompactionEnded(end) if meter.is_some() => {
                let CompactionResult::Completed(completed) = &end.result else {
                    return Ok(());
                };
                self.compaction_cost += completed.usage;
            }
            Event::Sampler(sample) => {
                let Ok(StreamEvent::Message(reply)) = &sample.envelope.outcome else {
                    return Ok(());
                };
                self.response = reply
                    .messages
                    .last()
                    .map(|last| (sample.turn, sample.envelope.request_id, last.response_id));
                let Some(meter) = meter else { return Ok(()) };
                let cost = self.compaction_cost + reply.usage.unwrap_or_default();
                meter.reserve().await?.send((sample.turn, cost));
                self.compaction_cost = Usage::default();
            }
            Event::LoopContinued(next) if next.reason == Continuation::FollowUp => {
                let Some((turn, _, response)) = self.response.take() else {
                    return Ok(());
                };
                if turn == next.after_turn {
                    self.confirm(turn, response, answers);
                }
            }
            Event::AgentLoopFinished(done) => {
                let LoopOutcome::Natural(Some(position)) = done.outcome else {
                    return Ok(());
                };
                let Some((turn, request, response)) = self.response.take() else {
                    return Ok(());
                };
                if request == position.request_id {
                    self.confirm(turn, response, answers);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn confirm(
        &mut self,
        turn: TurnIndex,
        response_id: ResponseId,
        answers: &mut Vec<AnswerBoundary>,
    ) {
        // FollowUp 的新输入可能已先于续跑事件进入窗口，按实际 Turn 分开。
        let end = self
            .humans
            .partition_point(|(index, _)| index.into_inner() <= turn.into_inner());
        let (group, _) = self.humans.split_at(end);
        let (Some(&(_, first)), Some(&(_, last))) = (group.first(), group.last()) else {
            return;
        };
        answers.push(AnswerBoundary {
            first,
            last,
            response_id,
        });
        self.humans.drain(..end);
    }
}

/// 中断后的工具续跑可能没有新输入，保留仍待回答的那组人工提示。
fn pending_users(context: &Context, next: TurnIndex) -> Vec<(TurnIndex, PromptId)> {
    if !context.has_pending_history() {
        return Vec::new();
    }
    let mut pending = Vec::new();
    for item in context.conversations().iter().rev() {
        match item {
            ConversationItem::Assistant(answer) if !answer.has_tool_uses() => break,
            _ => pending.extend(history::human(item).map(|prompt| (next, prompt.id))),
        }
    }
    pending.reverse();
    pending
}

/// 只借助已提交的文件创建分支。发送回执后再交付观测事件，观测背压不延迟回信。
async fn fork_committed(
    request: Fork,
    source: AbsolutePathBuf,
    answers: Vec<AnswerBoundary>,
    events: Observation,
    stop: CancellationToken,
) -> Result<(), SessionError> {
    // 同一个磁盘任务完成读取、范围校验和写盘，避免把整份窗口送回 Actor 再编码。
    let target = request.request.target.clone();
    let range = request.request.range;
    let job = spawn_blocking(move || {
        let context = storage::read(&source)?;
        let selected = history::select(&context, &answers, range)?;
        storage::create_branch(&target, &selected)?;
        Ok::<_, MailError>(())
    });
    let result = match job.await {
        Ok(result) => result,
        Err(error) => Err(storage::StorageError::Task(error).into()),
    };
    let event = request.finish(result);
    publish(&events, &stop, event).await
}

fn trigger(record: &QueueRecord) -> Option<PromptId> {
    match record {
        QueueRecord::Push(item) | QueueRecord::Replace(item) => Some(item.prompt.id),
        QueueRecord::Unhold(change) => Some(change.id),
        QueueRecord::Preempt(id) => Some(*id),
        QueueRecord::Hold(_) | QueueRecord::Remove(_) => None,
    }
}

pub(super) async fn execute<C: Send + 'static>(
    session: &mut Session,
    config: &mut SessionConfig,
    runtime: &mut SessionRuntime<C>,
    inbox: &mut Inbox,
) -> Result<Completion, SessionError> {
    let id = session.id;
    let cancel = inbox.stop.child_token();
    let stop = inbox.stop.clone();
    // 变更清单交给 AgentLoop，配置本体留在这里供本次运行借用。
    let (mut profiles, metadata): (Vec<_>, Vec<_>) = inbox
        .updates
        .drain(..)
        .map(|update| (update.next, (update.source, update.changes)))
        .unzip();
    // 运行中扩展与宿主 Hook 一起独占借出。查询只读取上一次已提交的进度。
    let status = config.mode.status(inbox.paused.as_ref());
    // 显式暂停只停止自动调度。用户仍能在普通输入中查询已经暂停的任务。
    let extension = config
        .mode
        .extension
        .as_deref_mut()
        .filter(|_| !status.paused || status.reason == Some(ModeStop::Paused));
    let extra = extension.as_ref().and_then(|mode| mode.tools());
    let tools = config.run.run_tools(extra);
    let inference = config.run.inference(tools.as_ref());
    let mut active = config.run.bind(&inference, tools.as_ref());
    let directories: Vec<_> = profiles
        .iter()
        .map(|profile| profile.run_tools(extra))
        .collect();
    let candidates: Vec<_> = profiles
        .iter()
        .zip(&directories)
        .map(|(profile, tools)| profile.inference(tools.as_ref()))
        .collect();
    let compact = inbox.compact.pop_front();
    let mut sent_compact = compact.is_some();
    let capacity = config.mail_capacity.into_inner() + profiles.len() + usize::from(sent_compact);
    let (send, mut commands) = mpsc::channel(capacity);
    let updates = metadata
        .into_iter()
        .zip(profiles.iter().zip(&candidates).zip(&directories))
        .map(|((source, changes), ((profile, view), tools))| {
            LoopCommand::Configure(Box::new(LoopUpdate {
                source,
                changes,
                next: profile.bind(view, tools.as_ref()),
            }))
        });
    let trigger_prompt_id = inbox.records.iter().find_map(trigger);
    let count = inbox.records.len().min(config.mail_capacity.into_inner());
    let prompts = inbox.records.drain(..count).map(LoopCommand::Prompt);
    for command in updates
        .chain(compact.map(LoopCommand::ForceCompact))
        .chain(prompts)
    {
        send.reserve().await?.send(command);
    }
    inbox.requested = false;
    let (events, receiver) = observation_channel(config.run.channel_capacity);
    let mut forks = JoinSet::new();
    let mut trace = Trace {
        admitted: status.has_extension.then(Vec::new),
        humans: pending_users(&session.state.context, session.state.next_turn),
        ..Trace::default()
    };
    // 工具结果先于轮末 Hook 写入，转发本次真实用量供模式在提交报告前结算。
    let (meter, samples) = match extra {
        Some(_) => {
            let (send, recv) = mpsc::channel(1);
            (Some(send), Some(recv))
        }
        None => (None, None),
    };
    let mut hook = Persist::new(
        runtime.hooks.as_mut(),
        extension,
        &config.context_path,
        session,
        samples,
    );
    let (result, terminal) = {
        let drive = async {
            let agent = AgentLoop {
                session_id: id,
                trigger_prompt_id,
                state: &mut session.state,
                config: &mut active,
                commands: &mut commands,
                hooks: &mut hook,
                observation: &events,
                cancel: &cancel,
                now: runtime.now,
                next_prompt_id: PromptId::now_v7,
                next_request_id: RequestId::now_v7,
            };
            let tools = LoopTools {
                execution: &mut runtime.execution,
                permission: &mut runtime.permission,
                approvals: runtime.approvals.as_ref(),
                reviewer: runtime.reviewer.as_deref(),
            };
            let result = run_agent_loop(&runtime.sampler, agent, &runtime.compaction, tools).await;
            drop(events);
            result
        };
        // 发送阻塞时仍能处理中断、状态和 Fork。切点在对外投递续跑事件之前确认。
        let serve = async {
            let mut input = receiver;
            let billing = meter;
            let mut pending = None;
            loop {
                // 同一准备阶段的多条压缩指令会互相覆盖，每次运行只转交一条。
                let can_send = inbox.can_forward() && !cancel.is_cancelled();
                let compact = !sent_compact && !inbox.compact.is_empty();
                let prompt = inbox.compact.is_empty() && !inbox.records.is_empty();
                tokio::select! {
                    event = input.recv(), if pending.is_none() => {
                        let event = event.ok_or(SessionError::MissingCompletion)?;
                        trace.observe(&event, &mut session.answers, billing.as_ref()).await?;
                        let Event::AgentLoopFinished(done) = event else {
                            pending = Some(event);
                            continue;
                        };
                        break Ok::<_, SessionError>(done);
                    }
                    slot = reserve_event(&runtime.events, &stop), if pending.is_some() => {
                        let Some(event) = pending.take() else {continue};
                        slot?.send(event);
                    }
                    () = inbox.receive(id, config.permission_mode, Occupancy::Busy(&cancel, &status)), if !stop.is_cancelled() => {
                        let Some(request) = inbox.fork.take() else { continue };
                        if forks.len() >= config.control_capacity.into_inner() {
                            reply(request.tx, Err(MailError::Full));
                            continue;
                        }
                        let answers = match request.request.range {
                            crate::ForkRange::Full => Vec::new(),
                            _ => session.answers.clone(),
                        };
                        forks.spawn(fork_committed(
                            request,
                            config.context_path.clone(),
                            answers,
                            runtime.events.clone(),
                            stop.clone(),
                        ));
                    }
                    Some(joined) = forks.join_next(), if !forks.is_empty() => {
                        joined??;
                    }
                    () = runtime.events.closed(), if !cancel.is_cancelled() => cancel.cancel(),
                    permit = send.reserve(), if can_send && compact => {
                        let Some(instructions) = inbox.compact.pop_front() else { continue };
                        permit?.send(LoopCommand::ForceCompact(instructions));
                        sent_compact = true;
                    }
                    permit = send.reserve(), if can_send && prompt => {
                        let Some(record) = inbox.records.pop_front() else { continue };
                        permit?.send(LoopCommand::Prompt(record));
                    }
                }
            }
        };
        let observe = async { serve.await.inspect_err(|_| cancel.cancel()) };
        tokio::join!(drive, observe)
    };

    // 已受理的任务可读到任一次完整提交。退出当前运行前等它们完成回信。
    let mut delivered = Ok(());
    while let Some(joined) = forks.join_next().await {
        delivered = delivered.and(joined.map_err(SessionError::from).flatten());
    }
    let written = hook.finish(&session.state.context).await?;
    session.encoded_len = written.unwrap_or(session.encoded_len);
    if written.is_some() {
        inbox.tail = HistoryTail::fresh();
    }
    delivered?;
    let finished = terminal?;
    if hook.compacted {
        history::retain_answers(&session.state.context, &mut session.answers);
    }

    // 轮间命令可能晚于最后一次领取。先取回它们，再拼接 Actor 尚未转交的邮件。
    drop(send);
    let mut remaining = Vec::new();
    let mut prompts = 0;
    while let Ok(command) = commands.try_recv() {
        match command {
            LoopCommand::Prompt(record) => {
                inbox.records.push_back(record);
                prompts += 1;
            }
            LoopCommand::ForceCompact(instructions) => inbox.compact.push_front(instructions),
            LoopCommand::Configure(update) => remaining.push((update.source, update.changes)),
            LoopCommand::Interrupt(reason) => {
                tracing::debug!(?reason, "中断只对本次运行生效");
            }
        }
    }
    inbox.records.rotate_right(prompts);
    // AgentLoop 只在门禁和模型切换成功后替换请求借用。借用指向实际生效的那份配置。
    let selected = candidates
        .iter()
        .position(|view| ptr::eq(active.request.inference, view));

    drop(commands);
    let pending = profiles.drain(profiles.len() - remaining.len()..);
    for ((source, changes), next) in remaining.into_iter().zip(pending).rev() {
        inbox.updates.push_front(Box::new(ConfigUpdate {
            source,
            changes,
            next,
        }));
    }
    match selected {
        Some(index) => config.run = profiles.swap_remove(index),
        None => {
            // 保持原配置。
        }
    }
    match &finished.outcome {
        LoopOutcome::HookStopped(_) => inbox.requested = false,
        _ if !cancel.is_cancelled() => {
            inbox.requested = !inbox.records.is_empty() || !inbox.compact.is_empty()
        }
        _ => {}
    }
    Ok(Completion {
        finished,
        trigger: trigger_prompt_id,
        admitted: trace.admitted.unwrap_or_default(),
        result: result.map_err(|error| SessionError::Agent(Box::new(error))),
        cancelled: cancel.is_cancelled(),
    })
}
