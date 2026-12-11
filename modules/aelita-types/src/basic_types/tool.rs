//! 通用工具定义、工具选择、工具调用与工具结果原语。

use std::borrow::Cow;
use std::sync::Arc;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use aelita_protocol::anthropic::types::tools::CacheControlEphemeral;
use crate::id::{ToolCallId, ToolName};
use crate::macros::{impl_with_opt, join_non_empty, wire_structs};

use super::{File, Image, ImageMediaType, Text};

/// 结构化工具输入参数（`Arc<Value>` JSON 值透明封装，`Clone` 为 O(1) 引用计数递增）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolInput(Arc<Value>);

impl ToolInput {
    #[must_use]
    pub fn new(value: Value) -> Self {
        Self(Arc::new(value))
    }

    #[must_use]
    pub fn from_arc(value: Arc<Value>) -> Self {
        Self(value)
    }

    #[must_use]
    pub fn from_json_str_or_empty(raw: &str) -> Self {
        serde_json::from_str::<Value>(raw)
            .map(Self::new)
            .unwrap_or_else(|_| Self::new(Value::Object(Map::new())))
    }

    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.0
    }

    #[must_use]
    pub fn as_arc(&self) -> &Arc<Value> {
        &self.0
    }

    #[must_use]
    pub fn into_value(self) -> Value {
        Arc::unwrap_or_clone(self.0)
    }

    pub fn make_mut(&mut self) -> &mut Value {
        Arc::make_mut(&mut self.0)
    }
}

/// 校验工具参数 JSON 字符串是否合法；非法时返回安全占位 `"{}"`。
#[must_use]
pub fn sanitize_tool_arguments(arguments: &str) -> Cow<'_, str> {
    if serde_json::from_str::<IgnoredAny>(arguments).is_ok() {
        Cow::Borrowed(arguments)
    } else {
        Cow::Borrowed("{}")
    }
}

wire_structs! {
    pub struct ToolUse {
        pub id: ToolCallId, pub name: ToolName, pub input: ToolInput,
        pub raw_arguments?: Arc<str>, pub cache_control?: CacheControlEphemeral,
    }
    pub struct ToolSpec { pub name: ToolName, pub description?: Arc<str>, pub parameters: Value }
    pub struct ToolCallResult {
        pub tool_use_id: ToolCallId, pub content: Vec<ToolExecOutput>,
        pub is_error?: bool, pub cache_control?: CacheControlEphemeral,
    }
}

impl ToolUse {
    #[must_use]
    pub fn new(id: ToolCallId, name: ToolName, input: ToolInput) -> Self {
        Self {
            id,
            name,
            input,
            raw_arguments: None,
            cache_control: None,
        }
    }

    impl_with_opt! {
        with_raw_arguments => raw_arguments: into Arc<str>;
        with_cache_control => cache_control: CacheControlEphemeral;
    }

    #[must_use]
    pub fn new_with_default_cache(id: ToolCallId, name: ToolName, input: ToolInput) -> Self {
        Self::new(id, name, input).with_cache_control(CacheControlEphemeral::ephemeral())
    }

    #[must_use]
    pub fn wire_arguments(&self) -> Cow<'_, str> {
        if let Some(raw) = self.raw_arguments.as_deref()
            && serde_json::from_str::<IgnoredAny>(raw).is_ok()
        {
            return Cow::Borrowed(raw);
        }
        serde_json::to_string(self.input.as_value())
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed("{}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Function { name: ToolName },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDenialSource {
    User,
    Hook,
    PermissionCheck,
    Cancelled,
}

impl ToolDenialSource {
    #[must_use]
    pub fn format_message(self, why: &str) -> String {
        let prefix = match self {
            Self::User => "Tool execution was denied by the user",
            Self::Hook => "Tool execution was blocked by an agent hook",
            Self::PermissionCheck => "Tool execution was denied by the permission policy",
            Self::Cancelled => "Tool execution was cancelled before it started",
        };
        format!("{prefix}: {why}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ToolExecOutput {
    Text(Text),
    Image(Image),
    File(File),
}

impl ToolExecOutput {
    #[must_use]
    pub fn text(result: impl Into<Arc<str>>, cache_control: Option<CacheControlEphemeral>) -> Self {
        Self::Text(Text::new(result, cache_control))
    }
    #[must_use]
    pub fn text_default_cache(result: impl Into<Arc<str>>) -> Self {
        Self::Text(Text::with_ephemeral_cache(result))
    }
    #[must_use]
    pub fn base64_image(
        data: impl Into<Arc<str>>,
        media_type: ImageMediaType,
        cache_control: Option<CacheControlEphemeral>,
    ) -> Self {
        Self::Image(Image::base64(data, media_type, cache_control))
    }
    #[must_use]
    pub fn base64_image_default_cache(
        data: impl Into<Arc<str>>,
        media_type: ImageMediaType,
    ) -> Self {
        Self::Image(Image::base64(
            data,
            media_type,
            Some(CacheControlEphemeral::ephemeral()),
        ))
    }
    #[must_use]
    pub fn file(file: File) -> Self {
        Self::File(file)
    }
}

impl ToolCallResult {
    #[must_use]
    pub fn ok_text(tool_use_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self {
            tool_use_id,
            content: vec![ToolExecOutput::text(content, None)],
            is_error: None,
            cache_control: None,
        }
    }
    #[must_use]
    pub fn error_text(tool_use_id: ToolCallId, content: impl Into<Arc<str>>) -> Self {
        Self {
            tool_use_id,
            content: vec![ToolExecOutput::text(content, None)],
            is_error: Some(true),
            cache_control: None,
        }
    }
    #[must_use]
    pub fn deny(tool_use_id: ToolCallId, source: ToolDenialSource, why: &str) -> Self {
        Self::error_text(tool_use_id, source.format_message(why))
    }
    impl_with_opt! { with_cache_control => cache_control: CacheControlEphemeral; }
    #[must_use]
    pub fn text_content(&self) -> String {
        join_non_empty(self.content.iter().filter_map(|item| match item {
            ToolExecOutput::Text(text) => Some(text.as_str()),
            _ => None,
        }))
    }
    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|item| matches!(item, ToolExecOutput::Image(_)))
    }
}
