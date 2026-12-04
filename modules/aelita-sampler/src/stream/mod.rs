//! 三协议响应解码分发器、双时钟实质进展状态与响应头/错误码解析入口。

pub(crate) mod chat_completions;
mod convert_messages;
mod convert_responses;
pub(crate) mod messages;
pub mod metadata;
pub(crate) mod responses;

use aelita_types::context::ConversationItem;
use aelita_types::id::Timestamp;
use aelita_types::protocol::ApiProtocol;

use crate::doom_loop::DoomLoopSignal;
use crate::error::TransportError;
use crate::event::{CompletedResponse, CompletionReason, SamplerEvent, Usage};
use crate::metrics::InferenceLatencyStats;
use crate::request::ProtocolDecodeContext;
use crate::types::RequestId;

pub use metadata::{extract_model_metadata, parse_error_code};

/// 成功终态在挂载延迟指标与 Doom-Loop 信号前的中间归并结果。
pub(crate) struct CompletedParts {
    pub(crate) items: Vec<ConversationItem>,
    pub(crate) usage: Option<Usage>,
    pub(crate) stop_reason: Option<CompletionReason>,
    pub(crate) stop_message: Option<String>,
    pub(crate) stop_sequence: Option<String>,
    pub(crate) cost_usd_ticks: Option<u64>,
    pub(crate) message_chunks_emitted: u64,
}

impl CompletedParts {
    pub(crate) fn into_completed(
        self,
        metrics: InferenceLatencyStats,
        doom_loop_signals: Vec<DoomLoopSignal>,
    ) -> CompletedResponse {
        CompletedResponse {
            items: self.items,
            usage: self.usage,
            stop_reason: self.stop_reason,
            stop_message: self.stop_message,
            stop_sequence: self.stop_sequence,
            cost_usd_ticks: self.cost_usd_ticks,
            message_chunks_emitted: self.message_chunks_emitted,
            metrics,
            doom_loop_signals,
        }
    }
}

/// 非流式 `UnaryBytes` 协议解码失败结果（装箱以保持 `Result` 错误分支紧凑）。
pub(crate) struct UnaryDecodeFailure {
    pub(crate) error: TransportError,
    pub(crate) received_usage: Option<Usage>,
}

/// 协议解码状态机产生的终态裁决。
pub(crate) enum StreamTerminal {
    Completed(Box<CompletedParts>),
    Failed {
        error: TransportError,
        received_usage: Option<Usage>,
    },
}

/// 流进入终态时的装箱输出载荷（避免撑大热路径上的 [`StreamStep::Continue`] 栈帧）。
pub(crate) struct TerminalStep {
    /// 终态前需按序投递的非终态事件（如终态帧携带的 `UsageReported` / `ReasoningCompleted`）。
    pub(crate) events: Vec<SamplerEvent>,
    /// 成功或失败终态载荷。
    pub(crate) terminal: StreamTerminal,
    /// 截至终态已解析到的最近用量（用于发送前置事件期间遭遇取消时保留用量）。
    pub(crate) received_usage: Option<Usage>,
}

/// 单条 SSE 帧经协议状态机推进后的所有权转移结果。
///
/// 非终态通过 [`Self::Continue`] 交还解码器所有权；终态通过 [`Self::Terminal`] 直接消费解码器，
/// 从类型层杜绝终态后二次馈入及 `mem::take` 掏空状态。
pub(crate) enum StreamStep<D> {
    /// 流继续，交还解码器所有权。
    Continue {
        /// 更新后的解码器状态。
        decoder: D,
        /// 需立即按序投递给调用方的非终态事件。
        events: Vec<SamplerEvent>,
        /// 本帧是否产生实质协议进展（为 `true` 时才重置双时钟空闲超时）。
        meaningful_progress: bool,
        /// 本帧是否包含需计入 TTFT/ITL 的内容/推理/工具增量。
        content_frame: bool,
    },
    /// 流进入终态，解码器已被消费。
    Terminal(Box<TerminalStep>),
}

impl<D> StreamStep<D> {
    pub(crate) fn idle(decoder: D) -> Self {
        Self::Continue {
            decoder,
            events: Vec::new(),
            meaningful_progress: false,
            content_frame: false,
        }
    }

    pub(crate) fn progress(
        decoder: D,
        events: Vec<SamplerEvent>,
        meaningful_progress: bool,
        content_frame: bool,
    ) -> Self {
        Self::Continue {
            decoder,
            events,
            meaningful_progress,
            content_frame,
        }
    }

    pub(crate) fn terminal(
        events: Vec<SamplerEvent>,
        terminal: StreamTerminal,
        received_usage: Option<Usage>,
    ) -> Self {
        Self::Terminal(Box::new(TerminalStep {
            events,
            terminal,
            received_usage,
        }))
    }

    pub(crate) fn failed(error: TransportError, received_usage: Option<Usage>) -> Self {
        Self::terminal(
            Vec::new(),
            StreamTerminal::Failed {
                error,
                received_usage,
            },
            received_usage,
        )
    }

    pub(crate) fn map_decoder<U>(self, f: impl FnOnce(D) -> U) -> StreamStep<U> {
        match self {
            Self::Continue {
                decoder,
                events,
                meaningful_progress,
                content_frame,
            } => StreamStep::Continue {
                decoder: f(decoder),
                events,
                meaningful_progress,
                content_frame,
            },
            Self::Terminal(step) => StreamStep::Terminal(step),
        }
    }
}

/// 单请求任务独占的三协议流式解码状态机（静态枚举分发 + 堆装箱以保持栈转移零拷贝、零 `dyn`、零锁）。
pub(crate) enum ProtocolStreamDecoder {
    ChatCompletions(Box<chat_completions::ChatCompletionsDecoder>),
    Messages(Box<messages::MessagesDecoder>),
    Responses(Box<responses::ResponsesDecoder>),
}

impl ProtocolStreamDecoder {
    pub(crate) fn new(
        request_id: RequestId,
        ctx: ProtocolDecodeContext,
        received_at: Timestamp,
    ) -> Self {
        match ctx.protocol {
            ApiProtocol::OpenAiChatCompletions => Self::ChatCompletions(Box::new(
                chat_completions::ChatCompletionsDecoder::new(request_id, ctx, received_at),
            )),
            ApiProtocol::AnthropicMessages => Self::Messages(Box::new(
                messages::MessagesDecoder::new(request_id, ctx, received_at),
            )),
            ApiProtocol::OpenAiResponses => Self::Responses(Box::new(
                responses::ResponsesDecoder::new(request_id, ctx, received_at),
            )),
        }
    }

    pub(crate) fn received_usage(&self) -> Option<Usage> {
        match self {
            Self::ChatCompletions(dec) => dec.received_usage(),
            Self::Messages(dec) => dec.received_usage(),
            Self::Responses(dec) => dec.received_usage(),
        }
    }

    pub(crate) fn push_sse_frame(self, event_name: Option<&str>, data: &[u8]) -> StreamStep<Self> {
        match self {
            Self::ChatCompletions(dec) => dec
                .push_sse_frame(event_name, data)
                .map_decoder(Self::ChatCompletions),
            Self::Messages(dec) => dec
                .push_sse_frame(event_name, data)
                .map_decoder(Self::Messages),
            Self::Responses(dec) => dec
                .push_sse_frame(event_name, data)
                .map_decoder(Self::Responses),
        }
    }

    pub(crate) fn finish_eof(self) -> TerminalStep {
        match self {
            Self::ChatCompletions(dec) => dec.finish_eof(),
            Self::Messages(dec) => dec.finish_eof(),
            Self::Responses(dec) => dec.finish_eof(),
        }
    }

    pub(crate) fn decode_unary(
        ctx: &ProtocolDecodeContext,
        received_at: Timestamp,
        body: &[u8],
    ) -> Result<CompletedParts, Box<UnaryDecodeFailure>> {
        match ctx.protocol {
            ApiProtocol::OpenAiChatCompletions => {
                chat_completions::decode_unary(ctx, received_at, body)
            }
            ApiProtocol::AnthropicMessages => messages::decode_unary(ctx, received_at, body),
            ApiProtocol::OpenAiResponses => responses::decode_unary(ctx, received_at, body),
        }
    }
}
