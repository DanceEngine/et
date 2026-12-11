use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::{define_open_string_enum, wire_structs, wire_tagged_enum};

use super::items::ToolSearchExecution;
use super::types::ReasoningEffort;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WireNumber {
    Int(i64),
    Uint(u64),
    Float(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonFilterType {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Nin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompoundFilterType {
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerAutoType {
    Auto,
}

define_open_string_enum! {
    pub enum ToolCallerKind {
        Direct => "direct",
        Programmatic => "programmatic",
    }

    pub enum FileSearchRanker {
        Auto => "auto",
        Default20241115 => "default-2024-11-15",
    }

    pub enum ComputerEnvironment {
        Windows => "windows",
        Mac => "mac",
        Linux => "linux",
        Ubuntu => "ubuntu",
        Browser => "browser",
    }

    pub enum SearchContentType {
        Text => "text",
        Image => "image",
    }

    pub enum SearchContextSize {
        Low => "low",
        Medium => "medium",
        High => "high",
    }

    pub enum UserLocationType {
        Approximate => "approximate",
    }

    pub enum McpConnectorId {
        ConnectorDropbox => "connector_dropbox",
        ConnectorGmail => "connector_gmail",
        ConnectorGooglecalendar => "connector_googlecalendar",
        ConnectorGoogledrive => "connector_googledrive",
        ConnectorMicrosoftteams => "connector_microsoftteams",
        ConnectorOutlookcalendar => "connector_outlookcalendar",
        ConnectorOutlookemail => "connector_outlookemail",
        ConnectorSharepoint => "connector_sharepoint",
    }

    pub enum McpToolApprovalSetting {
        Always => "always",
        Never => "never",
    }

    pub enum ContainerMemoryLimit {
        Mem1g => "1g",
        Mem4g => "4g",
        Mem16g => "16g",
        Mem64g => "64g",
    }

    pub enum ImageGenerationAction {
        Generate => "generate",
        Edit => "edit",
        Auto => "auto",
    }

    pub enum ImageGenerationBackground {
        Transparent => "transparent",
        Opaque => "opaque",
        Auto => "auto",
    }

    pub enum ImageGenerationComplexity {
        Low => "low",
        Medium => "medium",
        High => "high",
    }

    pub enum ImageInputFidelity {
        High => "high",
        Low => "low",
    }

    pub enum ImageGenerationModel {
        GptImage1 => "gpt-image-1",
        GptImage1Mini => "gpt-image-1-mini",
        GptImage2 => "gpt-image-2",
        GptImage2_20260421 => "gpt-image-2-2026-04-21",
        GptImage2_5Sunburst => "gpt-image-2.5-sunburst",
        GptImage2_5Sunburst20260908 => "gpt-image-2.5-sunburst-2026-09-08",
        GptImage2_5Flare => "gpt-image-2.5-flare",
        GptImage2_5Flare20260908 => "gpt-image-2.5-flare-2026-09-08",
        GptImage2_6Sunburst => "gpt-image-2.6-sunburst",
        GptImage2_6Flare => "gpt-image-2.6-flare",
        GptImage1_5 => "gpt-image-1.5",
        ChatgptImageLatest => "chatgpt-image-latest",
    }

    pub enum ImageModeration {
        Auto => "auto",
        Low => "low",
    }

    pub enum ImageOutputFormat {
        Png => "png",
        Webp => "webp",
        Jpeg => "jpeg",
        Gif => "gif",
        Svg => "svg",
    }

    pub enum ImageQuality {
        Low => "low",
        Medium => "medium",
        High => "high",
        Xhigh => "xhigh",
        Max => "max",
        Auto => "auto",
    }

    pub enum ImageSize {
        Size1024x1024 => "1024x1024",
        Size1024x1536 => "1024x1536",
        Size1536x1024 => "1536x1024",
        Auto => "auto",
    }

    pub enum InlineSkillMediaType {
        ApplicationZip => "application/zip",
    }

    pub enum InlineSkillSourceType {
        Base64 => "base64",
    }

    pub enum CustomToolGrammarSyntax {
        Lark => "lark",
        Regex => "regex",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComparisonFilterArrayItem {
    String(String),
    Number(WireNumber),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComparisonFilterValue {
    String(String),
    Number(WireNumber),
    Bool(bool),
    Array(Vec<ComparisonFilterArrayItem>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileSearchFilter {
    Comparison(ComparisonFilter),
    Compound(CompoundFilter),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpAllowedTools {
    Names(Vec<String>),
    Filter(McpToolFilter),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum McpRequireApproval {
    Setting(McpToolApprovalSetting),
    Filter(McpToolApprovalFilter),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodeInterpreterContainer {
    Id(String),
    Auto(CodeInterpreterContainerAuto),
}

wire_structs! {
    pub struct FunctionTool {
        name: String,
        #[serde(default)]
        parameters: Option<BTreeMap<String, Value>>,
        #[serde(default)]
        strict: Option<bool>,
        ? allowed_callers: Vec<ToolCallerKind>,
        ? #[serde(rename = "async")] is_async: bool,
        ? defer_loading: bool,
        ? description: String,
        ? output_schema: BTreeMap<String, Value>,
    }

    pub struct ComputerUsePreviewTool {
        display_height: u64,
        display_width: u64,
        environment: ComputerEnvironment,
    }

    #[derive(Default)]
    pub struct WebSearchToolFilters {
        ? allowed_domains: Vec<String>,
    }

    #[derive(Default)]
    pub struct WebSearchImageSettings {
        ? caption: bool,
        ? max_results: u64,
    }

    #[derive(Default)]
    pub struct WebSearchUserLocation {
        ? #[serde(rename = "type")] ty: UserLocationType,
        ? city: String,
        ? country: String,
        ? region: String,
        ? timezone: String,
    }

    #[derive(Default)]
    pub struct WebSearchTool {
        ? external_web_access: bool,
        ? filters: WebSearchToolFilters,
        ? image_settings: WebSearchImageSettings,
        ? search_content_types: Vec<SearchContentType>,
        ? search_context_size: SearchContextSize,
        ? user_location: WebSearchUserLocation,
    }

    #[derive(Default)]
    pub struct WebSearchPreviewTool {
        ? domains: Vec<String>,
        ? search_content_types: Vec<SearchContentType>,
        ? search_context_size: SearchContextSize,
        ? user_location: WebSearchUserLocation,
    }

    #[derive(Default)]
    pub struct McpToolFilter {
        ? read_only: bool,
        ? tool_names: Vec<String>,
    }

    #[derive(Default)]
    pub struct McpToolApprovalFilter {
        ? always: McpToolFilter,
        ? never: McpToolFilter,
    }

    pub struct McpTool {
        server_label: String,
        ? allowed_callers: Vec<ToolCallerKind>,
        ? allowed_tools: McpAllowedTools,
        ? authorization: String,
        ? connector_id: McpConnectorId,
        ? defer_loading: bool,
        ? headers: BTreeMap<String, String>,
        ? require_approval: McpRequireApproval,
        ? server_description: String,
        ? server_url: String,
        ? tunnel_id: String,
    }

    pub struct ContainerNetworkPolicyDomainSecret {
        domain: String,
        name: String,
        value: String,
    }

    pub struct CodeInterpreterContainerAuto {
        #[serde(rename = "type")]
        ty: ContainerAutoType,
        ? file_ids: Vec<String>,
        ? memory_limit: ContainerMemoryLimit,
        ? network_policy: ContainerNetworkPolicy,
    }

    pub struct CodeInterpreterTool {
        container: CodeInterpreterContainer,
        ? allowed_callers: Vec<ToolCallerKind>,
    }

    #[derive(Default)]
    pub struct ImageInputMask {
        ? file_id: String,
        ? image_url: String,
    }

    #[derive(Default)]
    pub struct ImageSvgReasoning {
        ? effort: ReasoningEffort,
    }

    #[derive(Default)]
    pub struct ImageSvgConfig {
        ? model: String,
        ? reasoning: ImageSvgReasoning,
    }

    #[derive(Default)]
    pub struct ImageGenerationTool {
        ? action: ImageGenerationAction,
        ? background: ImageGenerationBackground,
        ? complexity: ImageGenerationComplexity,
        ? frame_count: u64,
        ? frame_duration_ms: u64,
        ? input_fidelity: ImageInputFidelity,
        ? input_image_mask: ImageInputMask,
        ? model: ImageGenerationModel,
        ? moderation: ImageModeration,
        ? output_compression: u64,
        ? output_format: ImageOutputFormat,
        ? partial_images: u64,
        ? quality: ImageQuality,
        ? size: ImageSize,
        ? svg: ImageSvgConfig,
    }

    pub struct InlineSkillSource {
        data: String,
        media_type: InlineSkillMediaType,
        #[serde(rename = "type")]
        ty: InlineSkillSourceType,
    }

    pub struct LocalSkill {
        description: String,
        name: String,
        path: String,
    }

    #[derive(Default)]
    pub struct ShellTool {
        ? allowed_callers: Vec<ToolCallerKind>,
        ? environment: ShellToolEnvironment,
    }

    pub struct CustomTool {
        name: String,
        ? allowed_callers: Vec<ToolCallerKind>,
        ? #[serde(rename = "async")] is_async: bool,
        ? defer_loading: bool,
        ? description: String,
        ? format: CustomToolInputFormat,
    }

    pub struct NamespaceFunctionTool {
        name: String,
        ? allowed_callers: Vec<ToolCallerKind>,
        ? #[serde(rename = "async")] is_async: bool,
        ? defer_loading: bool,
        ? description: String,
        ? output_schema: BTreeMap<String, Value>,
        ? parameters: Value,
        ? strict: bool,
    }

    pub struct NamespaceToolDef {
        description: String,
        name: String,
        tools: Vec<NamespaceTool>,
    }

    #[derive(Default)]
    pub struct ToolSearchTool {
        ? description: String,
        ? execution: ToolSearchExecution,
        ? parameters: Value,
    }

    #[derive(Default)]
    pub struct ApplyPatchTool {
        ? allowed_callers: Vec<ToolCallerKind>,
    }
}

wire_structs! {
    @no_eq
    pub struct ComparisonFilter {
        key: String,
        #[serde(rename = "type")]
        op: ComparisonFilterType,
        value: ComparisonFilterValue,
    }

    pub struct CompoundFilter {
        #[serde(rename = "type")]
        op: CompoundFilterType,
        filters: Vec<FileSearchFilter>,
    }

    pub struct HybridSearchOptions {
        embedding_weight: f64,
        text_weight: f64,
    }

    #[derive(Default)]
    pub struct FileSearchRankingOptions {
        ? hybrid_search: HybridSearchOptions,
        ? ranker: FileSearchRanker,
        ? score_threshold: f64,
    }

    pub struct FileSearchTool {
        vector_store_ids: Vec<String>,
        ? filters: FileSearchFilter,
        ? max_num_results: u64,
        ? ranking_options: FileSearchRankingOptions,
    }
}

wire_tagged_enum! {
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContainerNetworkPolicy {
        Disabled,
        Allowlist {
            allowed_domains: Vec<String>,
            ? domain_secrets: Vec<ContainerNetworkPolicyDomainSecret>,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ContainerSkill {
        SkillReference {
            skill_id: String,
            ? version: String,
        },
        Inline {
            description: String,
            name: String,
            source: InlineSkillSource,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum ShellToolEnvironment {
        ContainerAuto {
            ? file_ids: Vec<String>,
            ? memory_limit: ContainerMemoryLimit,
            ? network_policy: ContainerNetworkPolicy,
            ? skills: Vec<ContainerSkill>,
        },
        Local {
            ? skills: Vec<LocalSkill>,
        },
        ContainerReference {
            container_id: String,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum CustomToolInputFormat {
        Text,
        Grammar {
            definition: String,
            syntax: CustomToolGrammarSyntax,
        },
    }

    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum NamespaceTool {
        Function(NamespaceFunctionTool),
        Custom(CustomTool),
    }
}

wire_tagged_enum! {
    @no_eq
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum Tool {
        Function(FunctionTool),
        FileSearch(FileSearchTool),
        Computer,
        ComputerUsePreview(ComputerUsePreviewTool),
        WebSearch(WebSearchTool),
        #[serde(rename = "web_search_2025_08_26")]
        WebSearch20250826(WebSearchTool),
        Mcp(Box<McpTool>),
        CodeInterpreter(CodeInterpreterTool),
        ProgrammaticToolCalling,
        ImageGeneration(Box<ImageGenerationTool>),
        Shell(ShellTool),
        Custom(CustomTool),
        Namespace(NamespaceToolDef),
        ToolSearch(ToolSearchTool),
        WebSearchPreview(WebSearchPreviewTool),
        #[serde(rename = "web_search_preview_2025_03_11")]
        WebSearchPreview20250311(WebSearchPreviewTool),
        ApplyPatch(ApplyPatchTool),
    }
}
