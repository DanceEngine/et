//! Aelita 单所有权零锁工具权限裁决内核。

#![deny(clippy::indexing_slicing)]

pub mod analyzer;
pub mod engine;
pub mod error;
#[cfg(feature = "llm-reviewer")]
pub mod llm_reviewer;
pub mod mode;
pub mod review;
pub mod rule;
pub mod store;
pub mod subagent;

use aelita_events::{Observation, PermissionActor};
use aelita_tools::{ServiceMap, ToolDescriptor};
use aelita_types::{
    basic_types::ToolUse,
    context::Context,
    id::{ToolCallId, ToolName, TurnIndex},
};
use serde::{Deserialize, Serialize};
use std::{future::Future, sync::Arc};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub use analyzer::{
    AnalyzerRegistry, GrantOffer, GrantScope, MatchTarget, ToolAnalysis, ToolAnalyzer,
    default_analysis, is_descriptor_read_only,
};
pub use engine::{
    DEFAULT_AUTO_ALLOW_READ_ONLY, DEFAULT_CANCEL_REASON, DEFAULT_USER_DENY_FEEDBACK,
    PermissionConfig, PermissionEngine, format_factual_denial,
};
pub use error::{AutoReviewError, RuleCompileError, StoreError, ToolPermissionError};
#[cfg(feature = "llm-reviewer")]
pub use llm_reviewer::{
    DEFAULT_LLM_REVIEW_CONNECT_TIMEOUT, DEFAULT_LLM_REVIEW_MAX_OUTPUT_TOKENS,
    DEFAULT_LLM_REVIEW_TIMEOUT, LlmReviewerConfig, SamplerAutoReviewer, parse_assessment_json,
};
pub use mode::{PermissionMode, PolicyLock, narrow_mode};
pub use review::{
    ApprovalAssessment, AutoReviewBreaker, AutoReviewer,
    DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS, DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS,
    DEFAULT_REVIEW_CONTEXT_MAX_CHARS, ReviewOutcome, ReviewRequest, RiskLevel, TrustedRole,
    TrustedTranscriptTurn, UserAuthorization, neutralize_boundary_tags, project_review_context,
    truncate_utf8_bytes, truncate_utf8_chars,
};
pub use rule::{
    CompiledPolicy, PermissionRule, RuleAction, RuleLayer, RuleMatchSummary, TargetMatcher,
    ToolSelector, ToolSourceKind, matches_boundary_prefix,
};
pub use store::{PermissionStore, PersistedGrant, contains_secret_material, is_offer_persistable};
pub use subagent::{
    SubagentInteraction, SubagentPermissionSpec, narrow_tool_sets, resolve_subagent_mode,
    sanitize_subagent_rule,
};

pub const MAX_DENIAL_MESSAGE_BYTES: usize = 1_024;

pub struct PermissionCheckRequest<'a> {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_use: &'a ToolUse,
    pub descriptor: Option<&'a ToolDescriptor>,
    pub context: &'a Context,
    pub services: &'a ServiceMap,
    pub hook_ask: Option<&'a str>,
    pub cancel: &'a CancellationToken,
}

#[derive(Debug)]
pub enum AdmissionDecision {
    Allow {
        actor: PermissionActor,
    },
    Ask {
        pending: PendingAsk,
        prompt: Box<PermissionPrompt>,
    },
    Deny {
        why: String,
        ends_turn: bool,
    },
    Failed {
        source: ToolPermissionError,
    },
}

#[derive(Debug)]
pub struct PendingAsk {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub(crate) grant_offers: Vec<(GrantOffer, bool)>,
    pub(crate) hook_allow_forbidden: bool,
}

impl PendingAsk {
    #[must_use]
    pub const fn forbids_hook_allow(&self) -> bool {
        self.hook_allow_forbidden
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantOfferView {
    pub index: usize,
    pub label: Arc<str>,
    pub scope: GrantScope,
    pub persistable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPrompt {
    pub title: Arc<str>,
    pub detail: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Arc<str>>,
    #[serde(default)]
    pub reasons: Vec<(Arc<str>, Arc<str>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Arc<str>>,
    #[serde(default)]
    pub grant_offers: Vec<GrantOfferView>,
}

#[derive(Debug)]
pub struct PermissionRequest {
    pub turn: TurnIndex,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub ordinal: u32,
    pub prompt: PermissionPrompt,
    pub respond_to: oneshot::Sender<PermissionAnswer>,
}

pub type PermissionRequestSender = mpsc::Sender<PermissionRequest>;
pub type PermissionRequestReceiver = mpsc::Receiver<PermissionRequest>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    AllowOnce,
    AllowSession {
        offer_index: Option<usize>,
    },
    AllowAlways {
        offer_index: usize,
    },
    Deny {
        feedback: Option<String>,
        ends_turn: bool,
    },
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerResolution {
    Allowed,
    Denied { why: String, ends_turn: bool },
    Cancelled { why: String },
}

pub trait ToolPermission {
    fn request_tool_call(
        &mut self,
        req: PermissionCheckRequest<'_>,
    ) -> impl Future<Output = AdmissionDecision> + Send;
    fn record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<AnswerResolution, ToolPermissionError>> + Send;
    fn emits_observation_to(&self, _obs: &Observation) -> bool {
        false
    }
}
