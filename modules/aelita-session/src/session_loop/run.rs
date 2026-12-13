//! 忙态只在此作用域内存在。AgentLoop 独占可变数据，收件与转发可在等待模型时继续。

use std::ptr;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{
    AgentLoop, ConfigUpdate as LoopUpdate, LoopCommand, LoopTools, QueueRecord, run_agent_loop,
};
use aelita_events::{
    AgentLoopFinished, Event, Observation, ObservationReceiver, observation_channel,
};
use aelita_types::id::{PromptId, RequestId};
use tokio::sync::mpsc;
use tokio::task::{JoinSet, spawn_blocking};
use tokio_util::sync::CancellationToken;

use super::state::{Fork, Inbox, Occupancy};
use crate::mail::reply;
use crate::session::publish;
use crate::storage;
use crate::{
    ConfigUpdate, MailError, RunConfig, Session, SessionConfig, SessionError, SessionRuntime,
};

pub(super) struct Completion {
    pub finished: AgentLoopFinished,
    pub result: Result<(), SessionError>,
    pub cancelled: bool,
}

/// 只暂存最后一条结束事件，等窗口提交后再交付。中间事件直接转发。
async fn forward(
    mut input: ObservationReceiver,
    output: &Observation,
    stop: &CancellationToken,
    cancel: &CancellationToken,
) -> Result<AgentLoopFinished, SessionError> {
    while let Some(event) = input.recv().await {
        let Event::AgentLoopFinished(finished) = event else {
            publish(output, stop, event)
                .await
                .inspect_err(|_| cancel.cancel())?;
            continue;
        };
        return Ok(finished);
    }
    Err(SessionError::MissingCompletion)
}

/// 只借助已提交的文件创建分支。发送回执后再交付观测事件，观测背压不延迟回信。
async fn fork_committed(
    request: Fork,
    source: AbsolutePathBuf,
    events: Observation,
    stop: CancellationToken,
) -> Result<(), SessionError> {
    let event = spawn_blocking(move || {
        let result = storage::read(&source).and_then(|parent| {
            let (_, stored) = storage::fork(parent, request.id, &request.target);
            stored
        });
        request.finish(result)
    })
    .await?;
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
    let inference = config.run.inference();
    let mut active = config.run.bind(&inference);
    let candidates: Vec<_> = profiles.iter().map(RunConfig::inference).collect();
    let compact = inbox.compact.pop_front();
    let mut sent_compact = compact.is_some();
    let capacity = config.mail_capacity.into_inner() + profiles.len() + usize::from(sent_compact);
    let (send, mut commands) = mpsc::channel(capacity);
    let updates = metadata
        .into_iter()
        .zip(profiles.iter().zip(&candidates))
        .map(|((source, changes), (profile, view))| {
            LoopCommand::Configure(Box::new(LoopUpdate {
                source,
                changes,
                next: profile.bind(view),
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
    let mut delivered = Ok(());
    let (result, terminal) = {
        let drive = async {
            let agent = AgentLoop {
                session_id: id,
                trigger_prompt_id,
                state: &mut session.state,
                config: &mut active,
                commands: &mut commands,
                hooks: runtime.hooks.as_mut(),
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
        let emit = forward(receiver, &runtime.events, &stop, &cancel);
        let running = async { tokio::join!(drive, emit) };
        tokio::pin!(running);
        loop {
            // 同一准备阶段的多条压缩指令会互相覆盖，每次运行只转交一条。
            let can_send = inbox.can_forward() && !cancel.is_cancelled();
            let compact = !sent_compact && !inbox.compact.is_empty();
            let prompt = inbox.compact.is_empty() && !inbox.records.is_empty();
            tokio::select! {
                completed = &mut running => break completed,
                () = inbox.receive(id, &config.mode.name, config.permission_mode, Occupancy::Busy(&cancel)), if !stop.is_cancelled() => {
                    let Some(request) = inbox.forks.pop_front() else { continue };
                    if forks.len() >= config.control_capacity.into_inner() {
                        reply(request.tx, Err(MailError::Full));
                        continue;
                    }
                    forks.spawn(fork_committed(
                        request,
                        config.context_path.clone(),
                        runtime.events.clone(),
                        stop.clone(),
                    ));
                }
                Some(joined) = forks.join_next(), if !forks.is_empty() => {
                    delivered = delivered.and(joined.map_err(SessionError::from).flatten());
                    if delivered.is_err() { cancel.cancel(); }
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

    // 当次运行归还后，先等已受理的分支读完旧文件，再允许下一次原子提交。
    while let Some(joined) = forks.join_next().await {
        delivered = delivered.and(joined.map_err(SessionError::from).flatten());
    }
    delivered?;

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
    if !cancel.is_cancelled() {
        inbox.requested = !inbox.records.is_empty() || !inbox.compact.is_empty();
    }
    Ok(Completion {
        finished: terminal?,
        result: result.map_err(|error| SessionError::Agent(Box::new(error))),
        cancelled: cancel.is_cancelled(),
    })
}
