use serde::{Deserialize, Serialize};

use crate::macros::wire_structs;

use super::types::{
    ChatCompletionFunctionCall, ChatCompletionMessageToolCallCustom,
    ChatCompletionMessageToolCallFunction,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextPartType {
    #[default]
    Text,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheBreakpointMode {
    #[default]
    Explicit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PromptCacheBreakpointTtl {
    #[serde(rename = "30m")]
    Minutes30,
    #[serde(rename = "12h")]
    Hours12,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatImageDetail {
    Auto,
    Low,
    High,
    Original,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputAudioFormat {
    Wav,
    Mp3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserContentPart {
    Text(TextContentPart),
    ImageUrl(ImageUrlContentPart),
    InputAudio(InputAudioContentPart),
    File(FileContentPart),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantContentPart {
    Text(TextContentPart),
    Refusal(RefusalContentPart),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TextOrParts {
    Text(String),
    Parts(Vec<StandaloneTextContentPart>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserMessageContent {
    Text(String),
    Parts(Vec<UserContentPart>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AssistantMessageContent {
    Text(String),
    Parts(Vec<AssistantContentPart>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestToolCall {
    Function(RequestFunctionToolCall),
    Custom(RequestCustomToolCall),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum ChatCompletionMessageParam {
    Developer(DeveloperMessageParam),
    System(SystemMessageParam),
    User(UserMessageParam),
    Assistant(AssistantMessageParam),
    Tool(ToolMessageParam),
    Function(FunctionMessageParam),
}

wire_structs! {
    #[serde(deny_unknown_fields)]
    pub struct TextContentPart {
        text: String,
        ? prompt_cache_breakpoint: PromptCacheBreakpoint,
    }

    #[serde(deny_unknown_fields)]
    pub struct ImageUrlContentPart {
        image_url: ImageUrl,
        ? prompt_cache_breakpoint: PromptCacheBreakpoint,
    }

    #[serde(deny_unknown_fields)]
    pub struct InputAudioContentPart {
        input_audio: InputAudio,
        ? prompt_cache_breakpoint: PromptCacheBreakpoint,
    }

    #[serde(deny_unknown_fields)]
    pub struct FileContentPart {
        file: FileInput,
        ? prompt_cache_breakpoint: PromptCacheBreakpoint,
    }

    #[serde(deny_unknown_fields)]
    pub struct RefusalContentPart {
        refusal: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct RequestFunctionToolCall {
        id: String,
        function: ChatCompletionMessageToolCallFunction,
    }

    #[serde(deny_unknown_fields)]
    pub struct RequestCustomToolCall {
        id: String,
        custom: ChatCompletionMessageToolCallCustom,
    }

    #[serde(deny_unknown_fields)]
    pub struct DeveloperMessageParam {
        content: TextOrParts,
        ? name: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct SystemMessageParam {
        content: TextOrParts,
        ? name: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct UserMessageParam {
        content: UserMessageContent,
        ? name: String,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct AssistantMessageParam {
        ? audio: AssistantAudioRef,
        ? content: AssistantMessageContent,
        ? function_call: ChatCompletionFunctionCall,
        ? name: String,
        ? refusal: String,
        ? tool_calls: Vec<RequestToolCall>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolMessageParam {
        content: TextOrParts,
        tool_call_id: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct FunctionMessageParam {
        content: Option<String>,
        name: String,
    }

    #[derive(Default, Copy, Hash)]
    #[serde(deny_unknown_fields)]
    pub struct PromptCacheBreakpoint {
        mode: PromptCacheBreakpointMode,
        ? ttl: PromptCacheBreakpointTtl,
    }

    #[serde(deny_unknown_fields)]
    pub struct StandaloneTextContentPart {
        #[serde(rename = "type")] ty: TextPartType,
        text: String,
        ? prompt_cache_breakpoint: PromptCacheBreakpoint,
    }

    #[serde(deny_unknown_fields)]
    pub struct ImageUrl {
        url: String,
        ? detail: ChatImageDetail,
    }

    #[serde(deny_unknown_fields)]
    pub struct InputAudio {
        data: String,
        format: InputAudioFormat,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct FileInput {
        ? file_data: String,
        ? file_id: String,
        ? filename: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct AssistantAudioRef {
        id: String,
    }
}
