use serde::{Deserialize, Serialize};

use crate::macros::{define_open_string_enum, wire_structs};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorResponseType {
    #[default]
    Error,
}

define_open_string_enum! {
    pub enum ErrorType {
        InvalidRequestError => "invalid_request_error",
        AuthenticationError => "authentication_error",
        BillingError => "billing_error",
        PermissionError => "permission_error",
        NotFoundError => "not_found_error",
        RateLimitError => "rate_limit_error",
        TimeoutError => "timeout_error",
        ApiError => "api_error",
        OverloadedError => "overloaded_error",
    }
}

wire_structs! {
    #[derive(Default)]
    pub struct ErrorDetails {
        ? error_code: String,
    }

    pub struct ErrorObject {
        #[serde(rename = "type")] error_type: ErrorType,
        message: String,
        ? details: ErrorDetails,
    }

    pub struct ErrorResponse {
        #[serde(rename = "type")] ty: ErrorResponseType,
        error: ErrorObject,
        ? request_id: String,
    }
}
