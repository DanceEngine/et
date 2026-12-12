//! 在执行前检查一条完整的工具调用。权限会话持有规则和授权，单次检查只借用本轮上下文。
#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod analyzer;
mod engine;
mod error;
#[cfg(feature = "llm-reviewer")]
mod llm_reviewer;
mod mode;
mod review;
mod rule;
mod store;
mod subagent;

use std::sync::Arc;

use aelita_tools::ToolSource;
use aelita_types::basic_types::{ToolDenialSource, ToolUse};
use tokio::sync::oneshot;

pub use analyzer::{
    Access, AnalyzerRegistry, InputAnalyzer, MatchTarget, TargetField, ToolAnalysis, ToolAnalyzer,
};
pub use engine::{PermissionConfig, PermissionEngine, PermissionSession};
pub use error::{AutoReviewError, RuleCompileError, StoreError, ToolPermissionError};
#[cfg(feature = "llm-reviewer")]
pub use llm_reviewer::{LlmReviewerConfig, SamplerAutoReviewer};
pub use mode::{PermissionMode, PolicyLock};
pub use review::{
    ApprovalAssessment, AutoReviewer, ReviewOutcome, ReviewRequest, RiskLevel, TranscriptTurn,
    UserAuthorization,
};
pub use rule::{PermissionRule, RuleAction, RuleLayer, TargetMatcher, TargetPattern, ToolSelector};
pub use store::{PermissionStore, PersistedGrant};
pub use subagent::{SubagentInteraction, SubagentPermissionSpec};

/// 只有 Execute 可以向执行器提交原调用。调用方用拒绝信息生成与原 ID 配对的工具结果。
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum Decision {
    Execute(ApprovedBy),
    DoNotExecute(Denial),
}

/// 保留本次放行依据，供 Agent Loop 发布观测事件。
#[derive(Debug, PartialEq, Eq)]
pub enum ApprovedBy {
    Mode(PermissionMode),
    Rule(RuleLayer),
    Reviewer(ApprovalAssessment),
    UserOnce,
    UserSession,
    UserAlways,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Denial {
    pub source: ToolDenialSource,
    pub reason: String,
    pub ends_turn: bool,
}

/// 审批界面只接收最终输入和可选择的范围。规则由权限库生成并持有。
#[derive(Debug)]
pub struct PermissionRequest {
    /// 规范名和最终参数，原始参数串不参与授权。
    pub call: ToolUse,
    pub source: ToolSource,
    pub access: Access,
    pub reason: Arc<str>,
    pub purpose: Option<Arc<str>>,
    pub preview: Option<Arc<str>>,
    pub offers: Arc<[GrantOffer]>,
    pub respond_to: oneshot::Sender<PermissionAnswer>,
}

/// 序号对应本次请求的 offers。空列表只允许一次性答复。
#[derive(Debug, PartialEq, Eq)]
pub enum PermissionAnswer {
    AllowOnce,
    AllowSession(usize),
    AllowAlways(usize),
    Deny(UserDenial),
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub struct UserDenial {
    pub feedback: Option<String>,
    pub ends_turn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantOffer {
    /// None 表示整个工具。带目标时只授权列明的范围。
    pub target: Option<TargetMatcher>,
    pub persistable: bool,
}
