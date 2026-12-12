//! 自动审查只采用真实用户文本作为意图依据。助手文本单独标记，工具结果不进入审查请求。

use std::sync::Arc;

use aelita_tools::ToolSource;
use aelita_types::basic_types::ToolInput;
use aelita_types::context::{Context, ConversationItem, ConversationRole, InputSource};
use aelita_types::id::ToolName;
use aelita_types::prompt::{PromptContent, PromptSource, TrustLevel};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::store::{contains_secret_material, sensitive_key};

use crate::rule::SourceWire;
use crate::{Access, AutoReviewError, MatchTarget, PermissionConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "llm-reviewer", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "llm-reviewer", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum UserAuthorization {
    Explicit,
    Implied,
    Unclear,
    NotAuthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "llm-reviewer", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Allow,
    ManualReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "llm-reviewer", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ApprovalAssessment {
    pub risk_level: RiskLevel,
    pub user_authorization: UserAuthorization,
    pub outcome: ReviewOutcome,
    pub rationale: Arc<str>,
}

impl ApprovalAssessment {
    pub(crate) fn permits(&self) -> bool {
        self.outcome == ReviewOutcome::Allow
            && self.risk_level <= RiskLevel::Medium
            && [UserAuthorization::Explicit, UserAuthorization::Implied]
                .contains(&self.user_authorization)
            && !self.rationale.trim().is_empty()
    }
}

#[derive(Debug, Serialize)]
pub struct TranscriptTurn {
    pub role: ConversationRole,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct ReviewRequest<'a> {
    pub tool_name: &'a ToolName,
    #[serde(with = "SourceWire")]
    pub source: &'a ToolSource,
    pub access: Access,
    pub input: &'a ToolInput,
    pub targets: &'a [MatchTarget<'a>],
    pub purpose: Option<&'a str>,
    pub preview: Option<&'a str>,
    pub transcript: Vec<TranscriptTurn>,
}

impl ReviewRequest<'_> {
    /// 参数、预览与对话都会交给审查器。发现凭据后整次转人工，不裁剪参数改变含义。
    pub(crate) fn contains_credentials(&self) -> bool {
        fn sensitive_input(value: &Value) -> bool {
            match value {
                Value::Object(fields) => fields
                    .iter()
                    .any(|(key, value)| sensitive_key(key) || sensitive_input(value)),
                Value::Array(items) => items.iter().any(sensitive_input),
                Value::String(text) => contains_secret_material(text),
                Value::Null | Value::Bool(_) | Value::Number(_) => false,
            }
        }
        sensitive_input(self.input.as_value())
            || self.purpose.is_some_and(contains_secret_material)
            || self.preview.is_some_and(contains_secret_material)
            || self
                .targets
                .iter()
                .any(|target| contains_secret_material(&target.value))
            || self
                .transcript
                .iter()
                .any(|turn| contains_secret_material(&turn.text))
    }
}

pub trait AutoReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        request: &'a ReviewRequest<'_>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>>;
}

#[derive(Default, Clone)]
pub(crate) struct ReviewState {
    consecutive_denials: u32,
    total_denials: u32,
}

impl ReviewState {
    pub fn tripped(&self, config: &PermissionConfig) -> bool {
        (config.max_consecutive_auto_denials > 0
            && self.consecutive_denials >= config.max_consecutive_auto_denials)
            || (config.max_total_auto_denials > 0
                && self.total_denials >= config.max_total_auto_denials)
    }

    pub fn record(&mut self, approved: bool) {
        if approved {
            self.consecutive_denials = 0;
        } else {
            self.consecutive_denials = self.consecutive_denials.saturating_add(1);
            self.total_denials = self.total_denials.saturating_add(1);
        }
    }
}

/// 先为真实用户指令留出预算，再用剩余空间补全同期助手文本，最后恢复时间顺序。
/// 一条指令放不下时停止向前取，避免只保留授权却丢失同一条消息末尾的限制。
pub(crate) fn transcript(context: &Context, mut remaining: usize) -> Vec<TranscriptTurn> {
    let items = context.conversations();
    let mut turns = Vec::new();
    for (index, item) in items.iter().enumerate().rev() {
        let ConversationItem::User(user) = item else {
            continue;
        };
        if !user.synthetic_reason.is_human()
            || user.input_source != InputSource::User
            || user.prompt.source != PromptSource::User
            || user.prompt.trust != TrustLevel::Human
        {
            continue;
        }
        let parts = user.prompt.content.iter().filter_map(|part| match part {
            PromptContent::Text(text) => Some(text.as_str()),
            PromptContent::Image(_)
            | PromptContent::File(_)
            | PromptContent::Audio(_)
            | PromptContent::Video(_) => None,
        });
        let Some(text) = bounded_text(parts, &mut remaining) else {
            break;
        };
        turns.push((
            index,
            TranscriptTurn {
                role: ConversationRole::User,
                text,
            },
        ));
        if remaining == 0 {
            break;
        }
    }
    let Some(&(oldest, _)) = turns.last() else {
        return Vec::new();
    };
    for (index, item) in items.iter().enumerate().skip(oldest).rev() {
        if remaining == 0 {
            break;
        }
        let ConversationItem::Assistant(assistant) = item else {
            continue;
        };
        let parts = assistant.content.iter().filter_map(|block| block.as_text());
        let Some(text) = bounded_text(parts, &mut remaining) else {
            continue;
        };
        turns.push((
            index,
            TranscriptTurn {
                role: ConversationRole::Assistant,
                text,
            },
        ));
    }
    turns.sort_unstable_by_key(|(index, _)| *index);
    turns.into_iter().map(|(_, turn)| turn).collect()
}

/// 仅在整条消息能容纳时扣减预算，字符数按 Unicode 标量计算。
fn bounded_text<'a>(parts: impl Iterator<Item = &'a str>, remaining: &mut usize) -> Option<String> {
    let mut left = *remaining;
    let mut result = String::new();
    for part in parts.map(str::trim).filter(|part| !part.is_empty()) {
        if !result.is_empty() {
            left = left.checked_sub(1)?;
            result.push('\n');
        }
        left = left.checked_sub(part.chars().take(left.saturating_add(1)).count())?;
        result.push_str(part);
    }
    if result.is_empty() {
        return None;
    }
    *remaining = left;
    Some(result)
}
