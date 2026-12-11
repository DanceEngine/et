use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::macros::{define_open_string_enum, wire_structs};
pub use crate::openai::responses::tools::WireNumber;

use super::input::{ChatCompletionMessageParam, TextOrParts};
use super::tools::{
    ChatCompletionTool, ChatCompletionToolChoice, ChatResponseFormat, LegacyFunctionCallOption,
    LegacyFunctionDefinition,
};

pub const MIN_MESSAGES: usize = 1;
pub const MAX_FUNCTIONS: usize = 128;
pub const MAX_TOOL_NAME_LEN: usize = 64;
pub const MAX_SCHEMA_NAME_LEN: usize = 64;
pub const MIN_PENALTY: f64 = -2.0;
pub const MAX_PENALTY: f64 = 2.0;
pub const MIN_LOGIT_BIAS: f64 = -100.0;
pub const MAX_LOGIT_BIAS: f64 = 100.0;
pub const MAX_METADATA_ENTRIES: usize = 16;
pub const MAX_METADATA_KEY_LEN: usize = 64;
pub const MAX_METADATA_VALUE_LEN: usize = 512;
pub const MIN_CHOICES_N: u16 = 1;
pub const MAX_CHOICES_N: u16 = 128;
pub const MAX_PROMPT_CACHE_BREAKPOINTS_MATCHED: usize = 80;
pub const MAX_SAFETY_IDENTIFIER_LEN: usize = 128;
pub const MAX_STOP_SEQUENCES: usize = 4;
pub const MIN_TEMPERATURE: f64 = 0.0;
pub const MAX_TEMPERATURE: f64 = 2.0;
pub const MAX_TOP_LOGPROBS: u8 = 20;
pub const MIN_TOP_P: f64 = 0.0;
pub const MAX_TOP_P: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioOutputFormat {
    Wav,
    Aac,
    Mp3,
    Flac,
    Opus,
    Pcm16,
}

define_open_string_enum! {
    pub enum BuiltInVoice {
        Alloy => "alloy",
        Ash => "ash",
        Ballad => "ballad",
        Coral => "coral",
        Echo => "echo",
        Fable => "fable",
        Nova => "nova",
        Onyx => "onyx",
        Sage => "sage",
        Shimmer => "shimmer",
        Verse => "verse",
        Marin => "marin",
        Cedar => "cedar",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AudioVoice {
    Named(BuiltInVoice),
    Custom(CustomVoiceRef),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatModality {
    Text,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatModerationPolicyMode {
    Score,
    Block,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionContentType {
    #[default]
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatPromptCacheMode {
    Implicit,
    Explicit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChatPromptCacheTtl {
    #[serde(rename = "30m")]
    Minutes30,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChatPromptCacheRetention {
    #[serde(rename = "in_memory")]
    InMemory,
    #[serde(rename = "24h")]
    Hours24,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatServiceTier {
    Auto,
    Default,
    Flex,
    Scale,
    Priority,
    Fast,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopParam {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatVerbosity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchContextSize {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchUserLocationType {
    #[default]
    Approximate,
}

wire_structs! {
    #[derive(Hash)]
    #[serde(deny_unknown_fields)]
    pub struct CustomVoiceRef {
        id: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionAudioParam {
        format: AudioOutputFormat,
        voice: AudioVoice,
    }

    #[derive(Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ChatModerationPolicyRule {
        mode: ChatModerationPolicyMode,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ChatModerationPolicy {
        ? input: ChatModerationPolicyRule,
        ? output: ChatModerationPolicyRule,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatModerationConfig {
        model: String,
        ? policy: ChatModerationPolicy,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionPredictionContent {
        #[serde(rename = "type")] ty: PredictionContentType,
        content: TextOrParts,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ChatPromptCacheOptions {
        ? mode: ChatPromptCacheMode,
        ? ttl: ChatPromptCacheTtl,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionStreamOptions {
        ? include_obfuscation: bool,
        ? include_usage: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebSearchApproximateLocation {
        ? city: String,
        ? country: String,
        ? region: String,
        ? timezone: String,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebSearchUserLocation {
        #[serde(rename = "type")] ty: WebSearchUserLocationType,
        approximate: WebSearchApproximateLocation,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebSearchOptions {
        ? search_context_size: WebSearchContextSize,
        ? user_location: WebSearchUserLocation,
    }
}

wire_structs! {
    @no_eq
    #[serde(deny_unknown_fields)]
    pub struct CreateChatCompletionRequest {
        messages: Vec<ChatCompletionMessageParam>,
        model: String,
        ? audio: ChatCompletionAudioParam,
        ? frequency_penalty: WireNumber,
        ? function_call: LegacyFunctionCallOption,
        ? functions: Vec<LegacyFunctionDefinition>,
        ? logit_bias: BTreeMap<String, WireNumber>,
        ? logprobs: bool,
        ? max_completion_tokens: u64,
        ? max_tokens: u64,
        ? metadata: BTreeMap<String, String>,
        ? modalities: Vec<ChatModality>,
        ? moderation: ChatModerationConfig,
        ? n: u16,
        ? parallel_tool_calls: bool,
        ? prediction: ChatCompletionPredictionContent,
        ? presence_penalty: WireNumber,
        ? prompt_cache_key: String,
        ? prompt_cache_options: ChatPromptCacheOptions,
        ? prompt_cache_retention: ChatPromptCacheRetention,
        ? reasoning_effort: ChatReasoningEffort,
        ? response_format: ChatResponseFormat,
        ? safety_identifier: String,
        ? seed: i64,
        ? service_tier: ChatServiceTier,
        ? stop: StopParam,
        ? store: bool,
        ? stream: bool,
        ? stream_options: ChatCompletionStreamOptions,
        ? temperature: WireNumber,
        ? tool_choice: ChatCompletionToolChoice,
        ? tools: Vec<ChatCompletionTool>,
        ? top_logprobs: u8,
        ? top_p: WireNumber,
        ? user: String,
        ? verbosity: ChatVerbosity,
        ? web_search_options: WebSearchOptions,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionRequestOptions {
        ? messages: Vec<ChatCompletionMessageParam>,
        ? audio: ChatCompletionAudioParam,
        ? frequency_penalty: WireNumber,
        ? function_call: LegacyFunctionCallOption,
        ? functions: Vec<LegacyFunctionDefinition>,
        ? logit_bias: BTreeMap<String, WireNumber>,
        ? logprobs: bool,
        ? max_tokens: u64,
        ? metadata: BTreeMap<String, String>,
        ? modalities: Vec<ChatModality>,
        ? moderation: ChatModerationConfig,
        ? n: u16,
        ? parallel_tool_calls: bool,
        ? prediction: ChatCompletionPredictionContent,
        ? presence_penalty: WireNumber,
        ? prompt_cache_key: String,
        ? prompt_cache_options: ChatPromptCacheOptions,
        ? prompt_cache_retention: ChatPromptCacheRetention,
        ? reasoning_effort: ChatReasoningEffort,
        ? response_format: ChatResponseFormat,
        ? safety_identifier: String,
        ? seed: i64,
        ? service_tier: ChatServiceTier,
        ? stop: StopParam,
        ? store: bool,
        ? stream_options: ChatCompletionStreamOptions,
        ? temperature: WireNumber,
        ? tool_choice: ChatCompletionToolChoice,
        ? tools: Vec<ChatCompletionTool>,
        ? top_logprobs: u8,
        ? top_p: WireNumber,
        ? user: String,
        ? verbosity: ChatVerbosity,
        ? web_search_options: WebSearchOptions,
    }
}
