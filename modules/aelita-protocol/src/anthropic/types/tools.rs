use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::wire_structs;

macro_rules! define_tool_tag {
    ($( $vis:vis enum $name:ident { $variant:ident => $wire:literal } )+) => {
        $(
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
            $vis enum $name {
                #[default]
                #[serde(rename = $wire)]
                $variant,
            }
        )+
    };
}

define_tool_tag! {
    pub enum CacheControlType { Ephemeral => "ephemeral" }
    pub enum CustomToolType { Custom => "custom" }
    pub enum InputSchemaType { Object => "object" }
    pub enum BashToolName { Bash => "bash" }
    pub enum CodeExecutionToolName { CodeExecution => "code_execution" }
    pub enum MemoryToolName { Memory => "memory" }
    pub enum TextEditorLegacyToolName { StrReplaceEditor => "str_replace_editor" }
    pub enum TextEditorToolName { StrReplaceBasedEditTool => "str_replace_based_edit_tool" }
    pub enum ToolSearchBm25ToolName { ToolSearchToolBm25 => "tool_search_tool_bm25" }
    pub enum ToolSearchRegexToolName { ToolSearchToolRegex => "tool_search_tool_regex" }
    pub enum WebFetchToolName { WebFetch => "web_fetch" }
    pub enum WebSearchToolName { WebSearch => "web_search" }
    pub enum AdvisorToolName { Advisor => "advisor" }
    pub enum ComputerToolName { Computer => "computer" }
    pub enum UserLocationType { Approximate => "approximate" }
    pub enum WebFetchUrlSourceToolReferenceType { ToolReference => "tool_reference" }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AllowedCaller {
    #[serde(rename = "direct")]
    Direct,
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825,
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120,
    #[serde(rename = "code_execution_20260521")]
    CodeExecution20260521,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseInclusion {
    Excluded,
    Full,
}

wire_structs! {
    #[derive(Default, Copy, Hash)]
    #[serde(deny_unknown_fields)]
    pub struct CacheControlEphemeral {
        #[serde(rename = "type")] ty: CacheControlType,
        ? ttl: CacheTtl,
    }
}

impl CacheControlEphemeral {
    #[must_use]
    pub const fn ephemeral() -> Self {
        Self {
            ty: CacheControlType::Ephemeral,
            ttl: None,
        }
    }

    #[must_use]
    pub const fn ephemeral_with_ttl(ttl: CacheTtl) -> Self {
        Self {
            ty: CacheControlType::Ephemeral,
            ttl: Some(ttl),
        }
    }
}

wire_structs! {

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct CitationsConfigParam {
        ? enabled: bool,
    }

    #[derive(Default)]
    pub struct InputSchema {
        #[serde(rename = "type")] ty: InputSchemaType,
        #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? properties: BTreeMap<String, Value>,
        ? required: Vec<String>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct CustomTool {
        input_schema: InputSchema,
        name: String,
        ? #[serde(rename = "type")] ty: CustomToolType,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? description: String,
        ? eager_input_streaming: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct BashTool {
        name: BashToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct CodeExecutionTool {
        name: CodeExecutionToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct MemoryTool {
        name: MemoryToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct TextEditorLegacyTool {
        name: TextEditorLegacyToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct TextEditor20250429Tool {
        name: TextEditorToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct TextEditor20250728Tool {
        name: TextEditorToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? max_characters: u64,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ToolSearchBm25Tool {
        name: ToolSearchBm25ToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ToolSearchRegexTool {
        name: ToolSearchRegexToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? strict: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct UserLocation {
        #[serde(rename = "type")] ty: UserLocationType,
        ? city: String,
        ? country: String,
        ? region: String,
        ? timezone: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct WebFetchUrlSourceToolReference {
        #[serde(rename = "type")] ty: WebFetchUrlSourceToolReferenceType,
        name: String,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebFetchUrlSources {
        ? client_tool_results: WebFetchUrlSourceRule,
        ? server_tool_results: WebFetchUrlSourceRule,
        ? user_input: WebFetchUserInputUrlSource,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebFetchTool {
        name: WebFetchToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? allowed_domains: Vec<String>,
        ? blocked_domains: Vec<String>,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
        ? defer_loading: bool,
        ? max_content_tokens: u64,
        ? max_uses: u32,
        ? strict: bool,
        ? url_sources: WebFetchUrlSources,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebFetch20260309Tool {
        name: WebFetchToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? allowed_domains: Vec<String>,
        ? blocked_domains: Vec<String>,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
        ? defer_loading: bool,
        ? max_content_tokens: u64,
        ? max_uses: u32,
        ? strict: bool,
        ? url_sources: WebFetchUrlSources,
        ? use_cache: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebFetch20260318Tool {
        name: WebFetchToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? allowed_domains: Vec<String>,
        ? blocked_domains: Vec<String>,
        ? cache_control: CacheControlEphemeral,
        ? citations: CitationsConfigParam,
        ? defer_loading: bool,
        ? max_content_tokens: u64,
        ? max_uses: u32,
        ? response_inclusion: ResponseInclusion,
        ? strict: bool,
        ? url_sources: WebFetchUrlSources,
        ? use_cache: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebSearchTool {
        name: WebSearchToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? allowed_domains: Vec<String>,
        ? blocked_domains: Vec<String>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? max_uses: u32,
        ? strict: bool,
        ? user_location: UserLocation,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct WebSearch20260318Tool {
        name: WebSearchToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? allowed_domains: Vec<String>,
        ? blocked_domains: Vec<String>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? max_uses: u32,
        ? response_inclusion: ResponseInclusion,
        ? strict: bool,
        ? user_location: UserLocation,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ToolsetToolConfig {
        ? defer_loading: bool,
        ? enabled: bool,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct BrowserToolsetConfigs {
        ? close_tab: ToolsetToolConfig,
        ? double_click: ToolsetToolConfig,
        ? file_upload: ToolsetToolConfig,
        ? find: ToolsetToolConfig,
        ? form_input: ToolsetToolConfig,
        ? get_page_text: ToolsetToolConfig,
        ? hold_key: ToolsetToolConfig,
        ? hover: ToolsetToolConfig,
        ? javascript_exec: ToolsetToolConfig,
        ? key: ToolsetToolConfig,
        ? left_click: ToolsetToolConfig,
        ? left_click_drag: ToolsetToolConfig,
        ? left_mouse_down: ToolsetToolConfig,
        ? left_mouse_up: ToolsetToolConfig,
        ? list_tabs: ToolsetToolConfig,
        ? middle_click: ToolsetToolConfig,
        ? mouse_move: ToolsetToolConfig,
        ? navigate: ToolsetToolConfig,
        ? new_tab: ToolsetToolConfig,
        ? read_console: ToolsetToolConfig,
        ? read_network: ToolsetToolConfig,
        ? read_page: ToolsetToolConfig,
        ? right_click: ToolsetToolConfig,
        ? screenshot: ToolsetToolConfig,
        ? scroll: ToolsetToolConfig,
        ? scroll_to: ToolsetToolConfig,
        ? switch_tab: ToolsetToolConfig,
        ? triple_click: ToolsetToolConfig,
        ? #[serde(rename = "type")] ty: ToolsetToolConfig,
        ? wait: ToolsetToolConfig,
        ? zoom: ToolsetToolConfig,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct BrowserToolset20260801 {
        ? cache_control: CacheControlEphemeral,
        ? configs: Box<BrowserToolsetConfigs>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ComputerToolsetConfigs {
        ? cursor_position: ToolsetToolConfig,
        ? double_click: ToolsetToolConfig,
        ? hold_key: ToolsetToolConfig,
        ? key: ToolsetToolConfig,
        ? left_click: ToolsetToolConfig,
        ? left_click_drag: ToolsetToolConfig,
        ? left_mouse_down: ToolsetToolConfig,
        ? left_mouse_up: ToolsetToolConfig,
        ? middle_click: ToolsetToolConfig,
        ? mouse_move: ToolsetToolConfig,
        ? right_click: ToolsetToolConfig,
        ? screenshot: ToolsetToolConfig,
        ? scroll: ToolsetToolConfig,
        ? triple_click: ToolsetToolConfig,
        ? #[serde(rename = "type")] ty: ToolsetToolConfig,
        ? wait: ToolsetToolConfig,
        ? zoom: ToolsetToolConfig,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ComputerToolset20260801 {
        ? cache_control: CacheControlEphemeral,
        ? configs: Box<ComputerToolsetConfigs>,
    }

    #[serde(deny_unknown_fields)]
    pub struct AdvisorTool20260301 {
        model: String,
        name: AdvisorToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? caching: CacheControlEphemeral,
        ? defer_loading: bool,
        ? max_tokens: u32,
        ? max_uses: u32,
        ? strict: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct ComputerUseTool {
        display_height_px: u32,
        display_width_px: u32,
        name: ComputerToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? display_number: u32,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct ComputerUse20251124Tool {
        display_height_px: u32,
        display_width_px: u32,
        name: ComputerToolName,
        ? allowed_callers: Vec<AllowedCaller>,
        ? cache_control: CacheControlEphemeral,
        ? defer_loading: bool,
        ? display_number: u32,
        ? enable_zoom: bool,
        ? input_examples: Vec<BTreeMap<String, Value>>,
        ? strict: bool,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct McpToolConfig {
        ? defer_loading: bool,
        ? enabled: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpToolDefinition {
        input_schema: BTreeMap<String, Value>,
        name: String,
        ? description: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpToolset {
        mcp_server_name: String,
        ? cache_control: CacheControlEphemeral,
        ? configs: BTreeMap<String, McpToolConfig>,
        ? default_config: McpToolConfig,
        ? tools: Vec<McpToolDefinition>,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolAdditionBlock {
        tool: ToolAdditionTarget,
        ? cache_control: CacheControlEphemeral,
    }

    #[serde(deny_unknown_fields)]
    pub struct ToolRemovalBlock {
        tool: ToolRemovalTarget,
        ? cache_control: CacheControlEphemeral,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebFetchUrlSourceRule {
    All,
    None,
    Only {
        tools: Vec<WebFetchUrlSourceToolReference>,
    },
    Except {
        tools: Vec<WebFetchUrlSourceToolReference>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebFetchUserInputUrlSource {
    All,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum BuiltInTool {
    #[serde(rename = "advisor_20260301")]
    Advisor20260301(Box<AdvisorTool20260301>),
    #[serde(rename = "bash_20241022")]
    Bash20241022(Box<BashTool>),
    #[serde(rename = "bash_20250124")]
    Bash20250124(Box<BashTool>),
    #[serde(rename = "browser_toolset_20260801")]
    BrowserToolset20260801(BrowserToolset20260801),
    #[serde(rename = "code_execution_20250522")]
    CodeExecution20250522(CodeExecutionTool),
    #[serde(rename = "code_execution_20250825")]
    CodeExecution20250825(CodeExecutionTool),
    #[serde(rename = "code_execution_20260120")]
    CodeExecution20260120(CodeExecutionTool),
    #[serde(rename = "code_execution_20260521")]
    CodeExecution20260521(CodeExecutionTool),
    #[serde(rename = "computer_20241022")]
    Computer20241022(Box<ComputerUseTool>),
    #[serde(rename = "computer_20250124")]
    Computer20250124(Box<ComputerUseTool>),
    #[serde(rename = "computer_20251124")]
    Computer20251124(Box<ComputerUse20251124Tool>),
    #[serde(rename = "computer_toolset_20260801")]
    ComputerToolset20260801(ComputerToolset20260801),
    #[serde(rename = "mcp_toolset")]
    McpToolset(Box<McpToolset>),
    #[serde(rename = "memory_20250818")]
    Memory20250818(Box<MemoryTool>),
    #[serde(rename = "text_editor_20241022")]
    TextEditor20241022(Box<TextEditorLegacyTool>),
    #[serde(rename = "text_editor_20250124")]
    TextEditor20250124(Box<TextEditorLegacyTool>),
    #[serde(rename = "text_editor_20250429")]
    TextEditor20250429(Box<TextEditor20250429Tool>),
    #[serde(rename = "text_editor_20250728")]
    TextEditor20250728(Box<TextEditor20250728Tool>),
    #[serde(rename = "tool_search_tool_bm25")]
    ToolSearchToolBm25(ToolSearchBm25Tool),
    #[serde(rename = "tool_search_tool_bm25_20251119")]
    ToolSearchToolBm2520251119(ToolSearchBm25Tool),
    #[serde(rename = "tool_search_tool_regex")]
    ToolSearchToolRegex(ToolSearchRegexTool),
    #[serde(rename = "tool_search_tool_regex_20251119")]
    ToolSearchToolRegex20251119(ToolSearchRegexTool),
    #[serde(rename = "web_fetch_20250910")]
    WebFetch20250910(Box<WebFetchTool>),
    #[serde(rename = "web_fetch_20260209")]
    WebFetch20260209(Box<WebFetchTool>),
    #[serde(rename = "web_fetch_20260309")]
    WebFetch20260309(Box<WebFetch20260309Tool>),
    #[serde(rename = "web_fetch_20260318")]
    WebFetch20260318(Box<WebFetch20260318Tool>),
    #[serde(rename = "web_search_20250305")]
    WebSearch20250305(Box<WebSearchTool>),
    #[serde(rename = "web_search_20260209")]
    WebSearch20260209(Box<WebSearchTool>),
    #[serde(rename = "web_search_20260318")]
    WebSearch20260318(Box<WebSearch20260318Tool>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tool {
    BuiltIn(BuiltInTool),
    Custom(Box<CustomTool>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolChoice {
    Auto {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    Any {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    None,
    Tool {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolAdditionTarget {
    ToolReference { name: String },
    McpToolReference { name: String, server_name: String },
    McpToolsetReference { server_name: String },
    ToolDefinition { definition: Box<Tool> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolRemovalTarget {
    ToolReference { name: String },
    McpToolReference { name: String, server_name: String },
    McpToolsetReference { server_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChangeBlock {
    ToolAddition(ToolAdditionBlock),
    ToolRemoval(ToolRemovalBlock),
}
