//! `SamplerActor` 内部固定容量环形缓冲队列（单线程独占，无锁）。

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::request::SamplerRequest;
use crate::types::{QueueCapacity, RequestId};

/// 环形缓冲队列满时的溢出策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    /// 队满时立即拒收新请求，经新请求 `response_tx` 返回 `TransportError::QueueFull`（默认）。
    #[default]
    RejectNewest,
    /// 队满时淘汰队头最旧排队请求（通知其 `TransportError::EvictedFromQueue`）后写入新请求。
    EvictOldest,
}

/// 驻留在环形缓冲队列中的待派发请求条目。
#[derive(Debug)]
pub struct QueuedRequest {
    /// 原始采样请求（含已序列化 `Bytes` 与流式响应 `Sender`）。
    pub request: SamplerRequest,
    /// 进入环形缓冲队列的单调时间戳（用于计算 `queue_wait_ms`）。
    pub enqueued_at: Instant,
}

/// 向 [`RequestRingBuffer`] 写入请求时的结果分类。
#[derive(Debug)]
pub enum PushOutcome {
    /// 队列未满，已成功写入队尾。
    Enqueued,
    /// 队列已满且策略为 [`OverflowPolicy::EvictOldest`]：淘汰队头后写入新请求。
    EvictedAndEnqueued {
        /// 被覆盖淘汰的最旧排队请求（调用方应通知其 `EvictedFromQueue`）。
        evicted: QueuedRequest,
    },
    /// 队列已满且策略为 [`OverflowPolicy::RejectNewest`]：原样退回新请求。
    Rejected {
        /// 未能入队的新请求（调用方应通知其 `QueueFull`）。
        rejected: QueuedRequest,
    },
}

/// 固定容量连续槽位环形缓冲队列，初始化后不发生动态扩容。
#[derive(Debug)]
pub struct RequestRingBuffer {
    slots: Box<[Option<QueuedRequest>]>,
    head: usize,
    len: usize,
    capacity: QueueCapacity,
    overflow_policy: OverflowPolicy,
}

impl RequestRingBuffer {
    /// 按指定固定容量与溢出策略初始化空环形队列。
    #[must_use]
    pub fn new(capacity: QueueCapacity, overflow_policy: OverflowPolicy) -> Self {
        let cap = capacity.into_inner();
        let mut vec = Vec::with_capacity(cap);
        vec.resize_with(cap, || None);
        Self {
            slots: vec.into_boxed_slice(),
            head: 0,
            len: 0,
            capacity,
            overflow_policy,
        }
    }

    /// 返回当前排队请求数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 队列是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 队列是否已达固定容量上限。
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.len == self.slots.len()
    }

    /// 返回固定容量强类型值。
    #[must_use]
    pub fn capacity(&self) -> QueueCapacity {
        self.capacity
    }

    /// 返回溢出策略。
    #[must_use]
    pub fn overflow_policy(&self) -> OverflowPolicy {
        self.overflow_policy
    }

    /// 将新请求写入环形队列；队满时按 [`OverflowPolicy`] 决定拒收或覆盖最旧条目。
    pub fn push(&mut self, item: QueuedRequest) -> PushOutcome {
        let cap = self.slots.len();
        if cap == 0 {
            return PushOutcome::Rejected { rejected: item };
        }

        if self.len < cap {
            let tail = (self.head + self.len) % cap;
            if let Some(slot) = self.slots.get_mut(tail) {
                *slot = Some(item);
                self.len += 1;
                return PushOutcome::Enqueued;
            }
            return PushOutcome::Rejected { rejected: item };
        }

        match self.overflow_policy {
            OverflowPolicy::RejectNewest => PushOutcome::Rejected { rejected: item },
            OverflowPolicy::EvictOldest => {
                let evicted = self.slots.get_mut(self.head).and_then(Option::take);
                if let Some(slot) = self.slots.get_mut(self.head) {
                    *slot = Some(item);
                }
                self.head = (self.head + 1) % cap;
                match evicted {
                    Some(evicted) => PushOutcome::EvictedAndEnqueued { evicted },
                    None => PushOutcome::Enqueued,
                }
            }
        }
    }

    /// 从队头按 FIFO 顺序弹出最早入队的请求。
    pub fn pop_front(&mut self) -> Option<QueuedRequest> {
        let cap = self.slots.len();
        if self.len == 0 || cap == 0 {
            return None;
        }
        let item = self.slots.get_mut(self.head).and_then(Option::take);
        self.head = (self.head + 1) % cap;
        self.len -= 1;
        if self.len == 0 {
            self.head = 0;
        }
        item
    }

    /// 按 `request_id` 从排队区摘除并保持其余条目的 FIFO 相对顺序。
    pub fn cancel_by_id(&mut self, request_id: RequestId) -> Option<QueuedRequest> {
        let cap = self.slots.len();
        if self.len == 0 || cap == 0 {
            return None;
        }

        let mut matched_offset: Option<usize> = None;
        for offset in 0..self.len {
            let idx = (self.head + offset) % cap;
            if let Some(Some(entry)) = self.slots.get(idx)
                && entry.request.request_id == request_id
            {
                matched_offset = Some(offset);
                break;
            }
        }

        let offset = matched_offset?;
        if offset == 0 {
            return self.pop_front();
        }

        let target_idx = (self.head + offset) % cap;
        let removed = self.slots.get_mut(target_idx).and_then(Option::take);

        for pos in offset..(self.len - 1) {
            let dst = (self.head + pos) % cap;
            let src = (self.head + pos + 1) % cap;
            let shifted = self.slots.get_mut(src).and_then(Option::take);
            if let Some(slot) = self.slots.get_mut(dst) {
                *slot = shifted;
            }
        }

        self.len -= 1;
        if self.len == 0 {
            self.head = 0;
        }
        removed
    }

    /// 按 FIFO 顺序排空全部排队请求（用于 Actor 优雅停机）。
    pub fn drain_all(&mut self) -> Vec<QueuedRequest> {
        let mut drained = Vec::with_capacity(self.len);
        while let Some(item) = self.pop_front() {
            drained.push(item);
        }
        drained
    }
}
