//! 协议无关的零拷贝 LLM 请求序列化引擎。

mod anthropic;
mod capacity;
mod common;
mod config;
mod error;
mod fast_json;
mod json_schema;
mod openai_common;
mod openai_completions;
mod openai_responses;

use std::io::Write;

use bytes::Bytes;
use serde::{Serialize, Serializer};

pub use aelita_types::anthropic::CacheControl;
pub use aelita_types::basic_types::{ToolChoice, ToolSpec};
pub use aelita_types::context::Context;
pub use aelita_types::id::{ContainerId, EndpointUrl, MaxOutputTokens, ModelId, ToolName};
pub use aelita_types::prompt::SystemPrompt;
pub use aelita_types::protocol::{ApiProtocol, ReasoningEffort, ReasoningSummary};
pub use config::{
    HostedTool, InferenceConfig, OutputFormat, ReasoningConfig, ReasoningLevel, RequestMode,
    SchemaName, SerializationRequest, ServiceTier, StopSequences, Temperature, TextVerbosity,
    ThinkingBudget, ToolDefSource, ToolDefinition, ToolSchemaRef, ToolsConfig, TopP,
    WebSocketFrame, WebSocketMetadata,
};
pub use error::{ConfigError, SerializationError};

use anthropic::AnthropicView;
use fast_json::FastJsonSerializer;
use openai_completions::OpenAICompletionView;
use openai_responses::OpenAIResponsesView;

#[derive(Clone, Copy)]
pub struct ProtocolRequestView<'a> {
    protocol: ApiProtocol,
    request: &'a SerializationRequest<'a>,
}

impl<'a> ProtocolRequestView<'a> {
    #[must_use]
    pub const fn new(protocol: ApiProtocol, request: &'a SerializationRequest<'a>) -> Self {
        Self { protocol, request }
    }
    #[must_use]
    pub const fn protocol(&self) -> ApiProtocol {
        self.protocol
    }
}

impl Serialize for ProtocolRequestView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.protocol {
            ApiProtocol::OpenAiChatCompletions => {
                OpenAICompletionView { req: self.request }.serialize(serializer)
            }
            ApiProtocol::OpenAiResponses => {
                OpenAIResponsesView { req: self.request }.serialize(serializer)
            }
            ApiProtocol::AnthropicMessages => {
                AnthropicView { req: self.request }.serialize(serializer)
            }
        }
    }
}

impl<'a> SerializationRequest<'a> {
    #[must_use]
    pub const fn view(&'a self, protocol: ApiProtocol) -> ProtocolRequestView<'a> {
        ProtocolRequestView::new(protocol, self)
    }
}

struct TruncateOnDrop<'a> {
    buf: &'a mut Vec<u8>,
    start_len: usize,
    armed: bool,
}

impl Drop for TruncateOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.buf.truncate(self.start_len);
        }
    }
}

pub fn serialize_request(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
) -> Result<Vec<u8>, SerializationError> {
    let mut buf = Vec::with_capacity(capacity::estimate_request_bytes(request));
    serialize_request_into(protocol, request, &mut buf)?;
    Ok(buf)
}

pub fn serialize_request_bytes(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
) -> Result<Bytes, SerializationError> {
    serialize_request(protocol, request).map(Bytes::from)
}

pub fn serialize_request_into(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
    buf: &mut Vec<u8>,
) -> Result<(), SerializationError> {
    let mut guard = TruncateOnDrop {
        start_len: buf.len(),
        buf,
        armed: true,
    };
    let view = ProtocolRequestView::new(protocol, request);
    let mut ser = FastJsonSerializer::new(guard.buf);
    view.serialize(&mut ser)?;
    guard.armed = false;
    Ok(())
}

pub fn serialize_request_to_writer<W: Write>(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
    writer: W,
) -> Result<(), SerializationError> {
    serde_json::to_writer(writer, &ProtocolRequestView::new(protocol, request))?;
    Ok(())
}
