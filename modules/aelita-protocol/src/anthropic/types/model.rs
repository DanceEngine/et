use std::collections::BTreeMap;

use serde_json::Value;

use crate::macros::{define_open_string_enum, wire_structs};

define_open_string_enum! {
    pub enum ModelLifecycle { Active => "active", Deprecated => "deprecated", Retired => "retired", }
    pub enum ModelLine { Haiku => "haiku", Sonnet => "sonnet", Opus => "opus", Fable => "fable", Mythos => "mythos", }
}

wire_structs! {
    pub struct ModelsListResponse {
        data: Vec<ModelInfo>, has_more: bool, ? object: String, ? first_id: String, ? last_id: String,
    }

    pub struct ModelInfo {
        id: String, created_at: String, display_name: String, #[serde(rename = "type")] ty: String,
        ? capabilities: ModelCapabilities, ? created: u64, ? deprecated_at: String,
        ? lifecycle: ModelLifecycle, ? line: ModelLine, ? object: String,
        ? context_length: u64, ? max_input_tokens: u64, ? max_tokens: u64, ? retires_at: String,
        ? supports_reasoning: bool, ? supports_image_in: bool, ? supports_video_in: bool,
    }

    pub struct CapabilitySupport { supported: bool, }

    #[derive(Default)]
    pub struct ThinkingTypes {
        #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? adaptive: CapabilitySupport, ? between_tools: CapabilitySupport,
        ? disabled: CapabilitySupport, ? enabled: CapabilitySupport,
    }

    #[derive(Default)]
    pub struct ThinkingCapability { #[serde(default)] supported: bool, ? types: ThinkingTypes, }

    #[derive(Default)]
    pub struct ContextManagementCapability {
        #[serde(default)] supported: bool, #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? clear_thinking_20251015: CapabilitySupport, ? clear_tool_uses_20250919: CapabilitySupport,
        ? compact_20260112: CapabilitySupport,
    }

    #[derive(Default)]
    pub struct EffortCapability {
        #[serde(default)] supported: bool, #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? low: CapabilitySupport, ? medium: CapabilitySupport, ? high: CapabilitySupport,
        ? max: CapabilitySupport, ? xhigh: CapabilitySupport,
    }

    #[derive(Default)]
    pub struct ServerToolsCapability {
        #[serde(default)] supported: bool, #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? code_execution: CapabilitySupport, ? web_search: CapabilitySupport,
    }

    #[derive(Default)]
    pub struct ModelCapabilities {
        #[serde(flatten)] extra: BTreeMap<String, Value>,
        ? batch: CapabilitySupport, ? citations: CapabilitySupport, ? code_execution: CapabilitySupport,
        ? context_management: ContextManagementCapability, ? effort: EffortCapability,
        ? image_input: CapabilitySupport, ? pdf_input: CapabilitySupport,
        ? server_tools: ServerToolsCapability, ? structured_outputs: CapabilitySupport,
        ? thinking: ThinkingCapability,
    }
}

impl ModelInfo {
    #[must_use]
    pub fn supports_reasoning(&self) -> bool {
        self.supports_reasoning.unwrap_or_else(|| {
            self.capabilities
                .as_ref()
                .and_then(|caps| caps.thinking.as_ref())
                .is_some_and(|thinking| thinking.supported)
        })
    }

    #[must_use]
    pub fn supports_image_in(&self) -> bool {
        self.supports_image_in.unwrap_or_else(|| {
            self.capabilities
                .as_ref()
                .and_then(|caps| caps.image_input.as_ref())
                .is_some_and(|cap| cap.supported)
        })
    }
}
