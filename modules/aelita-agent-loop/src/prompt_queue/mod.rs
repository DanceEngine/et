use std::collections::HashSet;

use aelita_types::id::{PromptId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// 写入 `PromptQueue` 的单条仅追加队列操作记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum QueueRecord {
    /// 新增一条 Prompt。
    Push {
        /// 待入队的 Prompt。
        prompt: Prompt,
        /// `Delivery::FollowUp` 时的领取方式。
        follow_up: FollowUpMode,
    },
    /// 以同 `id` 的新 Prompt 取代尚未被消费的原 Prompt，并解除冻结。
    Replace {
        /// 替换后的 Prompt（`source` 与 `trust` 必须与原值一致）。
        prompt: Prompt,
        /// `Delivery::FollowUp` 时的领取方式。
        follow_up: FollowUpMode,
    },
    /// 删除尚未被消费的指定 `id` Prompt。
    Remove {
        /// 目标 Prompt 标识。
        id: PromptId,
        /// 操作产生时间戳。
        at: Timestamp,
    },
    /// 原地冻结指定 `id` Prompt（编辑态防误发）。
    Hold {
        /// 目标 Prompt 标识。
        id: PromptId,
        /// 操作产生时间戳。
        at: Timestamp,
    },
    /// 解除指定 `id` Prompt 的冻结状态。
    Unhold {
        /// 目标 Prompt 标识。
        id: PromptId,
        /// 操作产生时间戳。
        at: Timestamp,
    },
}

/// [`QueueRecord`] 操作类型判别枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueRecordKind {
    Push,
    Replace,
    Remove,
    Hold,
    Unhold,
}

/// `FollowUp` 条目在当前任务收敛后的领取方式。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUpMode {
    /// 单独作为一个任务领取。
    #[default]
    Single,
    /// 与相邻未冻结的 `Merge` FollowUp 合并领取。
    Merge,
}

/// `PromptQueue` 读端内存缓冲 `pending` 中保存的单条未消费 Prompt。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPrompt {
    /// 当前生效的 Prompt。
    pub prompt: Prompt,
    /// FollowUp 领取方式。
    pub follow_up: FollowUpMode,
    /// 是否处于冻结状态。
    pub held: bool,
    /// 已应用的最新记录时间戳。
    pub latest: Timestamp,
}

/// 归约算法 `S` 丢弃队列记录的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    /// 目标 `id` 已被先前 Turn 消费。
    AlreadyConsumed,
    /// 目标 `id` 已存在于 `pending` 缓冲中。
    DuplicatePush,
    /// 记录的时间戳不比已应用的最新记录更新。
    Stale,
    /// 目标 `id` 既未消费也不在 `pending` 中。
    UnknownId,
    /// `Replace` 的 `source` 或 `trust` 与原值不一致。
    IdentityChanged,
}

/// 归约算法 `S` 丢弃单条队列记录的诊断条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueRecordDropped {
    /// 被丢弃记录的目标 Prompt 标识。
    pub id: PromptId,
    /// 被丢弃记录的操作类型。
    pub record: QueueRecordKind,
    /// 丢弃原因。
    pub reason: DropReason,
}

/// `PromptQueue` 多写端句柄（可克隆，只追加 [`QueueRecord`]，写入不阻塞）。
pub type PromptQueueSender = mpsc::UnboundedSender<QueueRecord>;

/// `PromptQueue` 读取端句柄。
pub type PromptQueueReceiver = mpsc::UnboundedReceiver<QueueRecord>;

/// 创建一对全新的 `(PromptQueueSender, PromptQueueReceiver)`。
#[must_use]
pub fn prompt_queue() -> (PromptQueueSender, PromptQueueReceiver) {
    mpsc::unbounded_channel()
}

/// `PromptQueue` 读端内存缓冲与已消费去重集合。
#[derive(Debug, Default)]
pub struct PromptPendingQueue {
    /// 未消费的有序缓冲列表（含冻结条目）。
    pub pending: Vec<PendingPrompt>,
    /// 已被先前 Turn 消费的 `PromptId` 集合。
    pub consumed: HashSet<PromptId>,
}

/// 非阻塞排空通道内全部已到达记录，按归约算法 `S` 应用到 `queue`，返回被丢弃记录列表。
pub fn drain_and_reduce(
    rx: &mut PromptQueueReceiver,
    queue: &mut PromptPendingQueue,
) -> Vec<QueueRecordDropped> {
    let mut drops = Vec::new();
    while let Ok(record) = rx.try_recv() {
        if let Some(drop_item) = apply_record(queue, record) {
            drops.push(drop_item);
        }
    }
    drops
}

/// 异步等待至少一条记录到达，并合并排空当前已到达的同批记录后执行归约算法 `S`。
///
/// 通道关闭且无剩余缓冲记录时返回 `None`。
pub async fn recv_and_reduce(
    rx: &mut PromptQueueReceiver,
    queue: &mut PromptPendingQueue,
) -> Option<Vec<QueueRecordDropped>> {
    let first = rx.recv().await?;
    let mut drops = Vec::new();
    if let Some(drop_item) = apply_record(queue, first) {
        drops.push(drop_item);
    }
    drops.extend(drain_and_reduce(rx, queue));
    Some(drops)
}

/// 按归约算法 `S` 将单条 [`QueueRecord`] 应用到 `queue`，被丢弃时返回 [`QueueRecordDropped`]。
#[must_use]
pub fn apply_record(
    queue: &mut PromptPendingQueue,
    record: QueueRecord,
) -> Option<QueueRecordDropped> {
    match record {
        QueueRecord::Push { prompt, follow_up } => {
            let id = prompt.id;
            if queue.consumed.contains(&id) {
                return dropped(id, QueueRecordKind::Push, DropReason::AlreadyConsumed);
            }
            if queue.pending.iter().any(|entry| entry.prompt.id == id) {
                return dropped(id, QueueRecordKind::Push, DropReason::DuplicatePush);
            }
            let latest = prompt.created_at;
            queue.pending.push(PendingPrompt {
                prompt,
                follow_up,
                held: false,
                latest,
            });
            None
        }
        QueueRecord::Replace { prompt, follow_up } => {
            let id = prompt.id;
            if queue.consumed.contains(&id) {
                return dropped(id, QueueRecordKind::Replace, DropReason::AlreadyConsumed);
            }
            let Some(entry) = queue.pending.iter_mut().find(|entry| entry.prompt.id == id) else {
                return dropped(id, QueueRecordKind::Replace, DropReason::UnknownId);
            };
            if prompt.source != entry.prompt.source || prompt.trust != entry.prompt.trust {
                return dropped(id, QueueRecordKind::Replace, DropReason::IdentityChanged);
            }
            let candidate = prompt.created_at;
            if candidate <= entry.latest {
                return dropped(id, QueueRecordKind::Replace, DropReason::Stale);
            }
            entry.prompt = prompt;
            entry.follow_up = follow_up;
            entry.held = false;
            entry.latest = candidate;
            None
        }
        QueueRecord::Remove { id, at } => apply_remove(queue, id, at),
        QueueRecord::Hold { id, at } => {
            apply_hold_state(queue, id, at, true, QueueRecordKind::Hold)
        }
        QueueRecord::Unhold { id, at } => {
            apply_hold_state(queue, id, at, false, QueueRecordKind::Unhold)
        }
    }
}

/// 按 FIFO 顺序领取全部未冻结的 `Delivery::Steering` 条目，并写入 `queue.consumed`。
#[must_use]
pub fn claim_steering(queue: &mut PromptPendingQueue) -> Vec<Prompt> {
    let mut claimed = Vec::new();
    for entry in queue
        .pending
        .extract_if(.., |entry| entry.prompt.delivery == Delivery::Steering && !entry.held)
    {
        queue.consumed.insert(entry.prompt.id);
        claimed.push(entry.prompt);
    }
    claimed
}

/// 领取下一批未冻结的 `Delivery::FollowUp` 条目，并写入 `queue.consumed`。
///
/// 首个未冻结项为 `Single` 时仅领取该项；为 `Merge` 时合并紧邻的后续未冻结 `Merge` `FollowUp` 项。
#[must_use]
pub fn claim_follow_up(queue: &mut PromptPendingQueue) -> Vec<Prompt> {
    let Some(start) = queue
        .pending
        .iter()
        .position(|entry| entry.prompt.delivery == Delivery::FollowUp && !entry.held)
    else {
        return Vec::new();
    };
    let Some(first) = queue.pending.get(start) else {
        return Vec::new();
    };
    let end = match first.follow_up {
        FollowUpMode::Single => start + 1,
        FollowUpMode::Merge => {
            let extra = queue.pending.get(start + 1..).map_or(0, |tail| {
                tail.iter()
                    .take_while(|entry| {
                        entry.prompt.delivery == Delivery::FollowUp
                            && !entry.held
                            && entry.follow_up == FollowUpMode::Merge
                    })
                    .count()
            });
            start + 1 + extra
        }
    };
    let mut claimed = Vec::with_capacity(end - start);
    for entry in queue.pending.drain(start..end) {
        queue.consumed.insert(entry.prompt.id);
        claimed.push(entry.prompt);
    }
    claimed
}

/// 按目标 `id` 优先领取单条未冻结 Prompt（强行抢占），其余队列项保持原序。
#[must_use]
pub fn claim_by_id(queue: &mut PromptPendingQueue, id: PromptId) -> Option<Prompt> {
    let idx = queue
        .pending
        .iter()
        .position(|entry| entry.prompt.id == id && !entry.held)?;
    let entry = queue.pending.remove(idx);
    queue.consumed.insert(entry.prompt.id);
    Some(entry.prompt)
}

/// 归约 `QueueRecord::Remove`：拒绝已消费、未知或陈旧时间戳记录，否则从 `pending` 移除。
fn apply_remove(
    queue: &mut PromptPendingQueue,
    id: PromptId,
    at: Timestamp,
) -> Option<QueueRecordDropped> {
    if queue.consumed.contains(&id) {
        return dropped(id, QueueRecordKind::Remove, DropReason::AlreadyConsumed);
    }
    let Some(idx) = queue.pending.iter().position(|entry| entry.prompt.id == id) else {
        return dropped(id, QueueRecordKind::Remove, DropReason::UnknownId);
    };
    if let Some(entry) = queue.pending.get(idx)
        && at <= entry.latest
    {
        return dropped(id, QueueRecordKind::Remove, DropReason::Stale);
    }
    queue.pending.remove(idx);
    None
}

/// 归约 `QueueRecord::Hold` 与 `Unhold`：按 `at` 偏序防乱序后更新冻结位。
fn apply_hold_state(
    queue: &mut PromptPendingQueue,
    id: PromptId,
    at: Timestamp,
    held: bool,
    record_kind: QueueRecordKind,
) -> Option<QueueRecordDropped> {
    if queue.consumed.contains(&id) {
        return dropped(id, record_kind, DropReason::AlreadyConsumed);
    }
    let Some(entry) = queue.pending.iter_mut().find(|entry| entry.prompt.id == id) else {
        return dropped(id, record_kind, DropReason::UnknownId);
    };
    if at <= entry.latest {
        return dropped(id, record_kind, DropReason::Stale);
    }
    entry.held = held;
    entry.latest = at;
    None
}

/// 构造一条丢弃诊断记录 `QueueRecordDropped`。
const fn dropped(
    id: PromptId,
    record: QueueRecordKind,
    reason: DropReason,
) -> Option<QueueRecordDropped> {
    Some(QueueRecordDropped { id, record, reason })
}
