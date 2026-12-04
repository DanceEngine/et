//! `OpenAI` Chat Completions 与 Responses 共享的线协议映射与结构化输出校验。

use serde::ser::Error as SerializeError;

use crate::config::{OutputFormat, ServiceTier};
use crate::json_schema::{validate_openai_strict_schema, validate_root_object_schema};

pub(crate) const fn openai_service_tier_wire(tier: ServiceTier) -> &'static str {
    match tier {
        ServiceTier::Auto => "auto",
        ServiceTier::Standard => "default",
        ServiceTier::Flex => "flex",
        ServiceTier::Priority => "priority",
        ServiceTier::Fast => "fast",
    }
}

pub(crate) fn validate_openai_output_format<E: SerializeError>(
    format: &OutputFormat<'_>,
) -> Result<(), E> {
    match format {
        OutputFormat::Text | OutputFormat::JsonObject => Ok(()),
        OutputFormat::JsonSchema { schema, strict, .. } => {
            if *strict {
                validate_openai_strict_schema(schema)
            } else {
                validate_root_object_schema(schema)
            }
        }
    }
}
