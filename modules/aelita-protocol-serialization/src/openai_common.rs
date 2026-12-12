//! `OpenAI` Chat Completions 与 Responses 共享的线协议映射与结构化输出视图。

use aelita_json::{SchemaDialect, validate_value_strict_schema};
use serde::{Serialize, ser::Error as SerializeError};
use serde_json::Value;

use crate::config::{JsonSchemaFormat, OutputFormat, SchemaName, ServiceTier};

// 原生请求可在流式与普通 HTTP 之间复用。只在需要去掉 stream_options 时
// 借用各字段直接写出，完整解构使新增的协议字段在编译时得到检查。
macro_rules! serialize_http_request {
    ($serializer:expr, $request:expr, $ty:ident, [$($required:ident),*], [$($optional:ident),* $(,)?]) => {{
        if $request.stream == Some(true) || $request.stream_options.is_none() {
            return $request.serialize($serializer);
        }
        use serde::ser::SerializeMap;
        let $ty { $($required,)* $($optional,)* stream_options: _ } = $request;
        let mut body = $serializer.serialize_map(None)?;
        $(body.serialize_entry(stringify!($required), $required)?;)*
        $(
            match $optional {
                Some(value) => body.serialize_entry(stringify!($optional), value)?,
                None => {
                    // 省略未设置的请求字段。
                }
            }
        )*
        body.end()
    }};
}

pub(crate) use serialize_http_request;

// 通用内容只指定断点位置。OpenAI 的有效期由对应请求控制，不能沿用 Messages 的 TTL。
#[derive(Clone, Copy, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum PromptCacheBreakpoint {
    Explicit,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct OpenAiTextPart<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    pub(crate) text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
}

impl<'a> OpenAiTextPart<'a> {
    pub(crate) fn chat(text: &'a str, marked: bool) -> Self {
        Self {
            kind: "text",
            text,
            prompt_cache_breakpoint: marked.then_some(PromptCacheBreakpoint::Explicit),
        }
    }

    pub(crate) fn input(text: &'a str, marked: bool) -> Self {
        Self {
            kind: "input_text",
            text,
            prompt_cache_breakpoint: marked.then_some(PromptCacheBreakpoint::Explicit),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct OpenAiJsonSchemaPayload<'a> {
    pub(crate) name: SchemaName<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<&'a str>,
    pub(crate) schema: &'a Value,
    pub(crate) strict: bool,
}

pub(crate) const fn openai_service_tier_wire(tier: ServiceTier) -> &'static str {
    match tier {
        ServiceTier::Auto => "auto",
        ServiceTier::Standard => "default",
        ServiceTier::Flex => "flex",
        ServiceTier::Scale => "scale",
        ServiceTier::Priority => "priority",
        ServiceTier::Fast => "fast",
        ServiceTier::Ultrafast => "ultrafast",
    }
}

// 缓存路由键按字符计长。截断会让不同会话使用同一个键。
pub(crate) fn validate_prompt_cache_key<E: SerializeError>(key: Option<&str>) -> Result<(), E> {
    if key.is_some_and(|key| key.chars().nth(64).is_some()) {
        return Err(E::custom(
            "OpenAI prompt_cache_key must not exceed 64 characters",
        ));
    }
    Ok(())
}

pub(crate) fn validate_openai_output_format<E: SerializeError>(
    format: &OutputFormat<'_>,
) -> Result<(), E> {
    match format {
        OutputFormat::Text | OutputFormat::JsonObject => Ok(()),
        OutputFormat::JsonSchema(JsonSchemaFormat {
            schema,
            strict: true,
            ..
        }) => validate_value_strict_schema(schema, SchemaDialect::OpenAiStrict).map_err(E::custom),
        OutputFormat::JsonSchema(JsonSchemaFormat {
            schema,
            strict: false,
            ..
        }) => {
            if !schema.is_object() {
                return Err(E::custom(
                    "structured output json_schema root must be a JSON object",
                ));
            }
            Ok(())
        }
    }
}
