use serde_json::Value;

use crate::macros::{define_open_string_enum, wire_structs};

define_open_string_enum! {
    pub enum ErrorType {
        InvalidRequestError => "invalid_request_error", AuthenticationError => "authentication_error",
        BillingError => "billing_error", PermissionError => "permission_error",
        NotFoundError => "not_found_error", RateLimitError => "rate_limit_error",
        TimeoutError => "timeout_error", ApiError => "api_error", OverloadedError => "overloaded_error",
    }
}

wire_structs! {
    pub struct ErrorObject { #[serde(rename = "type")] error_type: ErrorType, message: String, ? details: Value, }
    pub struct ErrorResponse { #[serde(rename = "type")] ty: String, error: ErrorObject, ? request_id: String, }
}
