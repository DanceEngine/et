use serde::{Deserialize, Serialize};

use crate::macros::{ci_headers, define_open_string_enum, wire_structs};

define_open_string_enum! {
    pub enum MisalignmentErrorType {
        PotentiallyUnintendedDataTransfer => "potentially_unintended_data_transfer",
        PotentiallyUnintendedDataAccess => "potentially_unintended_data_access",
        PotentiallyUnintendedDestructiveActivity => "potentially_unintended_destructive_activity",
        Other => "other",
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ErrorCode {
    Text(String),
    Number(i64),
}

ci_headers! {
    pub struct RetryAfterHeaders("an object of retry-after headers") {
        retry_after => "retry-after",
        retry_after_ms => "retry-after-ms",
        x_ratelimit_reset_requests => "x-ratelimit-reset-requests",
        x_ratelimit_reset_tokens => "x-ratelimit-reset-tokens",
    }
}

wire_structs! {
    pub struct ErrorMisalignmentSteer { message: String, }

    #[derive(Default)]
    pub struct ErrorMisalignment {
        ? detailed_explanation: String, ? error_type: MisalignmentErrorType,
        ? review_target: String, ? steer: ErrorMisalignmentSteer,
    }

    #[derive(Default)]
    pub struct ErrorMetadata { ? error_type: String, ? provider_name: String, ? detail: String, }

    pub struct ErrorObject {
        message: String,
        ? code: ErrorCode, ? param: String, ? #[serde(rename = "type")] error_type: String,
        ? misalignment: ErrorMisalignment, ? metadata: ErrorMetadata, ? headers: RetryAfterHeaders,
    }

    pub struct ErrorResponse { error: ErrorObject, }
}
