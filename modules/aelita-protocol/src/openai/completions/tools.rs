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
    Grammar(CustomToolGrammarFormat),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatCompletionTool {
    Function(ChatCompletionFunctionTool),
    Custom(ChatCompletionCustomTool),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AllowedToolRef {
    Function(NamedFunctionToolRef),
    Custom(NamedCustomToolRef),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatCompletionToolChoiceObject {
    AllowedTools(AllowedToolsChoice),
    Function(NamedFunctionToolRef),
    Custom(NamedCustomToolRef),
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
    JsonSchema(JsonSchemaResponseFormat),
}

wire_structs! {
    #[serde(deny_unknown_fields)]
    pub struct CustomToolGrammarFormat {
        grammar: CustomToolGrammar,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionFunctionTool {
        function: FunctionDefinition,
    }

    #[serde(deny_unknown_fields)]
    pub struct ChatCompletionCustomTool {
        custom: CustomToolDefinition,
    }

    #[serde(deny_unknown_fields)]
    pub struct NamedFunctionToolRef {
        function: ToolNameRef,
    }

    #[serde(deny_unknown_fields)]
    pub struct NamedCustomToolRef {
        custom: ToolNameRef,
    }

    #[serde(deny_unknown_fields)]
    pub struct AllowedToolsChoice {
        allowed_tools: ChatCompletionAllowedTools,
    }

    #[serde(deny_unknown_fields)]
    pub struct JsonSchemaResponseFormat {
        json_schema: ResponseFormatJsonSchemaConfig,
    }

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
