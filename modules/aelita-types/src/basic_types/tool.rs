//! 通用工具定义、工具选择、工具调用与工具结果原语。

use std::borrow::Cow;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde::de::IgnoredAny;
use serde_json::Value;

use crate::anthropic::CacheControl;
use crate::id::{ToolCallId, ToolName};

use super::file::File;
use super::image::{Image, ImageMediaType};
use super::text::Text;

/// 结构化工具输入参数（JSON 值透明封装）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolInput(pub Value);

impl ToolInput {
    #[must_use]
    pub fn new(value: Value) -> Self {
        Self(value)
    }

    /// 尝试从 JSON 字符串解析工具输入；若非法 JSON 则回退为空对象 `{}`。
    #[must_use]
    pub fn from_json_str_or_empty(raw: &str) -> Self {
        serde_json::from_str::<Value>(raw)
            .map(Self)
            .unwrap_or_else(|_| Self(Value::Object(serde_json::Map::new())))
    }

    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

/// 校验工具参数 JSON 字符串是否合法；非法时返回安全占位 `"{}"` 以避免上游协议 400。
#[must_use]
pub fn sanitize_tool_arguments(arguments: &str) -> Cow<'_, str> {
    if serde_json::from_str::<IgnoredAny>(arguments).is_ok() {
        Cow::Borrowed(arguments)
    } else {
        Cow::Borrowed("{}")
    }
}

/// 模型发起的客户端工具调用。
///
/// 同时持有结构化 `input`（供本地工具执行与 Anthropic 回传）与可选 `raw_arguments`
/// （原样保留 OpenAI 下发的 JSON 参数文本，用于字节级稳定的前缀 KV-Cache 回放）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUse {
    pub id: ToolCallId,
    pub name: ToolName,
    pub input: ToolInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_arguments: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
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

    #[must_use]
    pub fn with_raw_arguments(mut self, raw_arguments: impl Into<Arc<str>>) -> Self {
        self.raw_arguments = Some(raw_arguments.into());
        self
    }

    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    #[must_use]
    pub fn new_with_default_cache(id: ToolCallId, name: ToolName, input: ToolInput) -> Self {
        Self::new(id, name, input).with_cache_control(CacheControl::ephemeral())
    }

    /// 返回用于 OpenAI 协议回传的合法 JSON 参数字符串。
    /// 优先复用合法的 `raw_arguments` 保持字节稳定；若不存在或非法则序列化 `input` 或兜底 `"{}"`。
    #[must_use]
    pub fn wire_arguments(&self) -> Cow<'_, str> {
        if let Some(raw) = self.raw_arguments.as_deref()
            && serde_json::from_str::<IgnoredAny>(raw).is_ok()
        {
            return Cow::Borrowed(raw);
        }
        serde_json::to_string(&self.input.0)
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed("{}"))
    }
}

/// 发往模型的工具声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: ToolName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Arc<str>>,
    pub parameters: Value,
}

/// 跨协议工具选择策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Function { name: ToolName },
}

/// 工具调用未执行的原因来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDenialSource {
    /// 用户明确拒绝了权限请求。
    User,
    /// Agent hook 阻止了工具调用。
    Hook,
    /// 权限策略拒绝了工具调用。
    PermissionCheck,
    /// 权限请求在得到答复前被取消或关闭。
    Cancelled,
}

impl ToolDenialSource {
    #[must_use]
    pub fn format_message(self, why: &str) -> String {
        match self {
            Self::User => format!("Tool execution was denied by the user: {why}"),
            Self::Hook => format!("Tool execution was blocked by an agent hook: {why}"),
            Self::PermissionCheck => {
                format!("Tool execution was denied by the permission policy: {why}")
            }
            Self::Cancelled => {
                format!("Tool execution was cancelled before it started: {why}")
            }
        }
    }
}

/// 工具执行输出单个内容块（支持文本、图片、文件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ToolExecOutput {
    Text(Text),
    Image(Image),
    File(File),
}

impl ToolExecOutput {
    #[must_use]
    pub fn text(result: impl Into<Arc<str>>, cache_control: Option<CacheControl>) -> Self {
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
        cache_control: Option<CacheControl>,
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
            Some(CacheControl::ephemeral()),
        ))
    }

    #[must_use]
    pub fn file(file: File) -> Self {
        Self::File(file)
    }
}

/// 本地工具执行结果载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResult {
    pub tool_use_id: ToolCallId,
    pub content: Vec<ToolExecOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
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
        Self {
            tool_use_id,
            content: vec![ToolExecOutput::text(source.format_message(why), None)],
            is_error: Some(true),
            cache_control: None,
        }
    }

    #[must_use]
    pub fn with_cache_control(mut self, cache_control: CacheControl) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for item in &self.content {
            if let ToolExecOutput::Text(text) = item {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text.as_str());
            }
        }
        out
    }

    #[must_use]
    pub fn has_images(&self) -> bool {
        self.content
            .iter()
            .any(|item| matches!(item, ToolExecOutput::Image(_)))
    }
}
