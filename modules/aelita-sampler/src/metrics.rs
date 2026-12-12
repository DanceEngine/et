//! 推理延迟指标统计（TTFT / TTLB / ITL 分位数）与四阶段 HTTP 流 Span 计时器。

use std::time::Instant;

use serde::{Deserialize, Serialize};
use strum::{AsRefStr, IntoStaticStr};
use tracing::{Span, field};

use crate::types::{DurationMs, HttpStatusCode, RequestId};

const MAX_ITL_SAMPLES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyPercentiles {
    pub p50_ms: DurationMs,
    pub p99_ms: DurationMs,
    pub max_ms: DurationMs,
    pub mean_ms: DurationMs,
    pub sum_ms: u64,
}

#[must_use]
pub fn compute_percentiles(sorted: &[u64]) -> Option<LatencyPercentiles> {
    let len = sorted.len();
    let &p50 = sorted.get(len / 2)?;
    let &p99 = sorted.get(
        ((len as f64 * 0.99).ceil() as usize)
            .saturating_sub(1)
            .min(len - 1),
    )?;
    let &max = sorted.last()?;
    let sum: u64 = sorted.iter().sum();
    Some(LatencyPercentiles {
        p50_ms: DurationMs::from(p50),
        p99_ms: DurationMs::from(p99),
        max_ms: DurationMs::from(max),
        mean_ms: DurationMs::from(sum / len as u64),
        sum_ms: sum,
    })
}

fn summarize_intervals(intervals: &[u64]) -> Option<LatencyPercentiles> {
    if intervals.is_empty() {
        return None;
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_unstable();
    compute_percentiles(&sorted)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceLatencyStats {
    pub queue_wait_ms: DurationMs,
    pub request_build_us: u64,
    pub response_headers_ms: DurationMs,
    pub time_to_first_token_ms: Option<DurationMs>,
    pub time_to_last_byte_ms: DurationMs,
    pub frame_count: u32,
    pub itl_intervals_ms: Vec<u64>,
    pub itl_p50_ms: Option<DurationMs>,
    pub itl_p99_ms: Option<DurationMs>,
    pub itl_max_ms: Option<DurationMs>,
    pub itl_mean_ms: Option<DurationMs>,
    pub attempts: u32,
}

impl InferenceLatencyStats {
    pub fn record_on_span(&self, span: &Span) {
        span.record("queue_wait_ms", self.queue_wait_ms.into_inner());
        span.record("request_build_us", self.request_build_us);
        span.record("response_headers_ms", self.response_headers_ms.into_inner());
        if let Some(ttft) = self.time_to_first_token_ms {
            span.record("ttft_ms", ttft.into_inner());
        }
        span.record("ttlb_ms", self.time_to_last_byte_ms.into_inner());
        span.record("frame_count", self.frame_count);
        if let Some(p50) = self.itl_p50_ms {
            span.record("itl_p50_ms", p50.into_inner());
        }
        if let Some(p99) = self.itl_p99_ms {
            span.record("itl_p99_ms", p99.into_inner());
        }
        span.record("attempts", self.attempts);
    }

    #[must_use]
    pub fn from_timestamps(
        stream_start: Instant,
        frame_timestamps: &[Instant],
        stream_end: Instant,
    ) -> Self {
        let ttlb = duration_ms_between(stream_start, stream_end);
        let Some(&first) = frame_timestamps.first() else {
            return Self {
                time_to_last_byte_ms: ttlb,
                ..Default::default()
            };
        };
        let intervals: Vec<u64> = frame_timestamps
            .windows(2)
            .map(|w| match w {
                [a, b] => duration_ms_between(*a, *b).into_inner(),
                _ => 0,
            })
            .collect();
        let pct = summarize_intervals(&intervals);
        Self {
            time_to_first_token_ms: Some(duration_ms_between(stream_start, first)),
            time_to_last_byte_ms: ttlb,
            frame_count: u32::try_from(frame_timestamps.len()).unwrap_or(u32::MAX),
            itl_intervals_ms: intervals,
            itl_p50_ms: pct.map(|p| p.p50_ms),
            itl_p99_ms: pct.map(|p| p.p99_ms),
            itl_max_ms: pct.map(|p| p.max_ms),
            itl_mean_ms: pct.map(|p| p.mean_ms),
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum TtftOutcome {
    Content,
    Error,
    EndOfStream,
    Dropped,
    RequestError,
    HttpError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimingStage {
    Start,
    RequestBuilt,
    HeadersRead,
    WaitingTtft,
    Completed,
}

#[derive(Debug)]
pub struct LatencyTracker {
    queue_wait_ms: DurationMs,
    attempts: u32,
    attempt_started_at: Instant,
    request_built_at: Instant,
    request_build_us: u64,
    response_headers_ms: DurationMs,
    first_frame_at: Option<Instant>,
    last_frame_at: Option<Instant>,
    frame_count: u32,
    itl_intervals_ms: Vec<u64>,
    span_root: Option<Span>,
    span_segment: Option<Span>,
    span_mark_at: Instant,
    span_stage: TimingStage,
}

impl Drop for LatencyTracker {
    fn drop(&mut self) {
        self.close_span();
    }
}

impl LatencyTracker {
    #[must_use]
    pub fn new(queue_wait_ms: DurationMs) -> Self {
        let now = Instant::now();
        Self {
            queue_wait_ms,
            attempts: 0,
            attempt_started_at: now,
            request_built_at: now,
            request_build_us: 0,
            response_headers_ms: DurationMs::default(),
            first_frame_at: None,
            last_frame_at: None,
            frame_count: 0,
            itl_intervals_ms: Vec::new(),
            span_root: None,
            span_segment: None,
            span_mark_at: now,
            span_stage: TimingStage::Completed,
        }
    }

    fn close_span(&mut self) {
        let Some(root) = self.span_root.take() else {
            return;
        };
        self.span_segment = None;
        let outcome = match self.span_stage {
            TimingStage::Start => TtftOutcome::RequestError,
            TimingStage::RequestBuilt | TimingStage::HeadersRead => TtftOutcome::HttpError,
            TimingStage::WaitingTtft => TtftOutcome::Dropped,
            TimingStage::Completed => return,
        };
        root.record("ttft_outcome", outcome.as_ref());
        self.span_stage = TimingStage::Completed;
    }

    fn advance_span(
        &mut self,
        field_name: &str,
        micros: bool,
        next_stage: TimingStage,
        next: Option<&str>,
    ) {
        let Some(root) = self.span_root.as_ref() else {
            return;
        };
        self.span_segment = None;
        let now = Instant::now();
        let elapsed = if micros {
            duration_us_between(self.span_mark_at, now)
        } else {
            duration_ms_between(self.span_mark_at, now).into_inner()
        };
        root.record(field_name, i64::try_from(elapsed).unwrap_or(i64::MAX));
        self.span_mark_at = now;
        self.span_stage = next_stage;
        if let Some(name) = next {
            self.span_segment = Some(match name {
                "response_headers" => {
                    tracing::info_span!(parent: root, "http.sampler_stream.response_headers")
                }
                "stream_setup" => {
                    tracing::info_span!(parent: root, "http.sampler_stream.stream_setup")
                }
                _ => tracing::info_span!(parent: root, "http.sampler_stream.ttft"),
            });
        }
    }

    pub fn begin_attempt(&mut self) {
        let now = Instant::now();
        self.attempts = self.attempts.saturating_add(1);
        self.attempt_started_at = now;
        self.request_built_at = now;
        self.request_build_us = 0;
        self.response_headers_ms = DurationMs::default();
        self.first_frame_at = None;
        self.last_frame_at = None;
        self.frame_count = 0;
        self.itl_intervals_ms.clear();
    }

    pub(crate) fn begin_attempt_span(&mut self, request_id: RequestId, path: &str, attempt: u32) {
        self.close_span();
        self.begin_attempt();
        let root = tracing::info_span!(
            "http.sampler_stream", request_id = %request_id, path, attempt,
            status_code = field::Empty, success = field::Empty, error = field::Empty,
            request_build_us = field::Empty, response_headers_ms = field::Empty,
            stream_setup_us = field::Empty, ttft_ms = field::Empty, ttft_outcome = field::Empty,
        );
        if !root.is_disabled() {
            self.span_segment =
                Some(tracing::info_span!(parent: &root, "http.sampler_stream.request_build"));
            self.span_root = Some(root);
            self.span_mark_at = Instant::now();
            self.span_stage = TimingStage::Start;
        }
    }

    pub fn mark_request_built(&mut self) {
        let now = Instant::now();
        self.request_built_at = now;
        self.request_build_us = duration_us_between(self.attempt_started_at, now);
        self.advance_span(
            "request_build_us",
            true,
            TimingStage::RequestBuilt,
            Some("response_headers"),
        );
    }

    pub fn mark_headers_received(&mut self) -> DurationMs {
        self.response_headers_ms = duration_ms_between(self.request_built_at, Instant::now());
        self.response_headers_ms
    }

    pub(crate) fn mark_headers_received_span(
        &mut self,
        status: HttpStatusCode,
        success: bool,
    ) -> DurationMs {
        let ms = self.mark_headers_received();
        self.advance_span(
            "response_headers_ms",
            false,
            TimingStage::HeadersRead,
            success.then_some("stream_setup"),
        );
        if let Some(root) = self.span_root.as_ref() {
            root.record("status_code", i64::from(status.into_inner()));
            root.record("success", success);
        }
        ms
    }

    pub(crate) fn record_span_failure(&mut self, error: &str) {
        if let Some(root) = self.span_root.as_ref() {
            root.record("success", false);
            root.record("error", error);
        }
    }

    pub(crate) fn begin_ttft(&mut self) {
        self.advance_span(
            "stream_setup_us",
            true,
            TimingStage::WaitingTtft,
            Some("ttft"),
        );
    }

    pub fn record_content_frame(&mut self) -> bool {
        self.record_content_frame_at(Instant::now())
    }

    pub fn record_content_frame_at(&mut self, at: Instant) -> bool {
        let is_first = self.first_frame_at.is_none();
        if let Some(prev) = self.last_frame_at {
            if self.itl_intervals_ms.len() < MAX_ITL_SAMPLES {
                self.itl_intervals_ms
                    .push(duration_ms_between(prev, at).into_inner());
            }
        } else {
            self.first_frame_at = Some(at);
            if self.span_stage == TimingStage::WaitingTtft
                && let Some(root) = self.span_root.take()
            {
                let elapsed = duration_ms_between(self.span_mark_at, Instant::now()).into_inner();
                root.record("ttft_ms", i64::try_from(elapsed).unwrap_or(i64::MAX));
                root.record("ttft_outcome", TtftOutcome::Content.as_ref());
                self.span_segment = None;
                self.span_stage = TimingStage::Completed;
            }
        }
        self.last_frame_at = Some(at);
        self.frame_count = self.frame_count.saturating_add(1);
        is_first
    }

    pub fn record_content_frame_with_ttft(&mut self, at: Instant) -> Option<DurationMs> {
        if self.record_content_frame_at(at) {
            Some(duration_ms_between(self.attempt_started_at, at))
        } else {
            None
        }
    }

    pub(crate) fn finish_span_without_content(&mut self, outcome: TtftOutcome) {
        if let Some(root) = self.span_root.take() {
            root.record("ttft_outcome", outcome.as_ref());
            self.span_segment = None;
            self.span_stage = TimingStage::Completed;
        }
    }

    #[must_use]
    pub fn finish(&self, ended_at: Instant) -> InferenceLatencyStats {
        let pct = summarize_intervals(&self.itl_intervals_ms);
        InferenceLatencyStats {
            queue_wait_ms: self.queue_wait_ms,
            request_build_us: self.request_build_us,
            response_headers_ms: self.response_headers_ms,
            time_to_first_token_ms: self
                .first_frame_at
                .map(|f| duration_ms_between(self.attempt_started_at, f)),
            time_to_last_byte_ms: duration_ms_between(self.attempt_started_at, ended_at),
            frame_count: self.frame_count,
            itl_intervals_ms: self.itl_intervals_ms.clone(),
            itl_p50_ms: pct.map(|p| p.p50_ms),
            itl_p99_ms: pct.map(|p| p.p99_ms),
            itl_max_ms: pct.map(|p| p.max_ms),
            itl_mean_ms: pct.map(|p| p.mean_ms),
            attempts: self.attempts,
        }
    }
}

pub(crate) fn duration_ms_between(from: Instant, to: Instant) -> DurationMs {
    DurationMs::from(
        u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX),
    )
}

fn duration_us_between(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_micros()).unwrap_or(u64::MAX)
}
