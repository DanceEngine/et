use aelita_types::{
    id::{PromptId, Timestamp},
    prompt::{Delivery, Prompt},
};
use ahash::AHashMap;
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::HashSet};
use tokio::sync::mpsc;

const INDEX_THRESHOLD: usize = 32;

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
pub struct PendingPrompt {
    pub prompt: Prompt,
    pub follow_up: FollowUpMode,
    pub held: bool,
    pub latest: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropReason {
    AlreadyConsumed,
    DuplicatePush,
    Stale,
    UnknownId,
    IdentityChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueRecordDropped {
    pub id: PromptId,
    pub record: QueueRecordKind,
    pub reason: DropReason,
}

pub type PromptQueueSender = mpsc::UnboundedSender<QueueRecord>;
pub type PromptQueueReceiver = mpsc::UnboundedReceiver<QueueRecord>;

#[must_use]
pub fn prompt_queue() -> (PromptQueueSender, PromptQueueReceiver) {
    mpsc::unbounded_channel()
}

#[derive(Debug, Default)]
pub struct PromptPendingQueue {
    pub pending: Vec<PendingPrompt>,
    pub consumed: HashSet<PromptId>,
}

#[derive(Default)]
struct PendingIndexCache {
    ptr: usize,
    len: usize,
    first: Option<PromptId>,
    mid: Option<PromptId>,
    last: Option<PromptId>,
    map: AHashMap<PromptId, usize>,
}

impl PendingIndexCache {
    #[inline]
    fn stamp(&mut self, pending: &[PendingPrompt]) {
        self.ptr = pending.as_ptr() as usize;
        self.len = pending.len();
        self.first = pending.first().map(|e| e.prompt.id);
        self.mid = pending.get(pending.len() / 2).map(|e| e.prompt.id);
        self.last = pending.last().map(|e| e.prompt.id);
    }

    #[inline]
    fn matches(&self, pending: &[PendingPrompt]) -> bool {
        self.ptr == pending.as_ptr() as usize
            && self.len == pending.len()
            && self.first == pending.first().map(|e| e.prompt.id)
            && self.mid == pending.get(pending.len() / 2).map(|e| e.prompt.id)
            && self.last == pending.last().map(|e| e.prompt.id)
    }

    fn clear(&mut self) {
        self.ptr = 0;
        self.len = 0;
        self.first = None;
        self.mid = None;
        self.last = None;
        self.map.clear();
    }

    fn rebuild(&mut self, pending: &[PendingPrompt]) {
        self.map.clear();
        if self.map.capacity() < pending.len() {
            let need = pending.len().saturating_sub(self.map.capacity());
            self.map.reserve(need);
        }
        for (idx, e) in pending.iter().enumerate() {
            let _prev = self.map.insert(e.prompt.id, idx);
        }
        self.stamp(pending);
    }

    fn sync(&mut self, pending: &[PendingPrompt]) {
        if !self.matches(pending) {
            self.rebuild(pending);
        }
    }
}

thread_local! {
    static PENDING_INDEX: RefCell<PendingIndexCache> = RefCell::new(PendingIndexCache::default());
}

fn find_index(pending: &[PendingPrompt], id: PromptId) -> Option<usize> {
    if pending.len() <= INDEX_THRESHOLD {
        return pending.iter().rposition(|e| e.prompt.id == id);
    }
    PENDING_INDEX.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(pending);
        if let Some(&idx) = cache.map.get(&id) {
            if pending.get(idx).is_some_and(|e| e.prompt.id == id) {
                return Some(idx);
            }
            cache.rebuild(pending);
            return cache.map.get(&id).copied();
        }
        None
    })
}

fn push_entry(pending: &mut Vec<PendingPrompt>, entry: PendingPrompt) -> bool {
    let id = entry.prompt.id;
    if pending.len() <= INDEX_THRESHOLD {
        if pending.iter().any(|e| e.prompt.id == id) {
            return false;
        }
        pending.push(entry);
        return true;
    }
    PENDING_INDEX.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(pending);
        if cache.map.contains_key(&id) {
            return false;
        }
        let idx = pending.len();
        pending.push(entry);
        let _prev = cache.map.insert(id, idx);
        cache.stamp(pending);
        true
    })
}

fn remove_entry(pending: &mut Vec<PendingPrompt>, idx: usize) -> Option<PendingPrompt> {
    let (was_indexed, is_last) = (pending.len() > INDEX_THRESHOLD, idx + 1 == pending.len());
    let removed = if is_last {
        pending.pop()?
    } else if idx < pending.len() {
        pending.remove(idx)
    } else {
        return None;
    };
    if was_indexed {
        PENDING_INDEX.with(|cell| {
            let mut cache = cell.borrow_mut();
            if pending.len() <= INDEX_THRESHOLD {
                cache.clear();
            } else if cache.map.remove(&removed.prompt.id).is_some() {
                if !is_last && let Some(shifted) = pending.get(idx..) {
                    for (off, e) in shifted.iter().enumerate() {
                        let _prev = cache.map.insert(e.prompt.id, idx + off);
                    }
                }
                cache.stamp(pending);
            }
        });
    }
    Some(removed)
}

fn invalidate_cache(prev_ptr: usize) {
    PENDING_INDEX.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.ptr == prev_ptr {
            cache.clear();
        }
    });
}

pub fn drain_and_reduce(
    rx: &mut PromptQueueReceiver,
    queue: &mut PromptPendingQueue,
) -> Vec<QueueRecordDropped> {
    let mut drops = Vec::new();
    while let Ok(record) = rx.try_recv() {
        if let Some(d) = apply_record(queue, record) {
            drops.push(d);
        }
    }
    drops
}

pub async fn recv_and_reduce(
    rx: &mut PromptQueueReceiver,
    queue: &mut PromptPendingQueue,
) -> Option<Vec<QueueRecordDropped>> {
    let first = rx.recv().await?;
    let mut drops = Vec::new();
    if let Some(d) = apply_record(queue, first) {
        drops.push(d);
    }
    drops.extend(drain_and_reduce(rx, queue));
    Some(drops)
}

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
            let latest = prompt.created_at;
            if !push_entry(
                &mut queue.pending,
                PendingPrompt {
                    prompt,
                    follow_up,
                    held: false,
                    latest,
                },
            ) {
                return dropped(id, QueueRecordKind::Push, DropReason::DuplicatePush);
            }
            None
        }
        QueueRecord::Replace { prompt, follow_up } => {
            let id = prompt.id;
            if queue.consumed.contains(&id) {
                return dropped(id, QueueRecordKind::Replace, DropReason::AlreadyConsumed);
            }
            let Some(entry) = find_index(&queue.pending, id).and_then(|i| queue.pending.get_mut(i))
            else {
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
        QueueRecord::Remove { id, at } => {
            if queue.consumed.contains(&id) {
                return dropped(id, QueueRecordKind::Remove, DropReason::AlreadyConsumed);
            }
            let Some(idx) = find_index(&queue.pending, id) else {
                return dropped(id, QueueRecordKind::Remove, DropReason::UnknownId);
            };
            if queue.pending.get(idx).is_some_and(|e| at <= e.latest) {
                return dropped(id, QueueRecordKind::Remove, DropReason::Stale);
            }
            let _removed = remove_entry(&mut queue.pending, idx);
            None
        }
        QueueRecord::Hold { id, at } => apply_hold(queue, id, at, true, QueueRecordKind::Hold),
        QueueRecord::Unhold { id, at } => apply_hold(queue, id, at, false, QueueRecordKind::Unhold),
    }
}

#[must_use]
pub fn claim_steering(queue: &mut PromptPendingQueue) -> Vec<Prompt> {
    let (prev_ptr, was_indexed) = (
        queue.pending.as_ptr() as usize,
        queue.pending.len() > INDEX_THRESHOLD,
    );
    let mut claimed = Vec::new();
    for e in queue
        .pending
        .extract_if(.., |e| e.prompt.delivery == Delivery::Steering && !e.held)
    {
        queue.consumed.insert(e.prompt.id);
        claimed.push(e.prompt);
    }
    if was_indexed && !claimed.is_empty() {
        invalidate_cache(prev_ptr);
    }
    claimed
}

#[must_use]
pub fn claim_follow_up(queue: &mut PromptPendingQueue) -> Vec<Prompt> {
    let Some(start) = queue
        .pending
        .iter()
        .position(|e| e.prompt.delivery == Delivery::FollowUp && !e.held)
    else {
        return Vec::new();
    };
    let Some(first) = queue.pending.get(start) else {
        return Vec::new();
    };
    let end = match first.follow_up {
        FollowUpMode::Single => start + 1,
        FollowUpMode::Merge => {
            start
                + 1
                + queue.pending.get(start + 1..).map_or(0, |tail| {
                    tail.iter()
                        .take_while(|e| {
                            e.prompt.delivery == Delivery::FollowUp
                                && !e.held
                                && e.follow_up == FollowUpMode::Merge
                        })
                        .count()
                })
        }
    };
    let (prev_ptr, was_indexed) = (
        queue.pending.as_ptr() as usize,
        queue.pending.len() > INDEX_THRESHOLD,
    );
    let mut claimed = Vec::with_capacity(end - start);
    for e in queue.pending.drain(start..end) {
        queue.consumed.insert(e.prompt.id);
        claimed.push(e.prompt);
    }
    if was_indexed {
        invalidate_cache(prev_ptr);
    }
    claimed
}

#[must_use]
pub fn claim_by_id(queue: &mut PromptPendingQueue, id: PromptId) -> Option<Prompt> {
    let idx = find_index(&queue.pending, id)?;
    if queue.pending.get(idx)?.held {
        return None;
    }
    let entry = remove_entry(&mut queue.pending, idx)?;
    queue.consumed.insert(entry.prompt.id);
    Some(entry.prompt)
}

fn apply_hold(
    queue: &mut PromptPendingQueue,
    id: PromptId,
    at: Timestamp,
    held: bool,
    kind: QueueRecordKind,
) -> Option<QueueRecordDropped> {
    if queue.consumed.contains(&id) {
        return dropped(id, kind, DropReason::AlreadyConsumed);
    }
    let Some(entry) = find_index(&queue.pending, id).and_then(|i| queue.pending.get_mut(i)) else {
        return dropped(id, kind, DropReason::UnknownId);
    };
    if at <= entry.latest {
        return dropped(id, kind, DropReason::Stale);
    }
    entry.held = held;
    entry.latest = at;
    None
}

const fn dropped(
    id: PromptId,
    record: QueueRecordKind,
    reason: DropReason,
) -> Option<QueueRecordDropped> {
    Some(QueueRecordDropped { id, record, reason })
}
