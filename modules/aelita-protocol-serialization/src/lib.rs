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
use openai_completions::OpenAICompletionView;
use openai_responses::OpenAIResponsesView;

/// 协议无关的零拷贝请求序列化视图，直接实现 [`Serialize`]。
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
    /// 构造绑定到目标协议枚举的零拷贝 [`Serialize`] 视图。
    #[must_use]
    pub const fn view(&'a self, protocol: ApiProtocol) -> ProtocolRequestView<'a> {
        ProtocolRequestView::new(protocol, self)
    }
}

/// 将统一请求零拷贝直写为 JSON 字节数组（`Vec<u8>`）。
///
/// # Errors
///
/// 当目标协议前置约束校验失败或 JSON 写入出错时返回 [`SerializationError`]。
pub fn serialize_request(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
) -> Result<Vec<u8>, SerializationError> {
    let mut buf = Vec::with_capacity(capacity::estimate_request_bytes(request));
    serialize_request_into(protocol, request, &mut buf)?;
    Ok(buf)
}

/// 将统一请求零拷贝直写为不可变共享字节切片（[`Bytes`]）。
///
/// # Errors
///
/// 当目标协议前置约束校验失败或 JSON 写入出错时返回 [`SerializationError`]。
pub fn serialize_request_bytes(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
) -> Result<Bytes, SerializationError> {
    serialize_request(protocol, request).map(Bytes::from)
}

/// 将统一请求直接写入调用方复用的 `Vec<u8>` 缓冲区；失败时回滚至调用前长度。
/// 当缓冲区容量充足时，全程不产生任何堆分配。
///
/// # Errors
///
/// 当目标协议前置约束校验失败或 JSON 写入出错时返回 [`SerializationError`]，并恢复 `buf` 原始长度。
pub fn serialize_request_into(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
    buf: &mut Vec<u8>,
) -> Result<(), SerializationError> {
    let start_len = buf.len();
    let view = ProtocolRequestView::new(protocol, request);
    let mut ser = fast_json::FastJsonSerializer::new(buf);
    if let Err(err) = view.serialize(&mut ser) {
        buf.truncate(start_len);
        return Err(err.into());
    }
    Ok(())
}

/// 将统一请求直接流式写入任意 [`Write`] 目标。
///
/// # Errors
///
/// 当目标协议前置约束校验失败或底层写入器报错时返回 [`SerializationError`]。
pub fn serialize_request_to_writer<W: Write>(
    protocol: ApiProtocol,
    request: &SerializationRequest<'_>,
    writer: W,
) -> Result<(), SerializationError> {
    let view = ProtocolRequestView::new(protocol, request);
    serde_json::to_writer(writer, &view)?;
    Ok(())
}
