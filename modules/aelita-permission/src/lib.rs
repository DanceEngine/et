//! Aelita 纯通用、单所有权、零锁工具权限裁决内核。
//!
//! 职责边界：
//! - 仅负责模式与策略锁、4 级规则引擎、四态决策格、可插拔参数分析调度、
//!   审批凭据与通道原语、AI 自动审查编排/熔断、外部持久化红线与子 Agent 单调收紧；
//! - 零具体工具硬编码、零磁盘 I/O、零锁、默认零网络依赖（`llm-reviewer` 为可选 feature）。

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

use std::future::Future;
use std::sync::Arc;

use aelita_events::PermissionActor;
use aelita_tools::{ServiceMap, ToolDescriptor};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::Context;
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use serde::{Deserialize, Serialize};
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
    ApprovalAssessment, AutoReviewBreaker, AutoReviewer, DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS,
    DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS, DEFAULT_REVIEW_CONTEXT_MAX_CHARS, ReviewOutcome,
    ReviewRequest, RiskLevel, TrustedRole, TrustedTranscriptTurn, UserAuthorization,
    neutralize_boundary_tags, project_review_context, truncate_utf8_bytes, truncate_utf8_chars,
};
pub use rule::{
    CompiledPolicy, PermissionRule, RuleAction, RuleLayer, RuleMatchSummary, TargetMatcher,
    ToolSelector, ToolSourceKind, matches_boundary_prefix,
};
pub use store::{
    PersistedGrant, PermissionStore, contains_secret_material, is_offer_persistable,
};
pub use subagent::{
    SubagentInteraction, SubagentPermissionSpec, narrow_tool_sets, resolve_subagent_mode,
    sanitize_subagent_rule,
};

/// 面向模型的事实性拒绝消息最大字节上限（UTF-8 字符边界安全截断，H4）。
pub const MAX_DENIAL_MESSAGE_BYTES: usize = 1_024;

/// 单次工具权限裁决请求（零深拷贝只读借用）。
pub struct PermissionCheckRequest<'a> {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_use: &'a ToolUse,
    /// 注册表中的工具静态元数据；动态或未注册工具为 `None`。
    pub descriptor: Option<&'a ToolDescriptor>,
    /// 只读会话上下文（供 `AutoReviewer` 在隔离投影下核对用户真实意图）。
    pub context: &'a Context,
    /// 只读外圈服务容器（供 `ToolAnalyzer` 读取工作目录等运行期上下文）。
    pub services: &'a ServiceMap,
    /// `PreToolUse` Hook 透传的强制人工确认理由；`Some` 时压过 `Bypass` / `Auto` / `Allow` 规则。
    pub hook_ask: Option<&'a str>,
    /// 本轮取消令牌。
    pub cancel: &'a CancellationToken,
}

/// 权限裁决结果。
#[derive(Debug)]
pub enum AdmissionDecision {
    Allow {
        actor: PermissionActor,
    },
    Ask {
        /// 服务端签发的一次性待审批凭据（线性移交入 `record_answer`，防重放与提案伪造）。
        pending: PendingAsk,
        /// 装箱隔离冷路径大结构体，避免 `Allow` 热路径承担多余栈空间。
        prompt: Box<PermissionPrompt>,
    },
    Deny {
        why: String,
        /// `true` 表示终止当前 Turn，不再执行本轮剩余工具。
        ends_turn: bool,
    },
    /// 权限存储/分析器等基础设施故障；原始错误必须向上传播，绝不退化为拒绝文案。
    Failed {
        source: ToolPermissionError,
    },
}

/// 服务端签发的一次性待审批凭据（按 C4 故意不派生 `Clone`，编译期防重放）。
#[derive(Debug)]
pub struct PendingAsk {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub(crate) grant_offers: Vec<(GrantOffer, bool)>,
}

/// 面向审批渲染面的只读授权提案视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantOfferView {
    pub index: usize,
    pub label: Arc<str>,
    pub scope: GrantScope,
    /// 该提案是否允许经 `AllowAlways` 持久化。
    pub persistable: bool,
}

/// 审批弹窗结构化载荷（三分区 + 扁平 `detail` 投影 + 合法授权提案列表）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPrompt {
    pub title: Arc<str>,
    /// 三分区（`purpose` / `reasons` / `command`）的扁平文本投影。
    pub detail: Arc<str>,
    /// ① 调用目的。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Arc<str>>,
    /// ② 各层判定依据（层标题, 层说明），含可选 AI 审查风险说明。
    #[serde(default)]
    pub reasons: Vec<(Arc<str>, Arc<str>)>,
    /// ③ 原始命令 / 补丁预览原文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Arc<str>>,
    /// ④ 服务端签发的可记忆授权选项（客户端只能按下标选用）。
    #[serde(default)]
    pub grant_offers: Vec<GrantOfferView>,
}

/// 独立权限请求通道消息（与 `Observation` 分离，携带不可克隆的一对一 `oneshot::Sender`）。
#[derive(Debug)]
pub struct PermissionRequest {
    pub turn: TurnIndex,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub ordinal: u32,
    pub prompt: PermissionPrompt,
    pub respond_to: oneshot::Sender<PermissionAnswer>,
}

/// 权限请求通道发送端。
pub type PermissionRequestSender = mpsc::Sender<PermissionRequest>;

/// 权限请求通道接收端。
pub type PermissionRequestReceiver = mpsc::Receiver<PermissionRequest>;

/// 宿主对单次人工审批请求的一次性答复（对齐 `aelita_events::PermissionDecision`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    /// 仅放行本次调用。
    AllowOnce,
    /// 本会话内记住授权；`offer_index` 指向 `PermissionPrompt.grant_offers` 的合法下标。
    AllowSession { offer_index: Option<usize> },
    /// 持久化记住授权（先写 `PermissionStore` 成功再更新内存）；`offer_index` 须指向 `persistable == true` 的提案。
    AllowAlways { offer_index: usize },
    /// 用户拒绝本次调用。
    Deny {
        feedback: Option<String>,
        ends_turn: bool,
    },
    /// 审批被取消或应答通道关闭。
    Cancel,
}

/// `record_answer` 结算后的终态结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerResolution {
    Allowed,
    Denied { why: String, ends_turn: bool },
    Cancelled { why: String },
}

/// 权限裁决核心 Trait（单所有权 `&mut self`，零锁）。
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
}
