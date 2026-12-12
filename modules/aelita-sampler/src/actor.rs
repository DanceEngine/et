//! `SamplerActor` 单线程事件循环、Actor 邮箱通道（`SamplerMailAddr`）与环形缓冲排队调度器。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{Id as TaskId, JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::TransportError;
use crate::event::{RequestFailure, SamplerEnvelope};
use crate::request::SamplerRequest;
use crate::retry::RetryPolicy;
use crate::ring_buffer::{OverflowPolicy, PushOutcome, QueuedRequest, RequestRingBuffer};
use crate::task::{TaskContext, run_request_task};
use crate::transport::{
    OriginClaimStatus, PrewarmOutcome, PrewarmReport, TransportRegistry, run_prewarm_dial,
};
use crate::types::{
    ChannelCapacity, DurationMs, EndpointUrl, MaxConcurrency, QueueCapacity, RequestId,
};

const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerActorConfig {
    pub mailbox_capacity: ChannelCapacity,
    pub ring_queue_capacity: QueueCapacity,
    pub overflow_policy: OverflowPolicy,
    pub max_concurrency: MaxConcurrency,
    pub default_retry_policy: RetryPolicy,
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

#[derive(Debug)]
pub enum SamplerCommand {
    Submit(Box<SamplerRequest>),
    Cancel {
        request_id: RequestId,
    },
    QueryStatus {
        reply: oneshot::Sender<SamplerStatus>,
    },
    Prewarm {
        base_url: EndpointUrl,
        reply: Option<oneshot::Sender<PrewarmReport>>,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerStatus {
    pub queued: usize,
    pub active: usize,
    pub ring_capacity: QueueCapacity,
    pub max_concurrency: MaxConcurrency,
}

#[derive(Debug, Clone)]
pub struct SamplerMailAddr {
    tx: mpsc::Sender<SamplerCommand>,
}

impl SamplerMailAddr {
    #[must_use]
    pub const fn from_sender(tx: mpsc::Sender<SamplerCommand>) -> Self {
        Self { tx }
    }

    pub async fn send(&self, command: SamplerCommand) -> Result<(), TransportError> {
        self.tx.send(command).await.map_err(|err| {
            tracing::debug!(%err, "sampler actor mailbox closed");
            TransportError::ActorClosed
        })
    }

    pub async fn submit(&self, request: SamplerRequest) -> Result<RequestId, TransportError> {
        let id = request.request_id;
        self.send(SamplerCommand::Submit(Box::new(request))).await?;
        Ok(id)
    }

    pub fn try_submit(&self, request: SamplerRequest) -> Result<RequestId, TransportError> {
        let id = request.request_id;
        self.try_send(SamplerCommand::Submit(Box::new(request)))
            .map(|()| id)
    }

    pub async fn cancel(&self, request_id: RequestId) -> Result<(), TransportError> {
        self.send(SamplerCommand::Cancel { request_id }).await
    }

    pub fn try_cancel(&self, request_id: RequestId) -> Result<(), TransportError> {
        self.try_send(SamplerCommand::Cancel { request_id })
    }

    fn try_send(&self, cmd: SamplerCommand) -> Result<(), TransportError> {
        match self.tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(TransportError::QueueFull {
                capacity: QueueCapacity::try_new(self.tx.max_capacity().max(1)).unwrap_or_default(),
            }),
            Err(TrySendError::Closed(_)) => Err(TransportError::ActorClosed),
        }
    }

    async fn ask<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> SamplerCommand,
    ) -> Result<T, TransportError> {
        let (tx, rx) = oneshot::channel();
        self.send(build(tx)).await?;
        rx.await.map_err(|err| {
            tracing::debug!(%err, "sampler actor reply channel closed");
            TransportError::ActorClosed
        })
    }

    pub async fn status(&self) -> Result<SamplerStatus, TransportError> {
        self.ask(|reply| SamplerCommand::QueryStatus { reply })
            .await
    }
    pub async fn prewarm(&self, base_url: EndpointUrl) -> Result<PrewarmReport, TransportError> {
        self.ask(|reply| SamplerCommand::Prewarm {
            base_url,
            reply: Some(reply),
        })
        .await
    }
    pub async fn shutdown(&self) -> Result<(), TransportError> {
        self.send(SamplerCommand::Shutdown).await
    }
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

pub struct SamplerActor {
    command_rx: mpsc::Receiver<SamplerCommand>,
    ring_buffer: RequestRingBuffer,
    max_concurrency: MaxConcurrency,
    default_retry_policy: RetryPolicy,
    transport: TransportRegistry,
    in_flight_tokens: HashMap<TaskId, (RequestId, CancellationToken)>,
    in_flight: JoinSet<()>,
    prewarm_tasks: JoinSet<PrewarmTaskOutput>,
}

impl SamplerActor {
    #[must_use]
    pub fn new(config: SamplerActorConfig) -> (Self, SamplerMailAddr) {
        let (tx, command_rx) = mpsc::channel(config.mailbox_capacity.into_inner());
        let actor = Self {
            command_rx,
            ring_buffer: RequestRingBuffer::new(config.ring_queue_capacity, config.overflow_policy),
            max_concurrency: config.max_concurrency,
            default_retry_policy: config.default_retry_policy,
            transport: TransportRegistry::new(config.shared_http_pool),
            in_flight_tokens: HashMap::new(),
            in_flight: JoinSet::new(),
            prewarm_tasks: JoinSet::new(),
        };
        (actor, SamplerMailAddr { tx })
    }

    #[must_use]
    pub fn spawn(config: SamplerActorConfig) -> (SamplerMailAddr, JoinHandle<()>) {
        let (actor, addr) = Self::new(config);
        (addr, tokio::spawn(actor.run()))
    }

    pub async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                Some(join_res) = self.in_flight.join_next_with_id(), if !self.in_flight.is_empty() => {
                    match join_res {
                        Ok((tid, ())) => { self.in_flight_tokens.remove(&tid); }
                        Err(err) => {
                            let rid = self.in_flight_tokens.remove(&err.id()).map(|(id, _)| id);
                            tracing::error!(request_id = ?rid, %err, "sampler request task join error");
                        }
                    }
                    self.pump_dispatch();
                }
                Some(prewarm_res) = self.prewarm_tasks.join_next(), if !self.prewarm_tasks.is_empty() => match prewarm_res {
                    Ok(out) => {
                        self.transport.prewarm.finish_origin(&out.origin, out.report.outcome == PrewarmOutcome::Warmed);
                        if let Some(reply) = out.reply && reply.send(out.report).is_err() { tracing::debug!("prewarm reply dropped"); }
                    }
                    Err(err) => tracing::error!(%err, "sampler prewarm task join error"),
                },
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
                match self.ring_buffer.push(QueuedRequest {
                    request: *request,
                    enqueued_at: Instant::now(),
                }) {
                    PushOutcome::Enqueued => {}
                    PushOutcome::EvictedAndEnqueued { evicted } => {
                        notify_failed_immediate(evicted.request, TransportError::EvictedFromQueue)
                    }
                    PushOutcome::Rejected { rejected } => notify_failed_immediate(
                        rejected.request,
                        TransportError::QueueFull {
                            capacity: self.ring_buffer.capacity(),
                        },
                    ),
                }
                self.pump_dispatch();
            }
            SamplerCommand::Cancel { request_id } => {
                while let Some(q) = self.ring_buffer.cancel_by_id(request_id) {
                    notify_failed_immediate(q.request, TransportError::Cancelled);
                }
                for (rid, token) in self.in_flight_tokens.values() {
                    if *rid == request_id {
                        token.cancel();
                    }
                }
            }
            SamplerCommand::QueryStatus { reply } => {
                let status = SamplerStatus {
                    queued: self.ring_buffer.len(),
                    active: self.in_flight.len(),
                    ring_capacity: self.ring_buffer.capacity(),
                    max_concurrency: self.max_concurrency,
                };
                if reply.send(status).is_err() {
                    tracing::debug!("QueryStatus reply receiver dropped");
                }
            }
            SamplerCommand::Prewarm { base_url, reply } => self.handle_prewarm(base_url, reply),
            SamplerCommand::Shutdown => {}
        }
    }

    fn pump_dispatch(&mut self) {
        let max_active = self.max_concurrency.into_inner();
        while self.in_flight.len() < max_active {
            let Some(queued) = self.ring_buffer.pop_front() else {
                break;
            };
            if queued.request.response_tx.is_closed() {
                tracing::debug!(request_id = %queued.request.request_id, "skipping queued request: receiver dropped");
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
                Ok(c) => c,
                Err(err) => {
                    notify_failed_immediate(queued.request, err);
                    continue;
                }
            };
            let request_id = queued.request.request_id;
            let cancel_token = CancellationToken::new();
            let handle = self.in_flight.spawn(run_request_task(TaskContext {
                queued,
                clients,
                default_retry_policy: self.default_retry_policy,
                actor_cancel: cancel_token.clone(),
            }));
            self.in_flight_tokens
                .insert(handle.id(), (request_id, cancel_token));
        }
    }

    fn handle_prewarm(
        &mut self,
        base_url: EndpointUrl,
        reply: Option<oneshot::Sender<PrewarmReport>>,
    ) {
        let ready = (|| -> Result<(reqwest::Client, String), (PrewarmOutcome, Option<String>)> {
            let origin = base_url.origin().ok_or((PrewarmOutcome::NoOrigin, None))?;
            if !self.transport.shared_http_pool {
                return Err((PrewarmOutcome::SharingDisabled, Some(origin)));
            }
            let client = self.transport.pooled_prewarm_client().map_err(|err| {
                tracing::debug!(%err, "sampler prewarm skipped: client unavailable");
                (PrewarmOutcome::ClientUnavailable, Some(origin.clone()))
            })?;
            match self
                .transport
                .prewarm
                .claim_origin(&origin, self.transport.pool_idle_timeout)
            {
                OriginClaimStatus::Claimed => Ok((client, origin)),
                OriginClaimStatus::AlreadyClaimed => {
                    Err((PrewarmOutcome::AlreadyClaimed, Some(origin)))
                }
                OriginClaimStatus::TrackerFull => Err((PrewarmOutcome::TrackerFull, Some(origin))),
            }
        })();
        match ready {
            Ok((client, origin)) => {
                self.prewarm_tasks.spawn(async move {
                    let report = run_prewarm_dial(client, origin.clone()).await;
                    PrewarmTaskOutput {
                        origin,
                        report,
                        reply,
                    }
                });
            }
            Err((outcome, origin)) => {
                if let Some(tx) = reply
                    && tx
                        .send(PrewarmReport {
                            outcome,
                            duration_ms: DurationMs::default(),
                            origin,
                        })
                        .is_err()
                {
                    tracing::debug!("prewarm immediate reply dropped");
                }
            }
        }
    }

    async fn shutdown_cleanup(&mut self) {
        self.command_rx.close();
        while let Some(cmd) = self.command_rx.recv().await {
            if let SamplerCommand::Submit(req) = cmd {
                notify_failed_immediate(*req, TransportError::ActorClosed);
            }
        }
        for q in self.ring_buffer.drain_all() {
            notify_failed_immediate(q.request, TransportError::ActorClosed);
        }
        for (_, token) in self.in_flight_tokens.values() {
            token.cancel();
        }
        if timeout(SHUTDOWN_GRACE_TIMEOUT, async {
            while let Some(res) = self.in_flight.join_next_with_id().await {
                if let Err(err) = res {
                    tracing::error!(%err, "sampler task join error during shutdown");
                }
            }
        })
        .await
        .is_err()
        {
            tracing::warn!(
                remaining = self.in_flight.len(),
                "shutdown timed out; aborting remaining tasks"
            );
            self.in_flight.shutdown().await;
        }
        self.prewarm_tasks.shutdown().await;
        self.in_flight_tokens.clear();
    }
}

fn notify_failed_immediate(request: SamplerRequest, error: TransportError) {
    let request_id = request.request_id;
    let envelope = SamplerEnvelope {
        request_id,
        outcome: Err(Box::new(RequestFailure {
            error,
            received_usage: None,
            metrics: None,
            doom_loop_signals: Vec::new(),
        })),
    };
    if let Err(err) = request.response_tx.try_send(envelope) {
        tracing::debug!(%request_id, %err, "failed to deliver immediate terminal event");
    }
}
