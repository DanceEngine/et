use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum};

define_open_string_enum! {
    pub enum ServiceTier { Standard => "standard", Priority => "priority", Batch => "batch", }
    pub enum Speed { Standard => "standard", Fast => "fast", }
    pub enum FallbackCreditNotAppliedReason {
        BodyMismatch => "body_mismatch", ContinuationExcluded => "continuation_excluded",
        ContinuationOnly => "continuation_only", Expired => "expired",
        InvalidTargetModel => "invalid_target_model", NotEnabled => "not_enabled",
        RepriceUnavailable => "reprice_unavailable", TemporarilyUnavailable => "temporarily_unavailable",
        VariantFieldsPresent => "variant_fields_present", WrongOrganization => "wrong_organization",
        WrongPlatform => "wrong_platform", WrongWorkspace => "wrong_workspace",
    }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum FallbackCreditStatus {
        Redeemed,
        NotApplied { reason: FallbackCreditNotAppliedReason, ? remove_to_redeem: Vec<String>, },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum UsageIteration {
        Message {
            #[serde(default)] cache_creation_input_tokens: u64, #[serde(default)] cache_read_input_tokens: u64,
            input_tokens: u64, output_tokens: u64, ? cache_creation: CacheCreation, ? model: String,
        },
        Compaction {
            #[serde(default)] cache_creation_input_tokens: u64, #[serde(default)] cache_read_input_tokens: u64,
            input_tokens: u64, output_tokens: u64, ? cache_creation: CacheCreation,
        },
        AdvisorMessage {
            #[serde(default)] cache_creation_input_tokens: u64, #[serde(default)] cache_read_input_tokens: u64,
            input_tokens: u64, model: String, output_tokens: u64, ? cache_creation: CacheCreation,
        },
        FallbackMessage {
            #[serde(default)] cache_creation_input_tokens: u64, #[serde(default)] cache_read_input_tokens: u64,
            input_tokens: u64, model: String, output_tokens: u64, ? cache_creation: CacheCreation,
        },
    }
}

wire_structs! {
    #[derive(Default)]
    pub struct CacheCreation {
        #[serde(default)] ephemeral_1h_input_tokens: u64, #[serde(default)] ephemeral_5m_input_tokens: u64,
    }

    #[derive(Default)]
    pub struct ServerToolUsage {
        #[serde(default)] web_search_requests: u64, #[serde(default)] web_fetch_requests: u64,
    }

    #[derive(Default)]
    pub struct OutputTokensDetails { #[serde(default)] thinking_tokens: u64, }
    pub struct FallbackCreditUsage { status: FallbackCreditStatus, }

    #[derive(Default)]
    pub struct Usage {
        input_tokens: u64, output_tokens: u64,
        ? cache_creation: CacheCreation, ? cache_creation_input_tokens: u64,
        ? cache_read_input_tokens: u64, ? fallback_credit: FallbackCreditUsage,
        ? inference_geo: String, ? iterations: Vec<UsageIteration>,
        ? output_tokens_details: OutputTokensDetails, ? server_tool_use: ServerToolUsage,
        ? service_tier: ServiceTier, ? speed: Speed,
    }

    #[derive(Default)]
    pub struct MessageDeltaUsage {
        output_tokens: u64,
        ? cache_creation_input_tokens: u64, ? cache_read_input_tokens: u64,
        ? fallback_credit: FallbackCreditUsage, ? input_tokens: u64,
        ? iterations: Vec<UsageIteration>, ? output_tokens_details: OutputTokensDetails,
        ? server_tool_use: ServerToolUsage,
    }

    pub struct CountTokensContextManagementResponse { original_input_tokens: u64, }
    pub struct MessageTokensCount { input_tokens: u64, ? context_management: CountTokensContextManagementResponse, }
}
