//! 推理延迟指标统计（TTFT / TTLB / ITL 分位数）与四阶段 HTTP 流 Span 计时器。

use std::time::Instant;

use serde::{Deserialize, Serialize};
use strum::{AsRefStr, IntoStaticStr};
use tracing::{Span, field};

use crate::types::{DurationMs, HttpStatusCode, RequestId};

/// 升序非空样本切片的分位数统计结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyPercentiles {
    /// P50 中位数（ms）。
    pub p50_ms: DurationMs,
    /// P99 高分位值（ms）。
    pub p99_ms: DurationMs,
    /// 最大值（ms）。
    pub max_ms: DurationMs,
    /// 算术均值（ms）。
    pub mean_ms: DurationMs,
    /// 总和（ms）。
    pub sum_ms: u64,
}

/// 从升序排列的非空毫秒样本切片计算 `p50 / p99 / max / mean / sum`；空切片返回 `None`。
#[must_use]
pub fn compute_percentiles(sorted: &[u64]) -> Option<LatencyPercentiles> {
    let len = sorted.len();
    if len == 0 {
        return None;
    }

    let &p50 = sorted.get(len / 2)?;
    let p99_idx = ((len as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(len - 1);
    let &p99 = sorted.get(p99_idx)?;
    let &max = sorted.last()?;
    let sum: u64 = sorted.iter().sum();
    let mean = sum / len as u64;

    Some(LatencyPercentiles {
        p50_ms: DurationMs::from(p50),
        p99_ms: DurationMs::from(p99),
        max_ms: DurationMs::from(max),
        mean_ms: DurationMs::from(mean),
        sum_ms: sum,
    })
}

/// 单次请求的完整推理延迟统计。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceLatencyStats {
    /// 环形缓冲队列等待时长（入队 -> 派发，ms）。
    pub queue_wait_ms: DurationMs,
    /// 请求构包、凭据组装与压缩耗时（us）。
    pub request_build_us: u64,
    /// 发送请求至收到 2xx 响应头耗时（ms）。
    pub response_headers_ms: DurationMs,
    /// 首有效内容帧延迟 TTFT（ms，无有效帧时为 `None`）。
    pub time_to_first_token_ms: Option<DurationMs>,
    /// 流完全耗尽总耗时 TTLB（ms，含尾随元数据帧）。
    pub time_to_last_byte_ms: DurationMs,
    /// 计入统计的有效内容帧数量。
    pub frame_count: u32,
    /// 相邻有效内容帧到达时间间隔序列（ms）。
    pub itl_intervals_ms: Vec<u64>,
    /// ITL P50（ms，少于 2 帧时为 `None`）。
    pub itl_p50_ms: Option<DurationMs>,
    /// ITL P99（ms，少于 2 帧时为 `None`）。
    pub itl_p99_ms: Option<DurationMs>,
    /// ITL 最大值（ms，少于 2 帧时为 `None`）。
    pub itl_max_ms: Option<DurationMs>,
    /// ITL 均值（ms，少于 2 帧时为 `None`）。
    pub itl_mean_ms: Option<DurationMs>,
    /// 本请求总 HTTP 尝试次数（1 表示首次即成功）。
    pub attempts: u32,
}

impl InferenceLatencyStats {
    /// 将核心延迟指标写入 tracing span。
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

    /// 依据起点、各有效帧时间戳切片及流终点构建统计结果。
    #[must_use]
    pub fn from_timestamps(
        stream_start: Instant,
        frame_timestamps: &[Instant],
        stream_end: Instant,
    ) -> Self {
        let ttlb = duration_ms_between(stream_start, stream_end);

        let Some(first) = frame_timestamps.first() else {
            return Self {
                time_to_last_byte_ms: ttlb,
                ..Default::default()
            };
        };
        let ttft = duration_ms_between(stream_start, *first);

        let intervals: Vec<u64> = frame_timestamps
            .windows(2)
            .map(|pair| match pair {
                [prev, next] => duration_ms_between(*prev, *next).into_inner(),
                _ => 0,
            })
            .collect();

        let (itl_p50, itl_p99, itl_max, itl_mean) = if intervals.is_empty() {
            (None, None, None, None)
        } else {
            let mut sorted = intervals.clone();
            sorted.sort_unstable();
            match compute_percentiles(&sorted) {
                Some(pct) => (
                    Some(pct.p50_ms),
                    Some(pct.p99_ms),
                    Some(pct.max_ms),
                    Some(pct.mean_ms),
                ),
                None => (None, None, None, None),
            }
        };

        Self {
            time_to_first_token_ms: Some(ttft),
            time_to_last_byte_ms: ttlb,
            frame_count: u32::try_from(frame_timestamps.len()).unwrap_or(u32::MAX),
            itl_intervals_ms: intervals,
            itl_p50_ms: itl_p50,
            itl_p99_ms: itl_p99,
            itl_max_ms: itl_max,
            itl_mean_ms: itl_mean,
            ..Default::default()
        }
    }
}

/// 单请求任务独占的无锁延迟计时器。
#[derive(Debug)]
pub struct LatencyTracker {
    queue_wait_ms: DurationMs,
    attempts: u32,
    attempt_started_at: Instant,
    request_built_at: Instant,
    request_build_us: u64,
    response_headers_ms: DurationMs,
    frame_timestamps: Vec<Instant>,
}

impl LatencyTracker {
    /// 以入队等待时长初始化计时器。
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
            frame_timestamps: Vec::new(),
        }
    }

    /// 标记开始新一次 HTTP 尝试，重置单次尝试计时字段并累加尝试次数。
    pub fn begin_attempt(&mut self) {
        let now = Instant::now();
        self.attempts = self.attempts.saturating_add(1);
        self.attempt_started_at = now;
        self.request_built_at = now;
        self.request_build_us = 0;
        self.response_headers_ms = DurationMs::default();
        self.frame_timestamps.clear();
    }

    /// 记录构包与压缩完成时间戳。
    pub fn mark_request_built(&mut self) {
        let now = Instant::now();
        self.request_built_at = now;
        self.request_build_us = duration_us_between(self.attempt_started_at, now);
    }

    /// 记录收到 HTTP 响应头时间戳并返回首响应头耗时（ms）。
    pub fn mark_headers_received(&mut self) -> DurationMs {
        let now = Instant::now();
        self.response_headers_ms = duration_ms_between(self.request_built_at, now);
        self.response_headers_ms
    }

    /// 记录一条有效内容帧到达时间；若为本轮首帧返回 `true`。
    pub fn record_content_frame(&mut self) -> bool {
        self.record_content_frame_at(Instant::now())
    }

    /// 以显式网络到达时间戳记录一条有效内容帧；若为本轮首帧返回 `true`。
    pub fn record_content_frame_at(&mut self, at: Instant) -> bool {
        let is_first = self.frame_timestamps.is_empty();
        self.frame_timestamps.push(at);
        is_first
    }

    /// 汇总当前已采集的完整或部分延迟指标。
    #[must_use]
    pub fn finish(&self, ended_at: Instant) -> InferenceLatencyStats {
        let mut stats = InferenceLatencyStats::from_timestamps(
            self.attempt_started_at,
            &self.frame_timestamps,
            ended_at,
        );
        stats.queue_wait_ms = self.queue_wait_ms;
        stats.request_build_us = self.request_build_us;
        stats.response_headers_ms = self.response_headers_ms;
        stats.attempts = self.attempts;
        stats
    }
}

/// 四阶段流式 HTTP Span 的 TTFT 终态归因标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum TtftOutcome {
    /// 成功观测到首个有效内容帧。
    Content,
    /// 流中发生传输或协议错误。
    Error,
    /// 未收到任何内容帧即到达 EOF。
    EndOfStream,
    /// 请求在首帧到达前被取消或丢弃。
    Dropped,
    /// 发包准备阶段出错。
    RequestError,
    /// HTTP 发包或非 2xx 阶段出错。
    HttpError,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimingStage {
    Start,
    RequestBuilt,
    HeadersRead,
    WaitingTtft,
    Completed,
}

/// 四阶段流式 HTTP Tracing Span 计时器（`request_build` -> `response_headers` -> `stream_setup` -> `ttft`）。
pub(crate) struct StreamSpanTiming {
    root: Option<Span>,
    segment: Option<Span>,
    last_mark_at: Instant,
    stage: TimingStage,
}

impl StreamSpanTiming {
    pub(crate) fn start(request_id: RequestId, path: &str, attempt: u32) -> Self {
        let root = tracing::info_span!(
            "http.sampler_stream",
            request_id = %request_id,
            path,
            attempt,
            status_code = field::Empty,
            success = field::Empty,
            error = field::Empty,
            request_build_us = field::Empty,
            response_headers_ms = field::Empty,
            stream_setup_us = field::Empty,
            ttft_ms = field::Empty,
            ttft_outcome = field::Empty,
        );
        if root.is_disabled() {
            return Self {
                root: None,
                segment: None,
                last_mark_at: Instant::now(),
                stage: TimingStage::Completed,
            };
        }
        let seg = tracing::info_span!(parent: &root, "http.sampler_stream.request_build");
        Self {
            root: Some(root),
            segment: Some(seg),
            last_mark_at: Instant::now(),
            stage: TimingStage::Start,
        }
    }

    pub(crate) fn record_request_build(&mut self) {
        let Some(root) = self.root.as_ref() else {
            return;
        };
        self.segment = None;
        let now = Instant::now();
        root.record(
            "request_build_us",
            saturating_i64(duration_us_between(self.last_mark_at, now)),
        );
        self.last_mark_at = now;
        self.stage = TimingStage::RequestBuilt;
        self.segment = Some(tracing::info_span!(
            parent: root,
            "http.sampler_stream.response_headers"
        ));
    }

    pub(crate) fn record_response_headers(&mut self, status: HttpStatusCode, success: bool) {
        let Some(root) = self.root.as_ref() else {
            return;
        };
        self.segment = None;
        let now = Instant::now();
        root.record(
            "response_headers_ms",
            saturating_i64(duration_ms_between(self.last_mark_at, now).into_inner()),
        );
        root.record("status_code", i64::from(status.into_inner()));
        root.record("success", success);
        self.last_mark_at = now;
        self.stage = TimingStage::HeadersRead;
        if success {
            self.segment = Some(tracing::info_span!(
                parent: root,
                "http.sampler_stream.stream_setup"
            ));
        }
    }

    pub(crate) fn record_failure(&mut self, error: &str) {
        if let Some(root) = self.root.as_ref() {
            root.record("success", false);
            root.record("error", error);
        }
    }

    pub(crate) fn begin_ttft(&mut self) {
        let Some(root) = self.root.as_ref() else {
            return;
        };
        self.segment = None;
        let now = Instant::now();
        root.record(
            "stream_setup_us",
            saturating_i64(duration_us_between(self.last_mark_at, now)),
        );
        self.last_mark_at = now;
        self.stage = TimingStage::WaitingTtft;
        self.segment = Some(tracing::info_span!(
            parent: root,
            "http.sampler_stream.ttft"
        ));
    }

    pub(crate) fn record_ttft_content(&mut self) {
        if self.stage != TimingStage::WaitingTtft {
            return;
        }
        let Some(root) = self.root.take() else {
            return;
        };
        let now = Instant::now();
        root.record(
            "ttft_ms",
            saturating_i64(duration_ms_between(self.last_mark_at, now).into_inner()),
        );
        root.record("ttft_outcome", TtftOutcome::Content.as_ref());
        self.segment = None;
        self.stage = TimingStage::Completed;
    }

    pub(crate) fn finish_without_content(&mut self, outcome: TtftOutcome) {
        let Some(root) = self.root.take() else {
            return;
        };
        root.record("ttft_outcome", outcome.as_ref());
        self.segment = None;
        self.stage = TimingStage::Completed;
    }
}

impl Drop for StreamSpanTiming {
    fn drop(&mut self) {
        let Some(root) = self.root.take() else {
            return;
        };
        self.segment = None;
        let outcome = match self.stage {
            TimingStage::Start => TtftOutcome::RequestError,
            TimingStage::RequestBuilt | TimingStage::HeadersRead => TtftOutcome::HttpError,
            TimingStage::WaitingTtft => TtftOutcome::Dropped,
            TimingStage::Completed => return,
        };
        root.record("ttft_outcome", outcome.as_ref());
    }
}

pub(crate) fn duration_ms_between(from: Instant, to: Instant) -> DurationMs {
    let ms = u64::try_from(to.saturating_duration_since(from).as_millis()).unwrap_or(u64::MAX);
    DurationMs::from(ms)
}

fn duration_us_between(from: Instant, to: Instant) -> u64 {
    u64::try_from(to.saturating_duration_since(from).as_micros()).unwrap_or(u64::MAX)
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
