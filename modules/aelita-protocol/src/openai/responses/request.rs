use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::macros::{define_open_string_enum, wire_structs};
use crate::openai::utils::ServiceTier;

use super::input::InputItem;
use super::tools::Tool;
use super::types::{
    CyberAccessProgram, PromptCacheMode, PromptCacheRetention, PromptCacheTtl, ReasoningConfig,
    ReasoningContext, ReasoningMode, ReasoningSummaryMode, ResponseConversation, ResponsePrompt,
    ResponseTextConfig, ToolChoice, Truncation,
};

pub const MIN_MAX_OUTPUT_TOKENS: u32 = 16;
pub const MIN_COMPACT_THRESHOLD: u64 = 1000;
pub const MAX_METADATA_ENTRIES: usize = 16;
pub const MAX_METADATA_KEY_LEN: usize = 64;
pub const MAX_METADATA_VALUE_LEN: usize = 512;
pub const MAX_SAFETY_IDENTIFIER_LEN: usize = 128;
pub const MIN_STORAGE_ROUTING_KEY_LEN: usize = 1;
pub const MAX_STORAGE_ROUTING_KEY_LEN: usize = 128;
pub const MAX_TOP_LOGPROBS: u8 = 20;
pub const MAX_CONTAINER_FILE_IDS: usize = 50;
pub const MAX_SHELL_SKILLS: usize = 200;
pub const MIN_TEMPERATURE: f64 = 0.0;
pub const MAX_TEMPERATURE: f64 = 2.0;
pub const MIN_TOP_P: f64 = 0.0;
pub const MAX_TOP_P: f64 = 1.0;

define_open_string_enum! {
    pub enum BackgroundCompletionWindow {
        Soonest => "soonest",
        Hours2 => "2h",
        Hours8 => "8h",
    }

    pub enum ContextManagementType {
        Compaction => "compaction",
    }

    pub enum RequestImageContextCompression {
        Auto => "auto",
        Enabled => "enabled",
        Disabled => "disabled",
    }

    pub enum ResponseIncludable {
        FileSearchCallResults => "file_search_call.results",
        WebSearchCallResults => "web_search_call.results",
        WebSearchCallActionSources => "web_search_call.action.sources",
        MessageInputImageImageUrl => "message.input_image.image_url",
        ComputerCallOutputOutputImageUrl => "computer_call_output.output.image_url",
        CodeInterpreterCallOutputs => "code_interpreter_call.outputs",
        ReasoningEncryptedContent => "reasoning.encrypted_content",
        MessageOutputTextLogprobs => "message.output_text.logprobs",
    }

    pub enum ModerationPolicyMode {
        Score => "score",
        Block => "block",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConversationParam {
    Id(String),
    Object(ResponseConversation),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseInput {
    Text(String),
    Items(Vec<InputItem>),
}

wire_structs! {
    #[derive(Default)]
    pub struct RequestAccessPrograms {
        ? cyber: CyberAccessProgram,
    }

    #[derive(Default)]
    pub struct BackgroundOptions {
        ? completion_window: BackgroundCompletionWindow,
        ? continuation_id: String,
    }

    pub struct ContextManagementEntry {
        #[serde(rename = "type")]
        ty: ContextManagementType,
        ? compact_threshold: u64,
    }

    #[derive(Default)]
    pub struct RequestImageConfig {
        ? context_compression: RequestImageContextCompression,
    }

    pub struct ModerationPolicyRule {
        mode: ModerationPolicyMode,
    }

    #[derive(Default)]
    pub struct RequestModerationPolicy {
        ? input: ModerationPolicyRule,
        ? output: ModerationPolicyRule,
    }

    pub struct RequestModerationConfig {
        model: String,
        ? policy: RequestModerationPolicy,
    }

    #[derive(Default)]
    pub struct RequestPromptCacheOptions {
        ? comparison_response_id: String,
        ? mode: PromptCacheMode,
        ? prewarm: bool,
        ? ttl: PromptCacheTtl,
    }

    #[derive(Default)]
    pub struct StorageRouting {
        ? routing_key: String,
    }

    #[derive(Default)]
    pub struct StreamOptions {
        ? include_obfuscation: bool,
    }

    #[derive(Default)]
    pub struct ResponsesReasoningOptions {
        ? context: ReasoningContext,
        ? generate_summary: ReasoningSummaryMode,
        ? mode: ReasoningMode,
    }
}

wire_structs! {
    @no_eq
    #[derive(Default)]
    pub struct ResponsesRequestOptions {
        ? access_programs: RequestAccessPrograms,
        ? background: bool,
        ? background_options: BackgroundOptions,
        ? context_management: Vec<ContextManagementEntry>,
        ? conversation: ConversationParam,
        ? image: RequestImageConfig,
        ? include: Vec<ResponseIncludable>,
        ? input: ResponseInput,
        ? max_tool_calls: u64,
        ? metadata: BTreeMap<String, String>,
        ? moderation: RequestModerationConfig,
        ? previous_response_id: String,
        ? prompt: ResponsePrompt,
        ? prompt_cache_options: RequestPromptCacheOptions,
        ? prompt_cache_retention: PromptCacheRetention,
        ? reasoning: ResponsesReasoningOptions,
        ? safety_identifier: String,
        ? storage_routing: StorageRouting,
        ? stream_options: StreamOptions,
        ? tool_choice: ToolChoice,
        ? tools: Vec<Tool>,
        ? top_logprobs: u8,
        ? truncation: Truncation,
    }

    #[derive(Default)]
    pub struct CreateResponseRequest {
        ? access_programs: RequestAccessPrograms,
        ? background: bool,
        ? background_options: BackgroundOptions,
        ? context_management: Vec<ContextManagementEntry>,
        ? conversation: ConversationParam,
        ? image: RequestImageConfig,
        ? include: Vec<ResponseIncludable>,
        ? input: ResponseInput,
        ? instructions: String,
        ? max_output_tokens: u32,
        ? max_tool_calls: u64,
        ? metadata: BTreeMap<String, String>,
        ? model: String,
        ? moderation: RequestModerationConfig,
        ? parallel_tool_calls: bool,
        ? previous_response_id: String,
        ? prompt: ResponsePrompt,
        ? prompt_cache_key: String,
        ? prompt_cache_options: RequestPromptCacheOptions,
        ? prompt_cache_retention: PromptCacheRetention,
        ? reasoning: ReasoningConfig,
        ? safety_identifier: String,
        ? service_tier: ServiceTier,
        ? storage_routing: StorageRouting,
        ? store: bool,
        ? stream: bool,
        ? stream_options: StreamOptions,
        ? temperature: f64,
        ? text: ResponseTextConfig,
        ? tool_choice: ToolChoice,
        ? tools: Vec<Tool>,
        ? top_logprobs: u8,
        ? top_p: f64,
        ? truncation: Truncation,
        ? user: String,
    }
}
