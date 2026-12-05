//! `SamplerActor` 单线程事件循环、Actor 邮箱通道（`SamplerMailAddr`）与环形缓冲排队调度器。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{Id as TaskId, JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// 优雅停机等待在途已取消任务投递终态的最大宽限时间。
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(2);

use crate::error::TransportError;
use crate::event::SamplerEvent;
use crate::request::SamplerRequest;
use crate::retry::RetryPolicy;
use crate::ring_buffer::{OverflowPolicy, PushOutcome, QueuedRequest, RequestRingBuffer};
use crate::task::{CompletedRequest, TaskContext, run_request_task};
use crate::transport::{
    OriginClaimStatus, PrewarmOutcome, PrewarmReport, TransportRegistry, run_prewarm_dial,
};
use crate::types::{
    ChannelCapacity, DurationMs, EndpointUrl, MaxConcurrency, QueueCapacity, RequestId,
};

/// `SamplerActor` 启动与运行期配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerActorConfig {
    /// Actor 外部邮箱 channel 容量（默认 64）。
    pub mailbox_capacity: ChannelCapacity,
    /// Actor 内部环形缓冲队列固定容量（默认 64）。
    pub ring_queue_capacity: QueueCapacity,
    /// 环形缓冲队列满时的溢出策略（默认 [`OverflowPolicy::RejectNewest`]）。
    pub overflow_policy: OverflowPolicy,
    /// 最大同时在途执行请求数（默认 8；设为 1 时退化为严格 FIFO 串行）。
    pub max_concurrency: MaxConcurrency,
    /// Actor 默认传输层重试策略。
    pub default_retry_policy: RetryPolicy,
    /// 是否使用进程级共享 HTTP 连接池（默认 `true`；测试可设为 `false` 隔离连接池）。
    pub shared_http_pool: bool,
}

impl Default for SamplerActorConfig {
    fn default() -> Self {
        Self {
            mailbox_capacity: ChannelCapacity::default(),
            ring_queue_capacity: QueueCapacity::default(),
            overflow_policy: OverflowPolicy::default(),
            max_concurrency: MaxConcurrency::default(),
            default_retry_policy: RetryPolicy::default(),
            shared_http_pool: true,
        }
    }
}

/// 发往 `SamplerActor` 邮箱的统一命令枚举（对齐 Actor 与 Mail 通信模型）。
#[derive(Debug)]
pub enum SamplerCommand {
    /// 提交一条已序列化模型请求，进入内部环形缓冲队列排队派发。
    Submit(Box<SamplerRequest>),
    /// 取消指定请求（若在环形队列中则立即出队通知 `Cancelled`，若在途则触发取消令牌）。
    Cancel {
        /// 目标请求 ID。
        request_id: RequestId,
    },
    /// 查询 Actor 当前排队数、在途数与容量快照。
    QueryStatus {
        /// 回执通道。
        reply: oneshot::Sender<SamplerStatus>,
    },
    /// 预热指定 `base_url` 对应的共享连接池 origin（无凭据探活）。
    Prewarm {
        /// 目标端点基础 URL。
        base_url: EndpointUrl,
        /// 可选预热结果回执通道。
        reply: Option<oneshot::Sender<PrewarmReport>>,
    },
    /// 主动触发优雅停机（排空环形队列并取消所有在途任务）。
    Shutdown,
}

/// `SamplerActor` 当前排队与并发状态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerStatus {
    /// 当前驻留在环形缓冲队列中的待派发请求数。
    pub queued: usize,
    /// 当前正在执行网络 I/O 的在途请求数。
    pub active: usize,
    /// 环形缓冲队列固定容量。
    pub ring_capacity: QueueCapacity,
    /// 允许的最大并发在途请求数。
    pub max_concurrency: MaxConcurrency,
}

/// 指向后台 [`SamplerActor`] 的可克隆邮寄地址（Actor 外部通信渠道）。
#[derive(Debug, Clone)]
pub struct SamplerMailAddr {
    tx: mpsc::Sender<SamplerCommand>,
}

impl SamplerMailAddr {
    /// 从已创建的命令发送端构造邮寄地址（便于外部组装自定义调度器或离线测试替身）。
    #[must_use]
    pub const fn from_sender(tx: mpsc::Sender<SamplerCommand>) -> Self {
        Self { tx }
    }

    /// 向 `SamplerActor` 邮箱异步投递一条 [`SamplerCommand`]。
    pub async fn send(&self, command: SamplerCommand) -> Result<(), TransportError> {
        self.tx.send(command).await.map_err(|err| {
            tracing::debug!(%err, "sampler actor mailbox closed");
            TransportError::ActorClosed
        })
    }

    /// 异步提交一条 [`SamplerRequest`] 并返回其 `RequestId`。
    pub async fn submit(&self, request: SamplerRequest) -> Result<RequestId, TransportError> {
        let request_id = request.request_id;
        self.send(SamplerCommand::Submit(Box::new(request))).await?;
        Ok(request_id)
    }

    /// 非阻塞提交一条 [`SamplerRequest`]；邮箱满时返回 `QueueFull`，关闭时返回 `ActorClosed`。
    pub fn try_submit(&self, request: SamplerRequest) -> Result<RequestId, TransportError> {
        let request_id = request.request_id;
        match self.tx.try_send(SamplerCommand::Submit(Box::new(request))) {
            Ok(()) => Ok(request_id),
            Err(TrySendError::Full(_)) => {
                let cap = QueueCapacity::try_new(self.tx.max_capacity().max(1)).unwrap_or_default();
                Err(TransportError::QueueFull { capacity: cap })
            }
            Err(TrySendError::Closed(_)) => Err(TransportError::ActorClosed),
        }
    }

    /// 异步投递取消指定请求的指令。
    pub async fn cancel(&self, request_id: RequestId) -> Result<(), TransportError> {
        self.send(SamplerCommand::Cancel { request_id }).await
    }

    /// 非阻塞尝试投递取消指令。
    pub fn try_cancel(&self, request_id: RequestId) -> Result<(), TransportError> {
        match self.tx.try_send(SamplerCommand::Cancel { request_id }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                let cap = QueueCapacity::try_new(self.tx.max_capacity().max(1)).unwrap_or_default();
                Err(TransportError::QueueFull { capacity: cap })
            }
            Err(TrySendError::Closed(_)) => Err(TransportError::ActorClosed),
        }
    }

    /// 查询 Actor 当前排队、在途与容量状态快照。
    pub async fn status(&self) -> Result<SamplerStatus, TransportError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send(SamplerCommand::QueryStatus { reply: reply_tx })
            .await?;
        reply_rx.await.map_err(|err| {
            tracing::debug!(%err, "sampler status reply channel closed");
            TransportError::ActorClosed
        })
    }

    /// 触发指定 `base_url` 对应 origin 的连接池预热并等待报告。
    pub async fn prewarm(&self, base_url: EndpointUrl) -> Result<PrewarmReport, TransportError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send(SamplerCommand::Prewarm {
            base_url,
            reply: Some(reply_tx),
        })
        .await?;
        reply_rx.await.map_err(|err| {
            tracing::debug!(%err, "sampler prewarm reply channel closed");
            TransportError::ActorClosed
        })
    }

    /// 请求 `SamplerActor` 立即进入优雅停机。
    pub async fn shutdown(&self) -> Result<(), TransportError> {
        self.send(SamplerCommand::Shutdown).await
    }

    /// 检查底层 Actor 邮箱是否已关闭。
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

struct PrewarmTaskOutput {
    origin: String,
    report: PrewarmReport,
    reply: Option<oneshot::Sender<PrewarmReport>>,
}

/// 基于单线程事件循环、内部环形缓冲队列与 `JoinSet` 的独立网络传输 Actor。
pub struct SamplerActor {
    command_rx: mpsc::Receiver<SamplerCommand>,
    ring_buffer: RequestRingBuffer,
    max_concurrency: MaxConcurrency,
    default_retry_policy: RetryPolicy,
    transport: TransportRegistry,
    active_requests: HashMap<RequestId, CancellationToken>,
    task_to_request: HashMap<TaskId, RequestId>,
    in_flight: JoinSet<CompletedRequest>,
    prewarm_tasks: JoinSet<PrewarmTaskOutput>,
}

impl SamplerActor {
    /// 构造 [`SamplerActor`] 与对应 [`SamplerMailAddr`]，由调用方自行驱动 [`Self::run`]。
    #[must_use]
    pub fn new(config: SamplerActorConfig) -> (Self, SamplerMailAddr) {
        let (command_tx, command_rx) = mpsc::channel(config.mailbox_capacity.into_inner());
        let actor = Self {
            command_rx,
            ring_buffer: RequestRingBuffer::new(config.ring_queue_capacity, config.overflow_policy),
            max_concurrency: config.max_concurrency,
            default_retry_policy: config.default_retry_policy,
            transport: TransportRegistry::new(config.shared_http_pool),
            active_requests: HashMap::new(),
            task_to_request: HashMap::new(),
            in_flight: JoinSet::new(),
            prewarm_tasks: JoinSet::new(),
        };
        (actor, SamplerMailAddr { tx: command_tx })
    }

    /// 在当前 Tokio 运行时中启动后台 `SamplerActor`，返回邮寄地址与后台 `JoinHandle`。
    #[must_use]
    pub fn spawn(config: SamplerActorConfig) -> (SamplerMailAddr, JoinHandle<()>) {
        let (actor, addr) = Self::new(config);
        let handle = tokio::spawn(actor.run());
        (addr, handle)
    }

    /// 运行 Actor 事件循环直至收到 `Shutdown` 或全部 [`SamplerMailAddr`] 均被丢弃。
    pub async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                Some(join_res) = self.in_flight.join_next_with_id(), if !self.in_flight.is_empty() => {
                    match join_res {
                        Ok((task_id, completed)) => {
                            self.task_to_request.remove(&task_id);
                            self.active_requests.remove(&completed.request_id);
                        }
                        Err(join_err) => {
                            let task_id = join_err.id();
                            if let Some(request_id) = self.task_to_request.remove(&task_id) {
                                self.active_requests.remove(&request_id);
                                tracing::error!(
                                    %request_id,
                                    error = %join_err,
                                    "sampler request task join error; released concurrency slot"
                                );
                            } else {
                                tracing::error!(error = %join_err, "sampler request task join error");
                            }
                        }
                    }
                    self.pump_dispatch();
                }
                Some(prewarm_res) = self.prewarm_tasks.join_next(), if !self.prewarm_tasks.is_empty() => {
                    match prewarm_res {
                        Ok(output) => {
                            let warmed = output.report.outcome == PrewarmOutcome::Warmed;
                            self.transport
                                .prewarm_tracker_mut()
                                .finish_origin(&output.origin, warmed);
                            if let Some(reply) = output.reply
                                && reply.send(output.report).is_err()
                            {
                                tracing::debug!("prewarm reply receiver dropped");
                            }
                        }
                        Err(join_err) => {
                            tracing::error!(error = %join_err, "sampler prewarm task join error");
                        }
                    }
                }
                cmd = self.command_rx.recv() => match cmd {
                    Some(SamplerCommand::Shutdown) | None => break,
                    Some(command) => self.handle_command(command),
                },
            }
        }

        self.shutdown_cleanup().await;
    }

    fn handle_command(&mut self, command: SamplerCommand) {
        match command {
            SamplerCommand::Submit(request) => {
                let queued = QueuedRequest {
                    request: *request,
                    enqueued_at: Instant::now(),
                };
                match self.ring_buffer.push(queued) {
                    PushOutcome::Enqueued => {}
                    PushOutcome::EvictedAndEnqueued { evicted } => {
                        notify_failed_immediate(evicted.request, TransportError::EvictedFromQueue);
                    }
                    PushOutcome::Rejected { rejected } => {
                        let capacity = self.ring_buffer.capacity();
                        notify_failed_immediate(
                            rejected.request,
                            TransportError::QueueFull { capacity },
                        );
                    }
                }
                self.pump_dispatch();
            }
            SamplerCommand::Cancel { request_id } => {
                if let Some(queued) = self.ring_buffer.cancel_by_id(request_id) {
                    notify_failed_immediate(queued.request, TransportError::Cancelled);
                } else if let Some(token) = self.active_requests.get(&request_id) {
                    token.cancel();
                }
            }
            SamplerCommand::QueryStatus { reply } => {
                let status = SamplerStatus {
                    queued: self.ring_buffer.len(),
                    active: self.active_requests.len(),
                    ring_capacity: self.ring_buffer.capacity(),
                    max_concurrency: self.max_concurrency,
                };
                if reply.send(status).is_err() {
                    tracing::debug!("QueryStatus reply receiver dropped");
                }
            }
            SamplerCommand::Prewarm { base_url, reply } => {
                self.handle_prewarm(base_url, reply);
            }
            SamplerCommand::Shutdown => {}
        }
    }

    fn pump_dispatch(&mut self) {
        let max_active = self.max_concurrency.into_inner();
        while self.active_requests.len() < max_active {
            let Some(queued) = self.ring_buffer.pop_front() else {
                break;
            };

            if queued.request.response_tx.is_closed() {
                tracing::debug!(
                    request_id = %queued.request.request_id,
                    "skipping queued request because response receiver was dropped"
                );
                continue;
            }
            if queued
                .request
                .options
                .cancel_token
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                notify_failed_immediate(queued.request, TransportError::Cancelled);
                continue;
            }

            let clients = match self.transport.resolve_clients(
                &queued.request.endpoint,
                queued.request.options.timeouts.connect_timeout,
            ) {
                Ok(clients) => clients,
                Err(err) => {
                    notify_failed_immediate(queued.request, err);
                    continue;
                }
            };

            let request_id = queued.request.request_id;
            let cancel_token = CancellationToken::new();
            self.active_requests
                .insert(request_id, cancel_token.clone());

            let abort_handle = self.in_flight.spawn(run_request_task(TaskContext {
                queued,
                clients,
                default_retry_policy: self.default_retry_policy,
                actor_cancel: cancel_token,
            }));
            self.task_to_request.insert(abort_handle.id(), request_id);
        }
    }

    fn handle_prewarm(
        &mut self,
        base_url: EndpointUrl,
        reply: Option<oneshot::Sender<PrewarmReport>>,
    ) {
        let send_report = |reply: Option<oneshot::Sender<PrewarmReport>>,
                           outcome: PrewarmOutcome,
                           origin: Option<String>| {
            if let Some(tx) = reply
                && tx
                    .send(PrewarmReport {
                        outcome,
                        duration_ms: DurationMs::default(),
                        origin,
                    })
                    .is_err()
            {
                tracing::debug!("prewarm immediate reply receiver dropped");
            }
        };

        let Some(origin) = base_url.origin() else {
            send_report(reply, PrewarmOutcome::NoOrigin, None);
            return;
        };
        if !self.transport.shared_http_pool() {
            send_report(reply, PrewarmOutcome::SharingDisabled, Some(origin));
            return;
        }
        let client = match self.transport.pooled_prewarm_client() {
            Ok(client) => client,
            Err(err) => {
                tracing::debug!(%err, "sampler prewarm skipped: client unavailable");
                send_report(reply, PrewarmOutcome::ClientUnavailable, Some(origin));
                return;
            }
        };
        let idle_window = self.transport.pool_idle_timeout();
        match self
            .transport
            .prewarm_tracker_mut()
            .claim_origin(&origin, idle_window)
        {
            OriginClaimStatus::AlreadyClaimed => {
                send_report(reply, PrewarmOutcome::AlreadyClaimed, Some(origin));
            }
            OriginClaimStatus::TrackerFull => {
                send_report(reply, PrewarmOutcome::TrackerFull, Some(origin));
            }
            OriginClaimStatus::Claimed => {
                self.prewarm_tasks.spawn(async move {
                    let report = run_prewarm_dial(client, origin.clone()).await;
                    PrewarmTaskOutput {
                        origin,
                        report,
                        reply,
                    }
                });
            }
        }
    }

    async fn shutdown_cleanup(&mut self) {
        self.command_rx.close();
        while let Some(command) = self.command_rx.recv().await {
            if let SamplerCommand::Submit(request) = command {
                notify_failed_immediate(*request, TransportError::ActorClosed);
            }
        }
        for queued in self.ring_buffer.drain_all() {
            notify_failed_immediate(queued.request, TransportError::ActorClosed);
        }
        for token in self.active_requests.values() {
            token.cancel();
        }

        let drain_result = timeout(SHUTDOWN_GRACE_TIMEOUT, async {
            while let Some(join_res) = self.in_flight.join_next_with_id().await {
                if let Err(join_err) = join_res {
                    tracing::error!(error = %join_err, "sampler task join error during shutdown");
                }
            }
        })
        .await;
        if drain_result.is_err() {
            tracing::warn!(
                remaining = self.in_flight.len(),
                "graceful shutdown timed out waiting for in-flight tasks; aborting remainder"
            );
            self.in_flight.shutdown().await;
        }

        self.prewarm_tasks.shutdown().await;
        self.active_requests.clear();
        self.task_to_request.clear();
    }
}

fn notify_failed_immediate(request: SamplerRequest, error: TransportError) {
    let request_id = request.request_id;
    let event = SamplerEvent::Failed {
        request_id,
        error: Box::new(error),
        received_usage: None,
        metrics: None,
        doom_loop_signals: Vec::new(),
    };
    if let Err(err) = request.response_tx.try_send(event) {
        tracing::debug!(%request_id, %err, "failed to deliver immediate terminal event");
    }
}
