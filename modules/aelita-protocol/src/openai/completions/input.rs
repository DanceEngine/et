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
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UserContentPart {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    ImageUrl {
        image_url: ImageUrl,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    InputAudio {
        input_audio: InputAudio,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    File {
        file: FileInput,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantContentPart {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    Refusal {
        refusal: String,
    },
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
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestToolCall {
    Function {
        id: String,
        function: ChatCompletionMessageToolCallFunction,
    },
    Custom {
        id: String,
        custom: ChatCompletionMessageToolCallCustom,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatCompletionMessageParam {
    Developer {
        content: TextOrParts,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    System {
        content: TextOrParts,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    User {
        content: UserMessageContent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio: Option<AssistantAudioRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<AssistantMessageContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        function_call: Option<ChatCompletionFunctionCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<RequestToolCall>>,
    },
    Tool {
        content: TextOrParts,
        tool_call_id: String,
    },
    Function {
        content: Option<String>,
        name: String,
    },
}

wire_structs! {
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
