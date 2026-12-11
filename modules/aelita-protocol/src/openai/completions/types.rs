use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::macros::{
    define_open_string_enum, deserialize_null_default, wire_structs, wire_tagged_enum,
};
pub use crate::openai::utils::ServiceTier;
use crate::openai::utils::{Moderation, first_non_empty_reasoning};

macro_rules! define_object_literal {
    ($( $vis:vis enum $name:ident { $variant:ident => $wire:literal } )+) => {
        $(
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
            $vis enum $name {
                #[default]
                #[serde(rename = $wire)]
                $variant,
            }

            impl $name {
                #[must_use]
                pub const fn as_str(self) -> &'static str {
                    $wire
                }
            }
        )+
    };
}

define_object_literal! {
    pub enum ChatCompletionObject { ChatCompletion => "chat.completion" }
    pub enum ChatCompletionChunkObject { ChatCompletionChunk => "chat.completion.chunk" }
    pub enum ChatCompletionDeletedObject { ChatCompletionDeleted => "chat.completion.deleted" }
    pub enum AssistantRole { Assistant => "assistant" }
}

define_open_string_enum! {
    pub enum FinishReason {
        Stop => "stop", Length => "length", ToolCalls => "tool_calls",
        ContentFilter => "content_filter", FunctionCall => "function_call",
    }

    pub enum Role {
        System => "system", User => "user", Assistant => "assistant",
        Tool => "tool", Function => "function", Developer => "developer",
    }

    pub enum ToolCallType {
        Function => "function",
        Custom => "custom",
    }
}

wire_structs! {
    @no_eq
    pub struct ChatCompletionStreamResponse {
        id: String, choices: Vec<ChatChoiceStream>, created: u64, model: String,
        ? moderation: Moderation, ? obfuscation: String, ? service_tier: ServiceTier,
        ? system_fingerprint: String, ? object: ChatCompletionChunkObject, ? usage: CompletionUsage,
    }

    pub struct ChatChoiceStream {
        index: u32, delta: ChatCompletionStreamResponseDelta,
        ? logprobs: ChoiceLogprobs, ? finish_reason: FinishReason,
    }

    pub struct ChatCompletionResponse {
        id: String, object: ChatCompletionObject, created: u64, model: String, choices: Vec<ChatChoice>,
        ? usage: CompletionUsage, ? metadata: BTreeMap<String, String>, ? moderation: Moderation,
        ? system_fingerprint: String, ? service_tier: ServiceTier,
    }

    pub struct ChatChoice {
        index: u32, message: ChatCompletionMessage,
        ? logprobs: ChoiceLogprobs, ? finish_reason: FinishReason,
    }

    #[derive(Default)]
    pub struct ChoiceLogprobs {
        ? content: Vec<ChatCompletionTokenLogprob>, ? refusal: Vec<ChatCompletionTokenLogprob>,
    }

    pub struct ChatCompletionTokenLogprob {
        token: String, logprob: f64,
        #[serde(default, deserialize_with = "deserialize_null_default")] top_logprobs: Vec<TopLogprob>,
        ? bytes: Vec<u8>,
    }

    pub struct TopLogprob { token: String, logprob: f64, ? bytes: Vec<u8>, }
}

wire_structs! {
    #[derive(Default)]
    pub struct ChatCompletionStreamResponseDelta {
        ? content: String, ? role: Role, ? refusal: String,
        ? annotations: Vec<ChatCompletionAnnotation>,
        ? tool_calls: Vec<ChatCompletionMessageToolCallChunk>,
        ? audio: AudioDelta, ? function_call: FunctionCallStream,
        ? reasoning_content: String, ? reasoning: String, ? reasoning_text: String,
    }

    pub struct ChatCompletionMessageToolCallChunk {
        index: u32, ? id: String, ? function: FunctionChunk,
        ? custom: CustomToolCallChunk, ? r#type: ToolCallType,
    }

    pub struct FunctionChunk { ? arguments: String, ? name: String, }
    pub struct CustomToolCallChunk { ? input: String, ? name: String, }

    #[derive(Default)]
    pub struct PromptTokensDetails {
        ? audio_tokens: u64, ? cached_tokens: u64, ? cache_write_tokens: u64,
        ? image_tokens: u64, ? text_tokens: u64,
    }

    #[derive(Default)]
    pub struct CompletionTokensDetails {
        ? accepted_prediction_tokens: u64, ? audio_tokens: u64, ? reasoning_tokens: u64,
        ? rejected_prediction_tokens: u64, ? text_tokens: u64,
    }

    #[derive(Default)]
    pub struct CompletionUsage {
        completion_tokens: u64, prompt_tokens: u64, total_tokens: u64,
        ? completion_tokens_details: CompletionTokensDetails,
        ? prompt_tokens_details: PromptTokensDetails,
        ? cached_tokens: u64, ? prompt_cache_hit_tokens: u64, ? prompt_cache_miss_tokens: u64,
    }

    pub struct AudioDelta { ? data: String, ? transcript: String, ? id: String, ? expires_at: u64, }
    pub struct FunctionCallStream { ? name: String, ? arguments: String, }
    pub struct ChatCompletionUrlCitation { end_index: u32, start_index: u32, title: String, url: String, }
    pub struct ChatCompletionUrlCitationAnnotation { url_citation: ChatCompletionUrlCitation, }
    pub struct ChatCompletionAudio { id: String, data: String, expires_at: u64, transcript: String, }
    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionFunctionCall { name: String, arguments: String, }
    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionMessageToolCallFunction { name: String, arguments: String, }
    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionMessageToolCallCustom { name: String, input: String, }
    pub struct ChatCompletionFunctionToolCall { id: String, function: ChatCompletionMessageToolCallFunction, }
    pub struct ChatCompletionCustomToolCall { id: String, custom: ChatCompletionMessageToolCallCustom, }
    pub struct ChatCompletionDeleted { id: String, deleted: bool, object: ChatCompletionDeletedObject, }

    pub struct ChatCompletionMessage {
        role: AssistantRole,
        ? content: String, ? refusal: String,
        ? annotations: Vec<ChatCompletionAnnotation>, ? audio: ChatCompletionAudio,
        ? function_call: ChatCompletionFunctionCall, ? tool_calls: Vec<ChatCompletionMessageToolCall>,
        ? reasoning_content: String, ? reasoning: String, ? reasoning_text: String,
    }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ChatCompletionAnnotation {
        UrlCitation(ChatCompletionUrlCitationAnnotation),
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ChatCompletionMessageToolCall {
        Function(ChatCompletionFunctionToolCall),
        Custom(ChatCompletionCustomToolCall),
    }
}

impl ChatCompletionStreamResponseDelta {
    #[must_use]
    pub fn reasoning(&self) -> Option<&str> {
        first_non_empty_reasoning(
            &self.reasoning_content,
            &self.reasoning,
            &self.reasoning_text,
        )
    }
}

impl CompletionUsage {
    #[must_use]
    pub fn cache_read_tokens(&self) -> u64 {
        self.prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .or(self.cached_tokens)
            .or(self.prompt_cache_hit_tokens)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn cache_write_tokens(&self) -> u64 {
        self.prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cache_write_tokens)
            .unwrap_or(0)
    }
}

impl ChatCompletionMessage {
    #[must_use]
    pub fn reasoning(&self) -> Option<&str> {
        first_non_empty_reasoning(
            &self.reasoning_content,
            &self.reasoning,
            &self.reasoning_text,
        )
    }
}

impl ChatCompletionMessageToolCall {
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Function(call) => Some(call.id.as_str()),
            Self::Custom(call) => Some(call.id.as_str()),
            Self::Unknown => None,
        }
    }
}
