//! 协议无关的统一实时流事件、增量事件、实时完整内容块事件、终态消息与 Actor 投递信封定义。

pub use aelita_types::basic_types::{ContentBlock, ToolUse};
pub use aelita_types::context::AssistantItem;
use aelita_types::id::{
    DurationMs, HttpStatusCode, ModelFingerprint, ModelId, ProviderMessageId, RequestId, Timestamp,
};
pub use aelita_types::protocol::{ApiProtocol, StopReason, Usage};
use bytes::Bytes;

use crate::doom_loop::DoomLoopSignal;
pub use crate::error::ResponseModelMetadata;
use crate::error::{RetryReason, TransportError};
use crate::metrics::InferenceLatencyStats;
use crate::types::{AttemptNumber, MaxAttempts};

/// 协议无关的统一实时流事件。
///
/// 消息内容事件分为两类正交通道：
/// - `Delta(DeltaEvent)`：逐分片打字机增量，仅在 `StreamOptions { emit_deltas: true }` 时发送，供前端实时展示；
/// - `ContentBlock(StreamContentBlock)` + `Message(CompletedMessage)`：始终发送，供 Agent 内部实时处理。
///   其中 `ContentBlock` 在服务器流仍未结束时，每当单个内容块（Thinking / Text / ToolUse / Refusal / ToolResult 等）
///   在协议边界收口便立即发出；`Message` 在整轮响应终态到达时汇总完整 `Vec<AssistantItem>` 与结算元数据。
///
/// 传输或协议错误直接通过 `Result::Err` 返回（纯函数流为 `Result<StreamEvent, TransportError>`，
/// Actor 通道为 `SamplerEnvelope { request_id, outcome: Result<StreamEvent, Box<RequestFailure>> }`），
/// 不在 `StreamEvent` 中套壳 `Failed` 变体。
#[derive(Debug)]
pub enum StreamEvent {
    /// HTTP 2xx 响应头到达，流正式建立（UI 请求耗时起点）。
    StreamStarted(StreamStarted),
    /// 模型能力与指纹元数据（HTTP 响应头或协议首帧提供非空元数据时实时发出）。
    ModelMetadata(ModelMetadata),
    /// 首个内容增量到达时触发一次（用于 TTFT 首字延迟观测）。
    FirstToken(FirstToken),
    /// 实时增量事件（面向前端打字机展示；仅在 `StreamOptions { emit_deltas: true }` 时发送）。
    Delta(DeltaEvent),
    /// 实时完整内容块（流中途单块收口即刻发出，不等服务器流结束；始终发送，供 Agent 实时处理流式工具/思考/文本）。
    ContentBlock(StreamContentBlock),
    /// 整轮响应终态消息（协议终态到达时发出，携带完整 `Vec<AssistantItem>`、停止原因与最终用量；始终发送）。
    Message(CompletedMessage),
    /// 传输层响应体开始前的自动重试通知（Actor / RetryPolicy 触发重试时发出）。
    Retrying(RetryEvent),
    /// 服务端 Doom-Loop 检测实时信号（`DoomLoopDetector` 发现新信号时实时发出）。
    DoomLoopSignals(DoomLoopSignalsEvent),
    /// 原始 SSE 帧透传（仅在 `ResponseDecode::Raw` 或 `emit_raw_frames = true` 时发出）。
    RawSse(RawSseEvent),
    /// 原始非流式响应体透传（仅在 `ResponseDecode::Raw` 或 `emit_raw_frames = true` 时发出）。
    RawBody(RawBodyEvent),
    /// 流正常结束，汇总整次请求的完整延迟与性能指标（UI 请求耗时终点）。
    StreamEnded(StreamEnded),
}

/// Actor 通道投递的请求级信封（携带 `request_id` 与无套壳的 `Result<StreamEvent, Box<RequestFailure>>`）。
#[derive(Debug)]
pub struct SamplerEnvelope {
    pub request_id: RequestId,
    pub outcome: Result<StreamEvent, Box<RequestFailure>>,
}

/// Actor 路径请求失败时的终态错误载荷，保留已收到的部分用量、延迟统计与 Doom-Loop 信号。
#[derive(Debug)]
pub struct RequestFailure {
    pub error: TransportError,
    pub received_usage: Option<Usage>,
    pub metrics: Option<Box<InferenceLatencyStats>>,
    pub doom_loop_signals: Vec<DoomLoopSignal>,
}

/// HTTP 响应流建立时的状态、响应头与耗时元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamStarted {
    pub status: HttpStatusCode,
    pub headers: Vec<(String, String)>,
    pub started_at: Timestamp,
    pub queue_wait_ms: DurationMs,
    pub response_headers_ms: DurationMs,
    pub attempt: AttemptNumber,
}

/// 模型能力与指纹元数据；至少存在一个 `Some` 字段时才发出事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMetadata {
    pub model_id: Option<ModelId>,
    pub model_fingerprint: Option<ModelFingerprint>,
    pub context_window: Option<u64>,
    pub max_completion_tokens: Option<u32>,
    pub models_etag: Option<String>,
}

impl ModelMetadata {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.model_id.is_none()
            && self.model_fingerprint.is_none()
            && self.context_window.is_none()
            && self.max_completion_tokens.is_none()
            && self.models_etag.is_none()
    }

    #[must_use]
    pub fn from_response_headers(meta: ResponseModelMetadata) -> Self {
        Self {
            model_id: None,
            model_fingerprint: None,
            context_window: meta.context_window,
            max_completion_tokens: meta.max_completion_tokens,
            models_etag: meta.models_etag,
        }
    }
}

/// 首个内容 token 到达时的性能里程碑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstToken {
    pub timestamp: Timestamp,
    pub ttft_ms: DurationMs,
}

/// 传输层重试通知载荷。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryEvent {
    pub attempt: AttemptNumber,
    pub max_attempts: MaxAttempts,
    pub delay_ms: DurationMs,
    pub reason: RetryReason,
}

/// Doom-Loop 实时检测信号载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoomLoopSignalsEvent {
    pub signals: Vec<DoomLoopSignal>,
}

/// 原始 SSE 帧透传载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSseEvent {
    pub event: Option<String>,
    pub data: Bytes,
    pub frame_index: u64,
}

/// 原始非流式响应体透传载荷。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBodyEvent {
    pub data: Bytes,
}

/// 流结束时的完整性能指标汇总（直接复用 `InferenceLatencyStats`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEnded {
    pub ended_at: Timestamp,
    pub metrics: Box<InferenceLatencyStats>,
    pub doom_loop_signals: Vec<DoomLoopSignal>,
}

/// 面向前端实时打字机展示的增量事件（受 `StreamOptions { emit_deltas }` 开关控制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaEvent {
    ContentBlockStart(ContentBlockBoundary),
    ContentBlockEnd(ContentBlockBoundary),
    TextDelta(String),
    ThinkingDelta(String),
    RefusalDelta(String),
    ToolInputJsonDelta(ToolInputJsonDelta),
    AnnotationDelta(Annotation),
    Stop(StopReason),
    Usage(Usage),
}

/// 内容块开启或闭合边界。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentBlockBoundary {
    pub index: usize,
    pub content_type: ContentBlockType,
}

/// 增量内容块类型标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentBlockType {
    Text,
    Thinking,
    Refusal,
    ToolUse(ToolUseIdentity),
}

/// 工具调用内容块在流式边界上的身份信息；上游未携带时显式为 `None`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUseIdentity {
    pub id: Option<String>,
    pub name: Option<String>,
}

/// 工具调用 JSON 参数增量片段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInputJsonDelta {
    pub index: usize,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub delta: String,
}

/// 协议无关的引用标注增量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Annotation {
    UrlCitation(UrlCitation),
    FileCitation(FileCitation),
    FilePath(FilePathAnnotation),
    DocumentCitation(DocumentCitation),
}

/// 网页 URL 引用标注。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlCitation {
    pub url: String,
    pub title: Option<String>,
    pub start_index: Option<u32>,
    pub end_index: Option<u32>,
    pub cited_text: Option<String>,
}

/// 文件引用标注（覆盖普通文件与容器文件引用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCitation {
    pub file_id: String,
    pub filename: Option<String>,
    pub container_id: Option<String>,
    pub index: Option<u32>,
    pub start_index: Option<u32>,
    pub end_index: Option<u32>,
}

/// 文件路径标注。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePathAnnotation {
    pub file_id: String,
    pub index: u32,
}

/// 文档区间引用标注。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentCitation {
    pub cited_text: String,
    pub document_index: Option<u32>,
    pub document_title: Option<String>,
    pub file_id: Option<String>,
    pub location: DocumentCitationLocation,
}

/// 文档引用的精确定位方式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentCitationLocation {
    CharRange(CharCitationRange),
    PageRange(PageCitationRange),
    BlockRange(BlockCitationRange),
    SearchResult(SearchResultCitationLocation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharCitationRange {
    pub start_char_index: u32,
    pub end_char_index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCitationRange {
    pub start_page_number: u32,
    pub end_page_number: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockCitationRange {
    pub start_block_index: u32,
    pub end_block_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResultCitationLocation {
    pub source: String,
    pub search_result_index: u32,
    pub start_block_index: u32,
    pub end_block_index: u32,
}

/// 流中途单个内容块在协议边界收口后立即发出的完整内容块载荷（不等服务器流结束）。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamContentBlock {
    pub index: usize,
    pub block: ContentBlock,
}

/// 协议无关的终态完整消息（直接复用 `aelita_types::context::AssistantItem`）。
#[derive(Debug)]
pub struct CompletedMessage {
    pub id: Option<ProviderMessageId>,
    pub messages: Vec<AssistantItem>,
    /// 是否收到协议规定的完整采样结束信号；EOF 抢救的内容保持 `false`。
    pub complete: bool,
    pub stop_reason: Option<StopReason>,
    pub stop_sequence: Option<String>,
    pub usage: Option<Usage>,
}

/// 非流式（Unary）请求的统一返回值，与流式路径共享同一套元数据、消息与性能统计结构。
#[derive(Debug)]
pub struct UnaryResponse {
    pub started: StreamStarted,
    pub metadata: Option<ModelMetadata>,
    pub message: CompletedMessage,
    pub ended: StreamEnded,
}
