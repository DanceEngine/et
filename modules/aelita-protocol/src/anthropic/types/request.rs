use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::macros::wire_structs;

use super::input::{MessageParam, SystemPromptParam};
use super::tools::{CacheControlEphemeral, Tool, ToolChoice};

pub const ANTHROPIC_API_VERSION_2026_10_21: &str = "2026-10-21";
pub const MIN_MAX_TOKENS: u32 = 1;
pub const MIN_THINKING_BUDGET_TOKENS: u32 = 1024;

macro_rules! define_request_tag {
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

define_request_tag! {
    pub enum JsonOutputFormatType { JsonSchema => "json_schema" }
    pub enum TaskBudgetType { Tokens => "tokens" }
    pub enum BillingPolicyType { BillingPolicy => "billing_policy" }
    pub enum CompactionConfigType { Summarize => "summarize" }
    pub enum InputTokensThresholdType { InputTokens => "input_tokens" }
    pub enum ToolUsesThresholdType { ToolUses => "tool_uses" }
    pub enum ThinkingTurnsType { ThinkingTurns => "thinking_turns" }
    pub enum AllKeyword { All => "all" }
    pub enum DefaultKeyword { Default => "default" }
    pub enum McpServerUrlType { Url => "url" }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestServiceTier {
    Auto,
    StandardOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestSpeed {
    Standard,
    Fast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    Omitted,
    Summarized,
    Updates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingPrefixMismatchBehavior {
    DropBlock,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillType {
    Anthropic,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BillingTarget {
    #[serde(rename = "self")]
    SelfAccount,
    #[serde(rename = "user_profile")]
    UserProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackCreditMode {
    BestEffort,
    Strict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThinkingConfig {
    Adaptive {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_binding: Option<ThinkingBlockBinding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ThinkingDisplay>,
    },
    BetweenTools,
    Disabled,
    Enabled {
        budget_tokens: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        block_binding: Option<ThinkingBlockBinding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ThinkingDisplay>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContainerParam {
    Id(String),
    Config(ContainerConfig),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeepThinkingTurns {
    AllKeyword(AllKeyword),
    AllObject(AllThinkingTurnsObject),
    Turns(ThinkingTurns),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClearToolUsesTrigger {
    InputTokens { value: u64 },
    ToolUses { value: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClearToolInputs {
    All(bool),
    Tools(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ContextManagementEdit {
    #[serde(rename = "clear_thinking_20251015")]
    ClearThinking20251015 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep: Option<KeepThinkingTurns>,
    },
    #[serde(rename = "clear_tool_uses_20250919")]
    ClearToolUses20250919 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clear_at_least: Option<InputTokensThreshold>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clear_tool_inputs: Option<ClearToolInputs>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exclude_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep: Option<ToolUsesThreshold>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<ClearToolUsesTrigger>,
    },
    #[serde(rename = "compact_20260112")]
    Compact20260112 {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause_after_compaction: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<InputTokensThreshold>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FallbackCreditTokenParam {
    Token(String),
    Config(FallbackCreditTokenConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FallbacksParam {
    Default(DefaultKeyword),
    List(Vec<FallbackSpec>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ThreadParam {
    Create,
    Continue { previous_message_id: String },
}

wire_structs! {
    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ThinkingBlockBinding {
        ? prefix_mismatch_behavior: ThinkingPrefixMismatchBehavior,
    }

    #[serde(deny_unknown_fields)]
    pub struct JsonOutputFormat {
        #[serde(rename = "type")] ty: JsonOutputFormatType,
        schema: BTreeMap<String, Value>,
    }

    #[derive(Copy)]
    #[serde(deny_unknown_fields)]
    pub struct TokenTaskBudget {
        #[serde(rename = "type")] ty: TaskBudgetType,
        total: u64,
        ? remaining: u64,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct OutputConfig {
        ? effort: EffortLevel,
        ? format: JsonOutputFormat,
        ? task_budget: TokenTaskBudget,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct Metadata {
        ? user_id: String,
    }

    #[serde(deny_unknown_fields)]
    pub struct SkillParam {
        skill_id: String,
        #[serde(rename = "type")] ty: SkillType,
        ? version: String,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ContainerConfig {
        ? id: String,
        ? skills: Vec<SkillParam>,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct DiagnosticsParam {
        ? previous_message_id: String,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct BillingPolicy {
        #[serde(rename = "type")] ty: BillingPolicyType,
        ? bill_to: BillingTarget,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct CompactionConfig {
        #[serde(rename = "type")] ty: CompactionConfigType,
        ? instructions: String,
    }

    #[derive(Copy)]
    #[serde(deny_unknown_fields)]
    pub struct InputTokensThreshold {
        #[serde(rename = "type")] ty: InputTokensThresholdType,
        value: u64,
    }

    #[derive(Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ToolUsesThreshold {
        #[serde(rename = "type")] ty: ToolUsesThresholdType,
        value: u64,
    }

    #[derive(Copy)]
    #[serde(deny_unknown_fields)]
    pub struct ThinkingTurns {
        #[serde(rename = "type")] ty: ThinkingTurnsType,
        value: u64,
    }

    #[derive(Default, Copy)]
    #[serde(deny_unknown_fields)]
    pub struct AllThinkingTurnsObject {
        #[serde(rename = "type")] ty: AllKeyword,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct ContextManagementConfig {
        ? edits: Vec<ContextManagementEdit>,
    }

    #[serde(deny_unknown_fields)]
    pub struct FallbackCreditTokenConfig {
        token: String,
        ? mode: FallbackCreditMode,
    }

    #[serde(deny_unknown_fields)]
    pub struct FallbackSpec {
        model: String,
        ? max_tokens: u32,
        ? output_config: OutputConfig,
        ? speed: RequestSpeed,
        ? thinking: ThinkingConfig,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct McpServerToolConfiguration {
        ? allowed_tools: Vec<String>,
        ? enabled: bool,
    }

    #[serde(deny_unknown_fields)]
    pub struct McpServerUrlDefinition {
        name: String,
        #[serde(rename = "type")] ty: McpServerUrlType,
        url: String,
        ? authorization_token: String,
        ? tool_configuration: McpServerToolConfiguration,
    }

    #[serde(deny_unknown_fields)]
    pub struct CreateMessageRequest {
        model: String,
        max_tokens: u32,
        messages: Vec<MessageParam>,
        ? stream: bool,
        ? system: SystemPromptParam,
        ? betas: Vec<String>,
        ? billing_policy: BillingPolicy,
        ? cache_control: CacheControlEphemeral,
        ? compaction: CompactionConfig,
        ? container: ContainerParam,
        ? context_management: ContextManagementConfig,
        ? diagnostics: DiagnosticsParam,
        ? fallback_credit_token: FallbackCreditTokenParam,
        ? fallbacks: FallbacksParam,
        ? inference_geo: String,
        ? mcp_servers: Vec<McpServerUrlDefinition>,
        ? metadata: Metadata,
        ? output_config: OutputConfig,
        ? output_format: JsonOutputFormat,
        ? service_tier: RequestServiceTier,
        ? speed: RequestSpeed,
        ? stop_sequences: Vec<String>,
        ? thinking: ThinkingConfig,
        ? thread: ThreadParam,
        ? tool_choice: ToolChoice,
        ? tools: Vec<Tool>,
        ? user_profile_id: String,
        ? workspace_id: String,
    }

    #[derive(Default)]
    #[serde(deny_unknown_fields)]
    pub struct AnthropicRequestOptions {
        ? system: SystemPromptParam,
        ? messages: Vec<MessageParam>,
        ? betas: Vec<String>,
        ? billing_policy: BillingPolicy,
        ? cache_control: CacheControlEphemeral,
        ? compaction: CompactionConfig,
        ? container: ContainerParam,
        ? context_management: ContextManagementConfig,
        ? diagnostics: DiagnosticsParam,
        ? fallback_credit_token: FallbackCreditTokenParam,
        ? fallbacks: FallbacksParam,
        ? inference_geo: String,
        ? mcp_servers: Vec<McpServerUrlDefinition>,
        ? metadata: Metadata,
        ? output_config: OutputConfig,
        ? output_format: JsonOutputFormat,
        ? service_tier: RequestServiceTier,
        ? speed: RequestSpeed,
        ? thinking: ThinkingConfig,
        ? thread: ThreadParam,
        ? tool_choice: ToolChoice,
        ? user_profile_id: String,
        ? workspace_id: String,
    }
}
