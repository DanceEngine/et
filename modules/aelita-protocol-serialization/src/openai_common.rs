//! `OpenAI` Chat Completions 与 Responses 共享的线协议映射与结构化输出视图。

use serde::{Serialize, ser::Error as SerializeError};
use serde_json::Value;

use crate::config::{JsonSchemaFormat, OutputFormat, SchemaName, ServiceTier};
use crate::json_schema::{SchemaDialect, validate_value_strict_schema};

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

pub(crate) fn validate_openai_output_format<E: SerializeError>(
    format: &OutputFormat<'_>,
) -> Result<(), E> {
    match format {
        OutputFormat::Text | OutputFormat::JsonObject => Ok(()),
        OutputFormat::JsonSchema(JsonSchemaFormat {
            schema,
            strict: true,
            ..
        }) => validate_value_strict_schema(schema, SchemaDialect::OpenAiStrict),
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
