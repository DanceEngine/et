use std::fmt::{self, Formatter};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{IgnoredAny, MapAccess, Visitor},
};

use crate::macros::define_open_string_enum;

define_open_string_enum! {
    pub enum MisalignmentErrorType {
        PotentiallyUnintendedDataTransfer => "potentially_unintended_data_transfer",
        PotentiallyUnintendedDataAccess => "potentially_unintended_data_access",
        PotentiallyUnintendedDestructiveActivity => "potentially_unintended_destructive_activity",
        Other => "other",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorMisalignmentSteer {
    pub message: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorMisalignment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detailed_explanation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<MisalignmentErrorType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer: Option<ErrorMisalignmentSteer>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ErrorCode {
    Text(String),
    Number(i64),
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RetryAfterHeaders {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_ratelimit_reset_requests: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_ratelimit_reset_tokens: Option<String>,
}

impl<'de> Deserialize<'de> for RetryAfterHeaders {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HeadersVisitor;

        impl<'de> Visitor<'de> for HeadersVisitor {
            type Value = RetryAfterHeaders;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object of retry-after headers")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut headers = RetryAfterHeaders::default();
                while let Some(name) = map.next_key::<String>()? {
                    if name.eq_ignore_ascii_case("retry-after") {
                        headers.retry_after = map.next_value()?;
                    } else if name.eq_ignore_ascii_case("retry-after-ms") {
                        headers.retry_after_ms = map.next_value()?;
                    } else if name.eq_ignore_ascii_case("x-ratelimit-reset-requests") {
                        headers.x_ratelimit_reset_requests = map.next_value()?;
                    } else if name.eq_ignore_ascii_case("x-ratelimit-reset-tokens") {
                        headers.x_ratelimit_reset_tokens = map.next_value()?;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(headers)
            }
        }

        deserializer.deserialize_map(HeadersVisitor)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorObject {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misalignment: Option<ErrorMisalignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ErrorMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<RetryAfterHeaders>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorResponse {
    pub error: ErrorObject,
}
