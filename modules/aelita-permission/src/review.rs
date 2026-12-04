//! AI 自动审批契约、防提示词注入上下文投影与拒绝熔断状态机（零网络依赖）。

use std::borrow::Cow;
use std::sync::Arc;

use aelita_tools::ToolKind;
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{ToolName, TurnIndex};
use aelita_types::prompt::{PromptContent, TrustLevel};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::AutoReviewError;

/// 自动审查默认最大连续拒绝次数（达阈值触发会话熔断，退回人工审批）。
pub const DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS: u32 = 3;

/// 自动审查默认单会话最大累计拒绝次数（达阈值触发会话熔断，退回人工审批）。
pub const DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS: u32 = 20;

/// 喂给自动审查器的受信任上下文最大字符数。
pub const DEFAULT_REVIEW_CONTEXT_MAX_CHARS: usize = 16_000;

/// 自动审查风险评级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

/// 审查模型对用户授权程度的判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAuthorization {
    Explicit,
    Implied,
    Unclear,
    NotAuthorized,
}

/// 自动审查裁决结论（仅允许自动放行或退回人工审批；审查器不直接伪造用户硬拒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Allow,
    ManualReview,
}

/// 自动审查结构化评估报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalAssessment {
    pub risk_level: RiskLevel,
    pub user_authorization: UserAuthorization,
    pub outcome: ReviewOutcome,
    pub rationale: Arc<str>,
}

/// 受信任转录轮次角色（严格排除 `ToolResult` 与系统注入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustedRole {
    User,
    Assistant,
}

/// 防注入投影后的单条受信任对话摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedTranscriptTurn {
    pub role: TrustedRole,
    pub text: Arc<str>,
}

/// 传给 `AutoReviewer` 的隔离审查请求（按 C4 不派生 `Clone`）。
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
    /// 经防注入投影提取的近期真实用户指令与助手文本（不含任何 `ToolResult` 载荷）。
    pub trusted_transcript: Vec<TrustedTranscriptTurn>,
}

/// 可插拔自动审查器异步契约（技术故障一律返回 `Err(AutoReviewError)`，由引擎 Fail-Closed 退回人工）。
pub trait AutoReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        req: &'a ReviewRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>>;
}

/// 单所有权拒绝熔断状态机（零锁；子 Agent 派生时独立克隆，互不污染）。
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

    /// 审查通过：清空连续拒绝计数（不清除累计总数与已触发的熔断态）。
    pub const fn record_allow(&mut self) {
        self.consecutive_denials = 0;
    }

    /// 记录一次模型审查拒绝（`ReviewOutcome::ManualReview`）；技术故障不得调用本方法。
    /// 返回是否处于熔断态。
    pub const fn record_denial(&mut self) -> bool {
        self.consecutive_denials = self.consecutive_denials.saturating_add(1);
        self.total_denials = self.total_denials.saturating_add(1);
        let hit_consecutive =
            self.max_consecutive_denials > 0 && self.consecutive_denials >= self.max_consecutive_denials;
        let hit_total = self.max_total_denials > 0 && self.total_denials >= self.max_total_denials;
        if hit_consecutive || hit_total {
            self.tripped = true;
        }
        self.tripped
    }

    /// 显式重置熔断器（例如用户手动重新启用 `Auto` 模式后）。
    pub const fn reset(&mut self) {
        self.consecutive_denials = 0;
        self.total_denials = 0;
        self.tripped = false;
    }
}

/// 从会话上下文构造防提示词注入的受信任转录窗口：
/// - 彻底丢弃 `ToolResult`、`BackendToolCall`、`ResponsesOutput`、`Reasoning`、`Compaction`、`System`、`MessagesPause`；
/// - 仅保留真实人类消息（`synthetic_reason.is_human() && trust == TrustLevel::Human`）中的文本片段
///   与助手可见正文 `ContentBlock::Text`；
/// - 对 `<` / `>` 边界标签执行零宽字符中和（H3），按 `max_chars` 从新到旧按 UTF-8 字符边界截取。
#[must_use]
pub fn project_review_context(ctx: &Context, max_chars: usize) -> Vec<TrustedTranscriptTurn> {
    if max_chars == 0 {
        return Vec::new();
    }

    let mut remaining = max_chars;
    let mut reversed = Vec::new();

    for item in ctx.conversations().iter().rev() {
        if remaining == 0 {
            break;
        }
        match item {
            ConversationItem::User(user)
                if user.synthetic_reason.is_human() && user.prompt.trust == TrustLevel::Human =>
            {
                let text = collect_non_empty_text(user.prompt.content.iter().filter_map(|part| {
                    match part {
                        PromptContent::Text(t) => Some(t.as_str().trim()),
                        PromptContent::Image(_)
                        | PromptContent::Audio(_)
                        | PromptContent::Video(_)
                        | PromptContent::File(_) => None,
                    }
                }));
                if let Some(raw) = text {
                    push_projected_turn(&mut reversed, TrustedRole::User, raw.as_ref(), &mut remaining);
                }
            }
            ConversationItem::Assistant(assistant) => {
                let text = collect_non_empty_text(assistant.content.iter().filter_map(|block| {
                    if let ContentBlock::Text(t) = block {
                        Some(t.as_str().trim())
                    } else {
                        None
                    }
                }));
                if let Some(raw) = text {
                    push_projected_turn(
                        &mut reversed,
                        TrustedRole::Assistant,
                        raw.as_ref(),
                        &mut remaining,
                    );
                }
            }
            ConversationItem::User(_)
            | ConversationItem::System(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::ResponsesOutput(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => {}
        }
    }

    reversed.reverse();
    reversed
}

/// 单块文本零拷贝借用，仅当存在 2 个及以上非空文本片段时才拼接为 `String`。
fn collect_non_empty_text<'a>(iter: impl Iterator<Item = &'a str>) -> Option<Cow<'a, str>> {
    let mut acc: Option<Cow<'a, str>> = None;
    for piece in iter {
        if piece.is_empty() {
            continue;
        }
        acc = match acc {
            None => Some(Cow::Borrowed(piece)),
            Some(Cow::Borrowed(first)) => {
                let mut merged = String::with_capacity(first.len() + 1 + piece.len());
                merged.push_str(first);
                merged.push('\n');
                merged.push_str(piece);
                Some(Cow::Owned(merged))
            }
            Some(Cow::Owned(mut merged)) => {
                merged.push('\n');
                merged.push_str(piece);
                Some(Cow::Owned(merged))
            }
        };
    }
    acc
}

fn push_projected_turn(
    out: &mut Vec<TrustedTranscriptTurn>,
    role: TrustedRole,
    raw: &str,
    remaining_chars: &mut usize,
) {
    if raw.is_empty() || *remaining_chars == 0 {
        return;
    }
    let neutralized = neutralize_boundary_tags(raw);
    let truncated = truncate_utf8_chars(neutralized.as_ref(), *remaining_chars);
    let used = truncated.chars().count();
    if used == 0 {
        return;
    }
    *remaining_chars = remaining_chars.saturating_sub(used);
    out.push(TrustedTranscriptTurn {
        role,
        text: Arc::<str>::from(truncated),
    });
}

/// 中和 XML/边界标签字符（`<` / `>`），防止不可信文本伪造审查提示词边界（无边界字符时零分配借用）。
#[must_use]
pub fn neutralize_boundary_tags(input: &str) -> Cow<'_, str> {
    if !input.contains(['<', '>']) {
        return Cow::Borrowed(input);
    }
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '<' => {
                out.push('<');
                out.push('\u{200b}');
            }
            '>' => {
                out.push('\u{200b}');
                out.push('>');
            }
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

/// 按字符数安全截取 UTF-8 前缀（零字节索引、零拷贝切片）。
#[must_use]
pub fn truncate_utf8_chars(input: &str, max_chars: usize) -> &str {
    match input.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => match input.split_at_checked(byte_idx) {
            Some((head, _)) => head,
            None => input,
        },
        None => input,
    }
}

/// 按字节上限在 UTF-8 字符边界安全截取前缀（零字节索引、零拷贝切片）。
#[must_use]
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut cut = 0;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        cut = next;
    }
    match input.split_at_checked(cut) {
        Some((head, _)) => head,
        None => "",
    }
}
