//! `SamplerActor` 固定容量环形缓冲队列（单线程独占，无锁）。

use std::collections::VecDeque;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::request::SamplerRequest;
use crate::types::{QueueCapacity, RequestId};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    #[default]
    RejectNewest,
    EvictOldest,
}

#[derive(Debug)]
pub struct QueuedRequest {
    pub request: SamplerRequest,
    pub enqueued_at: Instant,
}

#[derive(Debug)]
pub enum PushOutcome {
    Enqueued,
    EvictedAndEnqueued { evicted: QueuedRequest },
    Rejected { rejected: QueuedRequest },
}

#[derive(Debug)]
pub struct RequestRingBuffer {
    queue: VecDeque<QueuedRequest>,
    capacity: QueueCapacity,
    overflow_policy: OverflowPolicy,
}

impl RequestRingBuffer {
    #[must_use]
    pub fn new(capacity: QueueCapacity, overflow_policy: OverflowPolicy) -> Self {
        Self {
            queue: VecDeque::with_capacity(capacity.into_inner()),
            capacity,
            overflow_policy,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.queue.len() >= self.capacity.into_inner()
    }
    #[must_use]
    pub fn capacity(&self) -> QueueCapacity {
        self.capacity
    }
    #[must_use]
    pub fn overflow_policy(&self) -> OverflowPolicy {
        self.overflow_policy
    }

    pub fn push(&mut self, item: QueuedRequest) -> PushOutcome {
        if self.queue.len() < self.capacity.into_inner() {
            self.queue.push_back(item);
            return PushOutcome::Enqueued;
        }
        match self.overflow_policy {
            OverflowPolicy::RejectNewest => PushOutcome::Rejected { rejected: item },
            OverflowPolicy::EvictOldest => {
                let evicted = self.queue.pop_front();
                self.queue.push_back(item);
                evicted.map_or(PushOutcome::Enqueued, |evicted| {
                    PushOutcome::EvictedAndEnqueued { evicted }
                })
            }
        }
    }

    pub fn pop_front(&mut self) -> Option<QueuedRequest> {
        self.queue.pop_front()
    }

    pub fn cancel_by_id(&mut self, request_id: RequestId) -> Option<QueuedRequest> {
        let pos = self
            .queue
            .iter()
            .position(|e| e.request.request_id == request_id)?;
        self.queue.remove(pos)
    }

    pub fn drain_all(&mut self) -> Vec<QueuedRequest> {
        let mut drained = Vec::with_capacity(self.queue.len());
        while let Some(item) = self.queue.pop_front() {
            drained.push(item);
        }
        drained
    }
}
