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
use crate::event::{CompletedResponse, MalformedToolCall, SamplerEvent, StopReason, Usage};
use crate::metrics::InferenceLatencyStats;
use crate::request::ProtocolDecodeContext;
use crate::types::RequestId;

pub use metadata::{extract_model_metadata, parse_error_code};

/// 成功终态在挂载延迟指标与 Doom-Loop 信号前的中间归并结果。
pub(crate) struct CompletedParts {
    pub(crate) items: Vec<ConversationItem>,
    pub(crate) malformed_tool_calls: Vec<MalformedToolCall>,
    pub(crate) usage: Option<Usage>,
    pub(crate) stop_reason: Option<StopReason>,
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
            malformed_tool_calls: self.malformed_tool_calls,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tool_call_completed_tests {
    use std::sync::Arc;

    use aelita_types::id::{ModelId, Timestamp};
    use aelita_types::protocol::{ApiProtocol, ReasoningEffort};

    use super::{ProtocolStreamDecoder, StreamStep, StreamTerminal};
    use crate::event::{SamplerEvent, StopReason};
    use crate::request::ProtocolDecodeContext;
    use crate::types::RequestId;

    fn drive_frames(
        protocol: ApiProtocol,
        frames: &[(Option<&str>, &str)],
    ) -> (Vec<SamplerEvent>, Option<StreamTerminal>) {
        let mut decoder = ProtocolStreamDecoder::new(
            RequestId::now_v7(),
            ProtocolDecodeContext {
                protocol,
                model_id: ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
                reasoning_effort: ReasoningEffort::None,
            },
            Timestamp::new(1),
        );
        let mut events = Vec::new();
        for &(ev, data) in frames {
            match decoder.push_sse_frame(ev, data.as_bytes()) {
                StreamStep::Continue {
                    decoder: next,
                    events: batch,
                    ..
                } => {
                    events.extend(batch);
                    decoder = next;
                }
                StreamStep::Terminal(term) => {
                    events.extend(term.events);
                    return (events, Some(term.terminal));
                }
            }
        }
        let term = decoder.finish_eof();
        events.extend(term.events);
        (events, Some(term.terminal))
    }

    #[test]
    fn messages_emits_tool_call_completed_on_block_stop() {
        let frames = [
            (
                Some("message_start"),
                r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#,
            ),
            (
                Some("content_block_start"),
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}"#,
            ),
            (
                Some("content_block_delta"),
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs\"}"}}"#,
            ),
            (
                Some("content_block_stop"),
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                Some("message_delta"),
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":5}}"#,
            ),
            (Some("message_stop"), r#"{"type":"message_stop"}"#),
        ];
        let (events, term) = drive_frames(ApiProtocol::AnthropicMessages, &frames);
        assert!(matches!(term, Some(StreamTerminal::Completed(_))));
        let completed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                SamplerEvent::ToolCallCompleted {
                    tool_index,
                    tool_use,
                    ..
                } => Some((*tool_index, tool_use)),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].0, 0);
        assert_eq!(completed[0].1.id.as_ref().as_ref(), "call_1");
        assert_eq!(completed[0].1.name.as_ref().as_ref(), "read_file");
        assert_eq!(completed[0].1.input.as_value()["path"], "a.rs");
    }

    #[test]
    fn responses_emits_tool_call_completed_on_output_item_done() {
        let frames = [
            (
                Some("response.created"),
                r#"{"type":"response.created","response":{"id":"resp_1","object":"response","created_at":1,"status":"in_progress","model":"gpt","output":[]}}"#,
            ),
            (
                Some("response.output_item.added"),
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_r1","name":"grep","arguments":""}}"#,
            ),
            (
                Some("response.function_call_arguments.delta"),
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"q\":\"hi\"}"}"#,
            ),
            (
                Some("response.output_item.done"),
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_r1","name":"grep","arguments":"{\"q\":\"hi\"}"}}"#,
            ),
            (
                Some("response.completed"),
                r#"{"type":"response.completed","response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","model":"gpt","output":[{"type":"function_call","id":"fc_1","call_id":"call_r1","name":"grep","arguments":"{\"q\":\"hi\"}"}],"usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}}"#,
            ),
        ];
        let (events, term) = drive_frames(ApiProtocol::OpenAiResponses, &frames);
        assert!(matches!(term, Some(StreamTerminal::Completed(_))));
        let completed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                SamplerEvent::ToolCallCompleted {
                    tool_index,
                    tool_use,
                    ..
                } => Some((*tool_index, tool_use)),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].0, 0);
        assert_eq!(completed[0].1.id.as_ref().as_ref(), "call_r1");
        assert_eq!(completed[0].1.name.as_ref().as_ref(), "grep");
        assert_eq!(completed[0].1.input.as_value()["q"], "hi");
    }

    #[test]
    fn chat_completions_emits_on_index_switch_and_finish_reason() {
        let frames = [
            (
                None,
                r#"{"id":"cmpl_1","object":"chat.completion.chunk","created":1,"model":"gpt","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"read","arguments":"{\"p\":\"a\"}"}}]},"finish_reason":null}]}"#,
            ),
            (
                None,
                r#"{"id":"cmpl_1","object":"chat.completion.chunk","created":1,"model":"gpt","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c1","type":"function","function":{"name":"read","arguments":"{\"p\":\"b\"}"}}]},"finish_reason":null}]}"#,
            ),
            (
                None,
                r#"{"id":"cmpl_1","object":"chat.completion.chunk","created":1,"model":"gpt","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            ),
            (None, "[DONE]"),
        ];
        let (events, term) = drive_frames(ApiProtocol::OpenAiChatCompletions, &frames);
        assert!(matches!(term, Some(StreamTerminal::Completed(_))));
        let completed: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                SamplerEvent::ToolCallCompleted {
                    tool_index,
                    tool_use,
                    ..
                } => Some((*tool_index, tool_use)),
                _ => None,
            })
            .collect();
        assert_eq!(completed.len(), 2);
        assert_eq!(completed[0].0, 0);
        assert_eq!(completed[0].1.id.as_ref().as_ref(), "c0");
        assert_eq!(completed[1].0, 1);
        assert_eq!(completed[1].1.id.as_ref().as_ref(), "c1");
    }

    #[test]
    fn chat_completions_does_not_emit_truncated_tool_call_on_length_finish() {
        let frames = [
            (
                None,
                r#"{"id":"cmpl_2","object":"chat.completion.chunk","created":1,"model":"gpt","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c0","type":"function","function":{"name":"write","arguments":"{\"p\":\"a"}}]},"finish_reason":"length"}]}"#,
            ),
            (None, "[DONE]"),
        ];
        let (events, term) = drive_frames(ApiProtocol::OpenAiChatCompletions, &frames);
        match term {
            Some(StreamTerminal::Completed(parts)) => {
                assert_eq!(parts.stop_reason, Some(StopReason::MaxTokens));
                assert_eq!(parts.malformed_tool_calls.len(), 1);
                assert_eq!(parts.malformed_tool_calls[0].tool_name.as_str(), "write");
            }
            _ => panic!("expected Completed with StopReason::MaxTokens"),
        }
        let completed_count = events
            .iter()
            .filter(|e| matches!(e, SamplerEvent::ToolCallCompleted { .. }))
            .count();
        assert_eq!(completed_count, 0);
    }
}
