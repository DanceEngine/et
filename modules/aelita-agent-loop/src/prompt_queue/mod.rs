//! 无界多写单读 Prompt 通道与确定性读端归约队列。

use aelita_types::{
    id::{PromptId, Timestamp},
    prompt::{Delivery, Prompt},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueRecordKind {
    Push,
    Replace,
    Remove,
    Hold,
    Unhold,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpMode {
    #[default]
    Single,
    Merge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QueueRecord {
    Push {
        prompt: Prompt,
        follow_up: FollowUpMode,
    },
    Replace {
        prompt: Prompt,
        follow_up: FollowUpMode,
    },
    Remove {
        id: PromptId,
        at: Timestamp,
    },
    Hold {
        id: PromptId,
        at: Timestamp,
    },
    Unhold {
        id: PromptId,
        at: Timestamp,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPrompt {
    pub prompt: Prompt,
    pub follow_up: FollowUpMode,
    pub held: bool,
    pub latest: Timestamp,
}

#[derive(Debug, Default)]
pub struct PromptPendingQueue {
    pub pending: Vec<PendingPrompt>,
    pub consumed: HashSet<PromptId>,
}

pub type PromptQueueSender = mpsc::UnboundedSender<QueueRecord>;
pub type PromptQueueReceiver = mpsc::UnboundedReceiver<QueueRecord>;

#[must_use]
pub fn prompt_queue() -> (PromptQueueSender, PromptQueueReceiver) {
    mpsc::unbounded_channel()
}

/// 排空通道并按确定性规则归约到 `queue`（零诊断分配），返回处理的记录条数。
pub fn drain_and_reduce(rx: &mut PromptQueueReceiver, queue: &mut PromptPendingQueue) -> usize {
    let mut count = 0_usize;
    while let Ok(rec) = rx.try_recv() {
        count += 1;
        let (id, at) = match &rec {
            QueueRecord::Push { prompt, .. } | QueueRecord::Replace { prompt, .. } => {
                (prompt.id, prompt.created_at)
            }
            QueueRecord::Remove { id, at }
            | QueueRecord::Hold { id, at }
            | QueueRecord::Unhold { id, at } => (*id, *at),
        };
        if queue.consumed.contains(&id) {
            continue;
        }
        if let QueueRecord::Push { prompt, follow_up } = rec {
            if !queue.pending.iter().any(|e| e.prompt.id == id) {
                queue.pending.push(PendingPrompt {
                    prompt,
                    follow_up,
                    held: false,
                    latest: at,
                });
            }
            continue;
        }
        if let Some(idx) = queue.pending.iter().rposition(|e| e.prompt.id == id)
            && let Some(entry) = queue.pending.get_mut(idx)
            && at > entry.latest
        {
            match rec {
                QueueRecord::Replace { prompt, follow_up }
                    if prompt.source == entry.prompt.source
                        && prompt.trust == entry.prompt.trust =>
                {
                    *entry = PendingPrompt {
                        prompt,
                        follow_up,
                        held: false,
                        latest: at,
                    };
                }
                QueueRecord::Hold { .. } | QueueRecord::Unhold { .. } => {
                    (entry.held, entry.latest) = (matches!(rec, QueueRecord::Hold { .. }), at);
                }
                QueueRecord::Remove { .. } => {
                    let _removed = queue.pending.remove(idx);
                }
                _ => {}
            }
        }
    }
    count
}

fn take_prompt(consumed: &mut HashSet<PromptId>, entry: PendingPrompt) -> Prompt {
    consumed.insert(entry.prompt.id);
    entry.prompt
}

/// 按优先级领取待处理 Prompt：抢占目标 `id` → 全部未冻结 `Steering` → 可选 `FollowUp`（单条或相邻 `Merge`）。
pub(crate) fn claim_prompts(
    q: &mut PromptPendingQueue,
    preempt: Option<PromptId>,
    follow_up: bool,
) -> Vec<Prompt> {
    if let Some(id) = preempt
        && let Some(idx) = q.pending.iter().rposition(|e| !e.held && e.prompt.id == id)
    {
        let entry = q.pending.remove(idx);
        return vec![take_prompt(&mut q.consumed, entry)];
    }
    let (pending, consumed) = (&mut q.pending, &mut q.consumed);
    let steering: Vec<_> = pending
        .extract_if(.., |e| !e.held && e.prompt.delivery == Delivery::Steering)
        .map(|e| take_prompt(consumed, e))
        .collect();
    if !steering.is_empty() || !follow_up {
        return steering;
    }
    let Some(start) = pending.iter().position(|e| !e.held) else {
        return Vec::new();
    };
    let run = pending
        .iter()
        .skip(start)
        .take_while(|e| !e.held && e.follow_up == FollowUpMode::Merge)
        .count();
    pending
        .drain(start..start + run.max(1))
        .map(|e| take_prompt(consumed, e))
        .collect()
}
