use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::wire_structs;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrammarSyntax {
    Lark,
    Regex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoiceMode {
    None,
    Auto,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowedToolsMode {
    Auto,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyFunctionCallMode {
    None,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomToolFormat {
    Text,
    Grammar { grammar: CustomToolGrammar },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatCompletionTool {
    Function { function: FunctionDefinition },
    Custom { custom: CustomToolDefinition },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AllowedToolRef {
    Function { function: ToolNameRef },
    Custom { custom: ToolNameRef },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatCompletionToolChoiceObject {
    AllowedTools {
        allowed_tools: ChatCompletionAllowedTools,
    },
    Function {
        function: ToolNameRef,
    },
    Custom {
        custom: ToolNameRef,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatCompletionToolChoice {
    Mode(ToolChoiceMode),
    Named(ChatCompletionToolChoiceObject),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LegacyFunctionCallOption {
    Mode(LegacyFunctionCallMode),
    Function(ToolNameRef),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChatResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        json_schema: ResponseFormatJsonSchemaConfig,
    },
}

wire_structs! {
    #[serde(deny_unknown_fields)]
    pub struct ToolNameRef {
        name: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct CustomToolGrammar {
        definition: String,
        syntax: GrammarSyntax,
    }

    #[serde(deny_unknown_fields)]
    pub struct CustomToolDefinition {
        name: String,
        ? description: String,
        ? format: CustomToolFormat,
    }

    #[serde(deny_unknown_fields)]
    pub struct FunctionDefinition {
        name: String,
        ? description: String,
        ? parameters: BTreeMap<String, Value>,
        ? strict: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct LegacyFunctionDefinition {
        name: String,
        ? description: String,
        ? parameters: BTreeMap<String, Value>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionAllowedTools {
        mode: AllowedToolsMode,
        tools: Vec<AllowedToolRef>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ResponseFormatJsonSchemaConfig {
        name: String,
        ? description: String,
        ? schema: BTreeMap<String, Value>,
        ? strict: bool,
    }
}
