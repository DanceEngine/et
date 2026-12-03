use serde::{Deserialize, Serialize};

use crate::macros::define_open_string_enum;

define_open_string_enum! {
    pub enum ServiceTier {
        Standard => "standard",
        Priority => "priority",
        Batch => "batch",
    }
}

define_open_string_enum! {
    pub enum Speed {
        Standard => "standard",
        Fast => "fast",
    }
}

define_open_string_enum! {
    pub enum FallbackCreditNotAppliedReason {
        BodyMismatch => "body_mismatch",
        ContinuationExcluded => "continuation_excluded",
        ContinuationOnly => "continuation_only",
        Expired => "expired",
        InvalidTargetModel => "invalid_target_model",
        NotEnabled => "not_enabled",
        RepriceUnavailable => "reprice_unavailable",
        TemporarilyUnavailable => "temporarily_unavailable",
        VariantFieldsPresent => "variant_fields_present",
        WrongOrganization => "wrong_organization",
        WrongPlatform => "wrong_platform",
        WrongWorkspace => "wrong_workspace",
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct CacheCreation {
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ServerToolUsage {
    #[serde(default)]
    pub web_search_requests: u64,
    #[serde(default)]
    pub web_fetch_requests: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct OutputTokensDetails {
    #[serde(default)]
    pub thinking_tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FallbackCreditStatus {
    Redeemed,
    NotApplied {
        reason: FallbackCreditNotAppliedReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove_to_redeem: Option<Vec<String>>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FallbackCreditUsage {
    pub status: FallbackCreditStatus,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UsageIteration {
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation: Option<CacheCreation>,
        #[serde(default)]
        cache_creation_input_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        input_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        output_tokens: u64,
    },
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation: Option<CacheCreation>,
        #[serde(default)]
        cache_creation_input_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        input_tokens: u64,
        output_tokens: u64,
    },
    AdvisorMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation: Option<CacheCreation>,
        #[serde(default)]
        cache_creation_input_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        input_tokens: u64,
        model: String,
        output_tokens: u64,
    },
    FallbackMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_creation: Option<CacheCreation>,
        #[serde(default)]
        cache_creation_input_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        input_tokens: u64,
        model: String,
        output_tokens: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_credit: Option<FallbackCreditUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_geo: Option<String>,
    pub input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations: Option<Vec<UsageIteration>>,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<OutputTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ServerToolUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<ServiceTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageDeltaUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_credit: Option<FallbackCreditUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations: Option<Vec<UsageIteration>>,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<OutputTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ServerToolUsage>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct CountTokensContextManagementResponse {
    pub original_input_tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageTokensCount {
    pub input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_management: Option<CountTokensContextManagementResponse>,
}
