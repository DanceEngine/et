//! AI 自动审批契约、防提示词注入上下文投影与拒绝熔断状态机。

use crate::error::AutoReviewError;
use aelita_tools::ToolKind;
use aelita_types::{
    basic_types::ContentBlock,
    context::{Context, ConversationItem},
    id::{ToolName, TurnIndex},
    prompt::{PromptContent, TrustLevel},
};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, sync::Arc};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS: u32 = 3;
pub const DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS: u32 = 20;
pub const DEFAULT_REVIEW_CONTEXT_MAX_CHARS: usize = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAuthorization {
    Explicit,
    Implied,
    Unclear,
    NotAuthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Allow,
    ManualReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalAssessment {
    pub risk_level: RiskLevel,
    pub user_authorization: UserAuthorization,
    pub outcome: ReviewOutcome,
    pub rationale: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustedRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedTranscriptTurn {
    pub role: TrustedRole,
    pub text: Arc<str>,
}

#[derive(Debug, Serialize)]
pub struct ReviewRequest {
    pub turn: TurnIndex,
    pub tool_name: ToolName,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_kind: Option<ToolKind>,
    pub is_destructive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Arc<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_preview: Option<Arc<str>>,
    pub analyzer_reasons: Vec<(Arc<str>, Arc<str>)>,
    pub trusted_transcript: Vec<TrustedTranscriptTurn>,
}

pub trait AutoReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        req: &'a ReviewRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoReviewBreaker {
    pub max_consecutive_denials: u32,
    pub max_total_denials: u32,
    pub consecutive_denials: u32,
    pub total_denials: u32,
    pub tripped: bool,
}

impl Default for AutoReviewBreaker {
    fn default() -> Self {
        Self::new(
            DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS,
            DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS,
        )
    }
}

impl AutoReviewBreaker {
    #[must_use]
    pub const fn new(max_consecutive_denials: u32, max_total_denials: u32) -> Self {
        Self {
            max_consecutive_denials,
            max_total_denials,
            consecutive_denials: 0,
            total_denials: 0,
            tripped: false,
        }
    }
    pub const fn record_allow(&mut self) {
        self.consecutive_denials = 0;
    }
    pub const fn record_denial(&mut self) -> bool {
        self.consecutive_denials = self.consecutive_denials.saturating_add(1);
        self.total_denials = self.total_denials.saturating_add(1);
        if (self.max_consecutive_denials > 0
            && self.consecutive_denials >= self.max_consecutive_denials)
            || (self.max_total_denials > 0 && self.total_denials >= self.max_total_denials)
        {
            self.tripped = true;
        }
        self.tripped
    }
    pub const fn reset(&mut self) {
        self.consecutive_denials = 0;
        self.total_denials = 0;
        self.tripped = false;
    }
}

#[must_use]
pub fn project_review_context(ctx: &Context, max_chars: usize) -> Vec<TrustedTranscriptTurn> {
    if max_chars == 0 {
        return Vec::new();
    }
    let (mut remaining, mut reversed) = (max_chars, Vec::new());
    for item in ctx.conversations().iter().rev() {
        if remaining == 0 {
            break;
        }
        let extracted = match item {
            ConversationItem::User(u)
                if u.synthetic_reason.is_human() && u.prompt.trust == TrustLevel::Human =>
            {
                collect_non_empty_text(u.prompt.content.iter().filter_map(|p| match p {
                    PromptContent::Text(t) => Some(t.as_str().trim()),
                    _ => None,
                }))
                .map(|raw| (TrustedRole::User, raw))
            }
            ConversationItem::Assistant(a) => {
                collect_non_empty_text(a.content.iter().filter_map(|b| match b {
                    ContentBlock::Text(t) => Some(t.as_str().trim()),
                    _ => None,
                }))
                .map(|raw| (TrustedRole::Assistant, raw))
            }
            _ => None,
        };
        if let Some((role, raw)) = extracted {
            let neutralized = neutralize_boundary_tags(raw.as_ref());
            let truncated = truncate_utf8_chars(neutralized.as_ref(), remaining);
            let used = truncated.chars().count();
            if used > 0 {
                remaining = remaining.saturating_sub(used);
                reversed.push(TrustedTranscriptTurn {
                    role,
                    text: Arc::<str>::from(truncated),
                });
            }
        }
    }
    reversed.reverse();
    reversed
}

fn collect_non_empty_text<'a>(iter: impl Iterator<Item = &'a str>) -> Option<Cow<'a, str>> {
    let mut acc: Option<Cow<'a, str>> = None;
    for piece in iter.filter(|s| !s.is_empty()) {
        match &mut acc {
            None => acc = Some(Cow::Borrowed(piece)),
            Some(existing) => {
                let buf = existing.to_mut();
                buf.reserve(1 + piece.len());
                buf.push('\n');
                buf.push_str(piece);
            }
        }
    }
    acc
}

#[must_use]
pub fn neutralize_boundary_tags(input: &str) -> Cow<'_, str> {
    if !input.contains(['<', '>']) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '<' => out.push_str("<\u{200b}"),
            '>' => out.push_str("\u{200b}>"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

#[must_use]
pub fn truncate_utf8_chars(input: &str, max_chars: usize) -> &str {
    input
        .char_indices()
        .nth(max_chars)
        .and_then(|(idx, _)| input.split_at_checked(idx))
        .map_or(input, |(head, _)| head)
}

#[must_use]
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    input
        .split_at_checked(input.floor_char_boundary(max_bytes))
        .map_or("", |(head, _)| head)
}
