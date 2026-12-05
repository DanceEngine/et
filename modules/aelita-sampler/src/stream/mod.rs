//! 三协议响应解码分发器、共享流发射器与转换宏。

macro_rules! convert_open_enum {
    ($proto:ident => $types:ident; $($fn_name:ident : $ty:ident { $($v:ident),+ $(,)? });+ $(;)?) => {
        $(fn $fn_name(val: $proto::$ty) -> $types::$ty {
            match val { $($proto::$ty::$v => $types::$ty::$v,)+ $proto::$ty::Unknown(raw) => $types::$ty::Unknown(raw) }
        })+
    };
}

macro_rules! map_struct {
    ($src:ident => $types:ident::$dst:ident { $($f:ident),* $(,)?; $($k:ident : $e:expr),* $(,)? }) => {
        $types::$dst { $($f: $src.$f,)* $($k: $e,)* }
    };
    ($src:ident => $types:ident::$dst:ident { $($f:ident),* $(,)? }) => {
        $types::$dst { $($f: $src.$f,)* }
    };
}

macro_rules! map_enum {
    ($val:expr, $proto:ident => $types:ident, $ty:ident {
        $($v:ident $( { $($f:ident),* $(,)?; $($k:ident : $e:expr),* $(,)? } )?),+ $(,)?
    }) => {
        match $val { $($proto::$ty::$v $( { $($f,)* $($k,)* } )? => $types::$ty::$v $( { $($f,)* $($k: $e,)* } )?,)+ }
    };
}

pub(crate) mod chat_completions;
mod convert_messages;
mod convert_responses;
pub(crate) mod messages;
pub mod metadata;
pub(crate) mod responses;

use aelita_types::basic_types::ToolUse;
use aelita_types::context::{ConversationItem, ReasoningItem};
use aelita_types::id::{ModelId, ProviderMessageId, Timestamp, ToolCallId, ToolName};
use aelita_types::protocol::ApiProtocol;
use serde_json::Value;

use crate::doom_loop::DoomLoopSignal;
use crate::error::TransportError;
use crate::event::{
    CompletedResponse, MalformedToolCall, SamplerEvent, SamplingChannel, StopReason, Usage,
};
use crate::metrics::InferenceLatencyStats;
use crate::request::ProtocolDecodeContext;
use crate::types::RequestId;

pub use metadata::{extract_model_metadata, parse_error_code};

pub(crate) fn map_vec<A, B>(items: Vec<A>, f: impl FnMut(A) -> B) -> Vec<B> {
    items.into_iter().map(f).collect()
}
pub(crate) fn map_opt_vec<A, B>(items: Option<Vec<A>>, f: impl FnMut(A) -> B) -> Option<Vec<B>> {
    items.map(|l| map_vec(l, f))
}

pub(crate) struct StreamEmitter {
    pub(crate) request_id: RequestId,
    first_token_emitted: bool,
    chunk_index: u64,
    pub(crate) message_chunks_emitted: u64,
}

impl StreamEmitter {
    pub(crate) fn new(request_id: RequestId) -> Self {
        Self {
            request_id,
            first_token_emitted: false,
            chunk_index: 0,
            message_chunks_emitted: 0,
        }
    }

    pub(crate) fn mark_first_token(&mut self, events: &mut Vec<SamplerEvent>) {
        if !self.first_token_emitted {
            self.first_token_emitted = true;
            events.push(SamplerEvent::FirstToken {
                request_id: self.request_id,
            });
        }
    }

    pub(crate) fn push_channel(
        &mut self,
        events: &mut Vec<SamplerEvent>,
        channel: SamplingChannel,
        text: String,
    ) {
        self.mark_first_token(events);
        self.push_channel_raw(events, channel, text);
    }

    pub(crate) fn push_channel_raw(
        &mut self,
        events: &mut Vec<SamplerEvent>,
        channel: SamplingChannel,
        text: String,
    ) {
        self.chunk_index = self.chunk_index.saturating_add(1);
        if channel == SamplingChannel::Text {
            self.message_chunks_emitted = self.message_chunks_emitted.saturating_add(1);
        }
        events.push(SamplerEvent::ChannelToken {
            request_id: self.request_id,
            channel,
            text,
            chunk_index: self.chunk_index,
        });
    }

    pub(crate) fn push_response_started(
        &self,
        events: &mut Vec<SamplerEvent>,
        message_id: Option<ProviderMessageId>,
        model: ModelId,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
    ) {
        events.push(SamplerEvent::ResponseStarted {
            request_id: self.request_id,
            message_id,
            model,
            input_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        });
    }

    pub(crate) fn push_usage(&self, events: &mut Vec<SamplerEvent>, usage: Usage) {
        events.push(SamplerEvent::UsageReported {
            request_id: self.request_id,
            usage,
        });
    }

    pub(crate) fn push_tool_delta(
        &mut self,
        events: &mut Vec<SamplerEvent>,
        tool_index: u32,
        id: Option<ToolCallId>,
        name: Option<ToolName>,
        arguments_delta: Option<String>,
    ) {
        self.mark_first_token(events);
        events.push(SamplerEvent::ToolCallDelta {
            request_id: self.request_id,
            tool_index,
            id,
            name,
            arguments_delta,
        });
    }

    pub(crate) fn push_tool_completed(
        &self,
        events: &mut Vec<SamplerEvent>,
        tool_index: u32,
        tool_use: ToolUse,
    ) {
        events.push(SamplerEvent::ToolCallCompleted {
            request_id: self.request_id,
            tool_index,
            tool_use,
        });
    }

    pub(crate) fn push_backend_started(
        &self,
        events: &mut Vec<SamplerEvent>,
        call_id: ToolCallId,
        name: ToolName,
    ) {
        events.push(SamplerEvent::BackendToolCallStarted {
            request_id: self.request_id,
            call_id,
            name,
        });
    }

    pub(crate) fn push_backend_completed(
        &self,
        events: &mut Vec<SamplerEvent>,
        call_id: ToolCallId,
        name: ToolName,
        result: Option<Value>,
    ) {
        events.push(SamplerEvent::BackendToolCallCompleted {
            request_id: self.request_id,
            call_id,
            name,
            result,
        });
    }

    pub(crate) fn push_reasoning(&self, events: &mut Vec<SamplerEvent>, reasoning: ReasoningItem) {
        events.push(SamplerEvent::ReasoningCompleted {
            request_id: self.request_id,
            reasoning,
        });
    }
}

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

pub(crate) struct UnaryDecodeFailure {
    pub(crate) error: TransportError,
    pub(crate) received_usage: Option<Usage>,
}

pub(crate) enum StreamTerminal {
    Completed(Box<CompletedParts>),
    Failed {
        error: TransportError,
        received_usage: Option<Usage>,
    },
}

pub(crate) struct TerminalStep {
    pub(crate) events: Vec<SamplerEvent>,
    pub(crate) terminal: StreamTerminal,
    pub(crate) received_usage: Option<Usage>,
}

pub(crate) enum StreamStep<D> {
    Continue {
        decoder: D,
        events: Vec<SamplerEvent>,
        meaningful_progress: bool,
        content_frame: bool,
    },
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
            Self::ChatCompletions(d) => d.received_usage(),
            Self::Messages(d) => d.received_usage(),
            Self::Responses(d) => d.received_usage(),
        }
    }

    pub(crate) fn push_sse_frame(self, event_name: Option<&str>, data: &[u8]) -> StreamStep<Self> {
        match self {
            Self::ChatCompletions(d) => d
                .push_sse_frame(event_name, data)
                .map_decoder(Self::ChatCompletions),
            Self::Messages(d) => d
                .push_sse_frame(event_name, data)
                .map_decoder(Self::Messages),
            Self::Responses(d) => d
                .push_sse_frame(event_name, data)
                .map_decoder(Self::Responses),
        }
    }

    pub(crate) fn finish_eof(self) -> TerminalStep {
        match self {
            Self::ChatCompletions(d) => d.finish_eof(),
            Self::Messages(d) => d.finish_eof(),
            Self::Responses(d) => d.finish_eof(),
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
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tool_call_completed_tests {
    use super::{ProtocolStreamDecoder, StreamStep, StreamTerminal};
    use crate::event::{SamplerEvent, StopReason};
    use crate::request::ProtocolDecodeContext;
    use crate::types::RequestId;
    use aelita_types::basic_types::ToolUse;
    use aelita_types::id::{ModelId, Timestamp};
    use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
    use std::sync::Arc;

    fn drive(
        protocol: ApiProtocol,
        frames: &[(Option<&str>, &str)],
    ) -> (Vec<SamplerEvent>, StreamTerminal) {
        let ctx = ProtocolDecodeContext {
            protocol,
            model_id: ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
            reasoning_effort: ReasoningEffort::None,
        };
        let mut dec = ProtocolStreamDecoder::new(RequestId::now_v7(), ctx, Timestamp::new(1));
        let mut events = Vec::new();
        for &(ev, data) in frames {
            match dec.push_sse_frame(ev, data.as_bytes()) {
                StreamStep::Continue {
                    decoder,
                    events: batch,
                    ..
                } => {
                    events.extend(batch);
                    dec = decoder;
                }
                StreamStep::Terminal(term) => {
                    events.extend(term.events);
                    return (events, term.terminal);
                }
            }
        }
        let term = dec.finish_eof();
        events.extend(term.events);
        (events, term.terminal)
    }

    fn completed_tools(events: &[SamplerEvent]) -> Vec<(u32, &ToolUse)> {
        events
            .iter()
            .filter_map(|e| match e {
                SamplerEvent::ToolCallCompleted {
                    tool_index,
                    tool_use,
                    ..
                } => Some((*tool_index, tool_use)),
                _ => None,
            })
            .collect()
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
        let (events, term) = drive(ApiProtocol::AnthropicMessages, &frames);
        assert!(matches!(term, StreamTerminal::Completed(_)));
        let tools = completed_tools(&events);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            (
                tools[0].0,
                tools[0].1.id.as_ref().as_ref(),
                tools[0].1.name.as_ref().as_ref()
            ),
            (0, "call_1", "read_file")
        );
        assert_eq!(tools[0].1.input.as_value()["path"], "a.rs");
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
        let (events, term) = drive(ApiProtocol::OpenAiResponses, &frames);
        assert!(matches!(term, StreamTerminal::Completed(_)));
        let tools = completed_tools(&events);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            (
                tools[0].0,
                tools[0].1.id.as_ref().as_ref(),
                tools[0].1.name.as_ref().as_ref()
            ),
            (0, "call_r1", "grep")
        );
        assert_eq!(tools[0].1.input.as_value()["q"], "hi");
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
        let (events, term) = drive(ApiProtocol::OpenAiChatCompletions, &frames);
        assert!(matches!(term, StreamTerminal::Completed(_)));
        let tools = completed_tools(&events);
        assert_eq!(tools.len(), 2);
        assert_eq!((tools[0].0, tools[0].1.id.as_ref().as_ref()), (0, "c0"));
        assert_eq!((tools[1].0, tools[1].1.id.as_ref().as_ref()), (1, "c1"));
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
        let (events, term) = drive(ApiProtocol::OpenAiChatCompletions, &frames);
        match term {
            StreamTerminal::Completed(parts) => {
                assert_eq!(parts.stop_reason, Some(StopReason::MaxTokens));
                assert_eq!(parts.malformed_tool_calls.len(), 1);
                assert_eq!(parts.malformed_tool_calls[0].tool_name.as_str(), "write");
            }
            StreamTerminal::Failed { .. } => {
                panic!("expected Completed with StopReason::MaxTokens")
            }
        }
        assert!(completed_tools(&events).is_empty());
    }
}
