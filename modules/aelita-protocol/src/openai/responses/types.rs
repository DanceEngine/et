use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{
    define_open_string_enum, deserialize_null_default, wire_structs, wire_tagged_enum,
};
use crate::openai::errors::{ErrorMisalignment, RetryAfterHeaders};
use crate::openai::utils::Moderation;

pub use super::events::*;
pub use super::items::*;
pub use crate::openai::utils::ServiceTier;

define_open_string_enum! {
    pub enum IncompleteReason {
        MaxOutputTokens => "max_output_tokens", MaxMessages => "max_messages",
        ContentFilter => "content_filter", Steered => "steered",
    }

    pub enum ReasoningEffort {
        None => "none", Minimal => "minimal", Low => "low", Medium => "medium",
        High => "high", Xhigh => "xhigh", Max => "max",
    }

    pub enum Truncation { Auto => "auto", Disabled => "disabled", }
    pub enum ToolChoiceMode { None => "none", Auto => "auto", Required => "required", }

    pub enum PromptCacheMissReason {
        ModelChanged => "model_changed", PromptCacheKeyChanged => "prompt_cache_key_changed",
        ToolsChanged => "tools_changed", TextFormatChanged => "text_format_changed",
        ReasoningEffortChanged => "reasoning_effort_changed", VerbosityChanged => "verbosity_changed",
        ContextCompacted => "context_compacted", InputChanged => "input_changed",
        ServiceTierChanged => "service_tier_changed",
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Completed,
    Failed,
    InProgress,
    Cancelled,
    Queued,
    Incomplete,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ResponseInstructions {
    Text(String),
    Items(Vec<Value>),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ToolChoice {
    Mode(ToolChoiceMode),
    Specific(SpecificToolChoice),
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum SpecificToolChoice {
        AllowedTools { mode: String, tools: Vec<Value>, },
        Function { name: String, },
        Mcp { server_label: String, ? name: String, },
        Custom { name: String, },
        ApplyPatch, Shell, ProgrammaticToolCalling, FileSearch, WebSearchPreview,
        #[serde(rename = "web_search_preview_2025_03_11")]
        WebSearchPreview20250311,
        Computer, ComputerUsePreview, ComputerUse, ImageGeneration, CodeInterpreter,
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum PromptCacheDiagnostics {
        CacheHit,
        CacheMiss {
            cache_missed_tokens: u64, reason: PromptCacheMissReason,
            ? comparison_reusable_tokens: u64,
        },
        ComparisonResponseNotFound, Unavailable,
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ResponseTextFormat {
        Text, JsonObject,
        JsonSchema { name: String, schema: Value, ? description: String, ? strict: bool, },
    }
}

wire_structs! {
    pub struct ResponseError {
        code: String, message: String,
        ? misalignment: ErrorMisalignment, ? param: String,
        ? #[serde(rename = "type")] error_type: String, ? headers: RetryAfterHeaders,
    }

    #[derive(Default)]
    pub struct IncompleteDetails { ? reason: IncompleteReason, }

    #[derive(Default)]
    pub struct CacheWriteTokensDetails {
        #[serde(default)] ttl_12h_tokens: u64, #[serde(default)] ttl_30m_tokens: u64,
    }

    #[derive(Default)]
    pub struct InputTokensDetails {
        #[serde(default)] cached_tokens: u64, #[serde(default)] cache_write_tokens: u64,
        ? cache_write_tokens_details: CacheWriteTokensDetails,
    }

    #[derive(Default)]
    pub struct OutputTokensDetails { #[serde(default)] reasoning_tokens: u64, }

    #[derive(Default)]
    pub struct ResponseUsage {
        #[serde(default)] input_tokens: u64, #[serde(default)] output_tokens: u64,
        #[serde(default)] total_tokens: u64,
        ? input_tokens_details: InputTokensDetails, ? output_tokens_details: OutputTokensDetails,
    }

    pub struct AccessPrograms { cyber: String, }
    pub struct ResponseConversation { id: String, }
    pub struct ResponseImageConfig { context_compression: String, }
    pub struct ResponseInputTransformation {
        id: String, action: String, reason: String, #[serde(rename = "type")] ty: String,
    }
    pub struct ResponsePrompt { id: String, ? variables: BTreeMap<String, Value>, ? version: String, }
    pub struct PromptCacheOptions { mode: String, ttl: String, ? comparison_response_id: String, }

    #[derive(Default)]
    pub struct ReasoningConfig {
        ? context: String, ? effort: ReasoningEffort, ? generate_summary: String,
        ? mode: String, ? summary: String,
    }

    #[derive(Default)]
    pub struct ResponseTextConfig { ? format: ResponseTextFormat, ? verbosity: String, }

    #[derive(Default)]
    pub struct ImageGenTokenBreakdown { #[serde(default)] image_tokens: u64, #[serde(default)] text_tokens: u64, }

    #[derive(Default)]
    pub struct ImageGenCachedTokensDetails {
        #[serde(default)] cached_image_tokens: u64, #[serde(default)] cached_text_tokens: u64,
    }

    #[derive(Default)]
    pub struct ImageGenToolUsage {
        input_tokens: u64, input_tokens_details: ImageGenTokenBreakdown,
        output_tokens: u64, total_tokens: u64,
        ? cached_tokens: u64, ? cached_tokens_details: ImageGenCachedTokensDetails,
        ? output_tokens_details: ImageGenTokenBreakdown,
    }

    #[derive(Default)]
    pub struct WebSearchToolUsage { num_requests: u64, }

    #[derive(Default)]
    pub struct ResponseToolUsage { ? image_gen: ImageGenToolUsage, ? web_search: WebSearchToolUsage, }
}

wire_structs! {
    @no_eq
    pub struct Response {
        id: String,
        #[serde(default)] status: ResponseStatus,
        #[serde(default, deserialize_with = "deserialize_null_default")] output: Vec<OutputItem>,
        #[serde(default, deserialize_with = "deserialize_null_default")] tools: Vec<Value>,
        ? object: String, ? created_at: u64, ? completed_at: u64, ? model: String,
        ? output_text: String, ? usage: ResponseUsage, ? error: ResponseError,
        ? incomplete_details: IncompleteDetails, ? instructions: ResponseInstructions,
        ? metadata: BTreeMap<String, String>, ? parallel_tool_calls: bool,
        ? temperature: f64, ? top_p: f64, ? top_logprobs: u32,
        ? max_output_tokens: u64, ? max_tool_calls: u64, ? tool_choice: ToolChoice,
        ? background: bool, ? conversation: ResponseConversation,
        ? previous_response_id: String, ? prompt: ResponsePrompt,
        ? prompt_cache_diagnostics: PromptCacheDiagnostics, ? prompt_cache_key: String,
        ? prompt_cache_options: PromptCacheOptions, ? prompt_cache_retention: String,
        ? reasoning: ReasoningConfig, ? safety_identifier: String,
        ? service_tier: ServiceTier, ? store: bool, ? text: ResponseTextConfig,
        ? truncation: Truncation, ? user: String, ? access_programs: AccessPrograms,
        ? image: ResponseImageConfig, ? input_transformations: Vec<ResponseInputTransformation>,
        ? moderation: Moderation, ? tool_usage: ResponseToolUsage, ? end_turn: bool,
    }

    pub struct CompactedResponse {
        id: String, created_at: u64, object: String,
        #[serde(default, deserialize_with = "deserialize_null_default")] output: Vec<OutputItem>,
        usage: ResponseUsage,
        ? image: ResponseImageConfig, ? safety_identifier: String, ? service_tier: ServiceTier,
    }
}
