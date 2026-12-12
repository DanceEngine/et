//! 队列只保存尚未领取的输入。逐条领取，Hook 中断时后续输入仍归宿主持有。

use std::collections::HashSet;

use aelita_events::{
    Event, PromptAction, PromptQueueChange, PromptRejected, PromptRejection, RejectedQueueChange,
    emit_observation,
};
use aelita_hooks::{ContextHookAction, PromptSubmitAction, PromptSubmitParams};
use aelita_types::context::UserItem;
use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt, PromptSource};

use crate::input::{append, handle};
use crate::{AgentLoop, LoopError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpMode {
    Single,
    Merge,
}

#[derive(Debug)]
pub struct QueuedPrompt {
    pub prompt: Prompt,
    pub follow_up: FollowUpMode,
}

#[derive(Debug)]
pub struct PromptChange {
    pub id: PromptId,
    pub at: Timestamp,
}

#[derive(Debug)]
pub enum QueueRecord {
    Push(QueuedPrompt),
    Replace(QueuedPrompt),
    Remove(PromptChange),
    Hold(PromptChange),
    Unhold(PromptChange),
    Preempt(PromptId),
}

#[derive(Debug)]
struct Pending {
    input: QueuedPrompt,
    latest: Timestamp,
    held: bool,
}

#[derive(Debug, Default)]
pub struct PromptQueue {
    pending: Vec<Pending>,
    consumed: HashSet<PromptId>,
    priority: Option<PromptId>,
}

impl PromptQueue {
    pub fn pending(&self) -> impl Iterator<Item = (&QueuedPrompt, bool)> {
        self.pending.iter().map(|entry| (&entry.input, entry.held))
    }
}

/// 每条操作只有一个观测结果，拒绝变更时保留原项。
pub(crate) fn apply(queue: &mut PromptQueue, record: QueueRecord) -> Event {
    let (prompt_id, action) = match &record {
        QueueRecord::Push(item) => (item.prompt.id, PromptAction::Push),
        QueueRecord::Replace(item) => (item.prompt.id, PromptAction::Replace),
        QueueRecord::Remove(change) => (change.id, PromptAction::Remove),
        QueueRecord::Hold(change) => (change.id, PromptAction::Hold),
        QueueRecord::Unhold(change) => (change.id, PromptAction::Unhold),
        QueueRecord::Preempt(id) => (*id, PromptAction::Preempt),
    };
    match update(queue, prompt_id, record, action == PromptAction::Hold) {
        Ok(()) => Event::PromptQueueChanged(PromptQueueChange { prompt_id, action }),
        Err(reason) => Event::PromptRejected(PromptRejected {
            prompt_id,
            reason: PromptRejection::Queue(RejectedQueueChange {
                action,
                reason: reason.into(),
            }),
        }),
    }
}

fn update(
    queue: &mut PromptQueue,
    id: PromptId,
    record: QueueRecord,
    change_is_hold: bool,
) -> Result<(), &'static str> {
    if queue.consumed.contains(&id) {
        return Err("提示已领取");
    }
    let pending = queue
        .pending
        .iter_mut()
        .enumerate()
        .find(|(_, entry)| entry.input.prompt.id == id);
    match record {
        QueueRecord::Push(input) => {
            if pending.is_some() {
                return Err("重复提交");
            }
            queue.pending.push(Pending {
                latest: input.prompt.created_at,
                input,
                held: false,
            });
        }
        QueueRecord::Replace(input) => {
            let (_, entry) = pending.ok_or("提示不存在")?;
            let previous = &entry.input.prompt;
            if previous.source != input.prompt.source || previous.trust != input.prompt.trust {
                return Err("不能变更提示来源或信任级别");
            }
            if input.prompt.created_at <= entry.latest {
                return Err("变更已过期");
            }
            *entry = Pending {
                latest: input.prompt.created_at,
                input,
                held: false,
            };
        }
        QueueRecord::Preempt(id) => {
            let (_, entry) = pending.ok_or("提示不存在")?;
            if entry.held {
                return Err("提示已暂挂");
            }
            queue.priority = Some(id);
        }
        QueueRecord::Remove(change) => {
            let (index, entry) = pending.ok_or("提示不存在")?;
            if change.at <= entry.latest {
                return Err("变更已过期");
            }
            if queue.priority == Some(id) {
                queue.priority = None;
            }
            queue.pending.remove(index);
        }
        QueueRecord::Hold(ref change) | QueueRecord::Unhold(ref change) => {
            let (_, entry) = pending.ok_or("提示不存在")?;
            if change.at <= entry.latest {
                return Err("变更已过期");
            }
            entry.latest = change.at;
            entry.held = change_is_hold;
            if entry.held && queue.priority == Some(id) {
                queue.priority = None;
            }
        }
    }
    Ok(())
}

/// 抢占项优先，其余插话按到达顺序进入这一轮。续跑时后续任务继续留队。
pub(crate) async fn deliver(
    agent: &mut AgentLoop<'_, '_>,
    continuing: bool,
) -> Result<Admission, LoopError> {
    let mut accepted = false;
    loop {
        let queue = &mut agent.state.prompts;
        let priority = queue.priority.take();
        let next = priority
            .and_then(|id| {
                queue
                    .pending
                    .iter()
                    .position(|entry| entry.input.prompt.id == id)
            })
            .or_else(|| {
                queue.pending.iter().position(|entry| {
                    !entry.held && entry.input.prompt.delivery == Delivery::Steering
                })
            });
        let Some(index) = next else { break };
        let prompt = claim(queue, index);
        match submit(agent, prompt).await? {
            Admission::Accepted if priority.is_some() => return Ok(Admission::Accepted),
            Admission::Accepted => accepted = true,
            Admission::Blocked => continue,
            Admission::Abort(reason) => return Ok(Admission::Abort(reason)),
        }
    }
    while !continuing && !accepted {
        let queue = &mut agent.state.prompts;
        let Some(index) = queue.pending.iter().position(|entry| !entry.held) else {
            break;
        };
        let count = match queue.pending.get(index).map(|entry| entry.input.follow_up) {
            Some(FollowUpMode::Single) => 1,
            Some(FollowUpMode::Merge) => queue
                .pending
                .iter()
                .skip(index)
                .take_while(|entry| !entry.held && entry.input.follow_up == FollowUpMode::Merge)
                .count(),
            None => break,
        };
        for _ in 0..count {
            let prompt = claim(&mut agent.state.prompts, index);
            match submit(agent, prompt).await? {
                Admission::Accepted => accepted = true,
                Admission::Blocked => continue,
                Admission::Abort(reason) => return Ok(Admission::Abort(reason)),
            }
        }
    }
    Ok(if accepted {
        Admission::Accepted
    } else {
        Admission::Blocked
    })
}

fn claim(queue: &mut PromptQueue, index: usize) -> Prompt {
    let prompt = queue.pending.remove(index).input.prompt;
    queue.consumed.insert(prompt.id);
    prompt
}

pub(crate) enum Admission {
    Accepted,
    Blocked,
    Abort(String),
}

async fn submit(agent: &mut AgentLoop<'_, '_>, prompt: Prompt) -> Result<Admission, LoopError> {
    let index = agent.state.next_turn;
    let action = match prompt.source {
        PromptSource::User if !prompt.content.is_empty() => {
            agent
                .hooks
                .on_prompt_submit(PromptSubmitParams {
                    session_id: agent.session_id,
                    turn: Some(index),
                    prompt: &prompt,
                    context: &agent.state.context,
                })
                .await
        }
        PromptSource::User | PromptSource::SystemInjection => PromptSubmitAction::Proceed,
    };
    let injections = match action {
        PromptSubmitAction::Proceed if prompt.content.is_empty() => {
            return reject(agent, prompt.id, PromptRejection::EmptyContent).await;
        }
        PromptSubmitAction::Block(reason) => {
            return reject(agent, prompt.id, PromptRejection::Blocked(reason)).await;
        }
        PromptSubmitAction::Abort(reason) => {
            return reject(agent, prompt.id, PromptRejection::Aborted(reason)).await;
        }
        PromptSubmitAction::Proceed => Vec::new(),
        PromptSubmitAction::Inject(items) => items,
    };
    append(
        &mut agent.state.context,
        agent.observation,
        index,
        UserItem::from_prompt(prompt),
        None,
    )
    .await?;
    if !injections.is_empty() {
        handle(agent, ContextHookAction::Inject(injections)).await?;
    }
    Ok(Admission::Accepted)
}

async fn reject(
    agent: &mut AgentLoop<'_, '_>,
    prompt_id: PromptId,
    reason: PromptRejection,
) -> Result<Admission, LoopError> {
    let outcome = match &reason {
        PromptRejection::Aborted(message) => Admission::Abort(message.clone()),
        PromptRejection::Blocked(_) | PromptRejection::EmptyContent | PromptRejection::Queue(_) => {
            Admission::Blocked
        }
    };
    emit_observation(
        agent.observation,
        Event::PromptRejected(PromptRejected { prompt_id, reason }),
    )
    .await?;
    Ok(outcome)
}
