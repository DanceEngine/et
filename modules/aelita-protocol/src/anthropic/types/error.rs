use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::define_open_string_enum;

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

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorObject {
    #[serde(rename = "type")]
    pub error_type: ErrorType,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ErrorResponse {
    #[serde(rename = "type")]
    pub ty: String,
    pub error: ErrorObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}
