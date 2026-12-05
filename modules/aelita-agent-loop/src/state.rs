//! `AgentLoop` 单轮与跨轮状态、双轨用量账本、终态枚举与 `final_output_index` 严格认定。

use std::ops::Range;
use std::sync::Arc;

use aelita_events::{LoopOutcome, TurnInterruptReason};
use aelita_hooks::{LoopStateSnapshot, TurnStateSnapshot};
use aelita_tools::DeferredToolOutcome;
use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{AssistantItem, Context, ConversationItem};
use aelita_types::id::{DurationMs, PromptId, TurnIndex};
use aelita_types::protocol::{AssistantPhase, StopReason, Usage};

/// 单轮双轨 Token 账本：采样与压缩严格分离（L6）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnUsage {
    /// 主采样与重试采样消耗的真实用量（唯一允许喂给 `CompactionState` 锚点的口径）。
    pub sampling: Usage,
    /// 主动/被动/模型切换压缩消耗的用量（计入总账，不污染窗口水位）。
    pub compaction: Usage,
}

impl TurnUsage {
    #[must_use]
    pub fn total(self) -> Usage {
        self.sampling + self.compaction
    }
}

/// 单 Turn 局部执行结果快照。
#[derive(Debug, Default)]
pub struct TurnState {
    pub turn: TurnIndex,
    pub usage: TurnUsage,
    pub has_tool_use: bool,
    pub context_compacted: bool,
    pub stop_reason: Option<StopReason>,
    pub response_complete: bool,
    pub tools_signal_stop: bool,
    /// 本轮写入 `Context` 的助手消息下标区间（限定 `final_output_index` 检索范围，防倒查旧轮）。
    pub assistant_range: Range<usize>,
    pub duration_ms: DurationMs,
}

impl TurnState {
    /// 构造供 Hook 消费的只读快照视图（`total_usage` 需由调用方按值在栈上暂存借用）。
    #[must_use]
    pub fn snapshot<'a>(&'a self, total_usage: &'a Usage) -> TurnStateSnapshot<'a> {
        TurnStateSnapshot {
            turn: self.turn,
            usage: total_usage,
            has_tool_use: self.has_tool_use,
            context_compacted: self.context_compacted,
            stop_reason: self.stop_reason,
            duration_ms: self.duration_ms,
        }
    }
}

/// 严格单工具 `Defer` 挂起出让载荷（仅流闭合后 `total_tools == 1` 允许生成；
/// 供外圈持久化待决挂起单并在恢复时以原始参数重走 `PreToolUse` + `Permission`）。
#[derive(Debug)]
pub struct DeferredSuspension {
    pub turn: TurnIndex,
    pub deferred_call: DeferredToolOutcome,
}

/// `AgentLoop` 非错误终态（由 `run_agent_loop` 通过 `Result<LoopEnd, LoopError>` 按值返回，
/// 编译期强制调用方显式匹配）。
#[derive(Debug)]
pub enum LoopEnd {
    /// 模型自然完成答复（`EndTurn` 且响应完整、无工具、通过 `before_stop` 且无未消费队列）。
    Natural,
    /// 达到 `AgentLoopConfig::max_turns` 上限。
    MaxTurnsReached,
    /// 由 `on_user_prompt_submit` / `on_turn_start` / `on_turn_end` / `before_stop(ForceStop)` /
    /// `on_before_request` / `before_compact` / `on_post_tool_*` Hook 主动止停。
    HookStopped { reason: Arc<str> },
    /// 工具批请求止停（`TurnBatchTail.stop_turn == true` 且无被拒调用）。
    ToolStopped,
    /// 模型以非自然原因结束且未触发续跑（如 `Refusal`、`ContentFilter`、耗尽续写后的 `MaxTokens`）。
    ModelStopped { reason: Option<StopReason> },
    /// 严格单工具命中 `Defer` 挂起，已写入 1:1 占位结果并安全让出控制权。
    Deferred(Box<DeferredSuspension>),
    /// 收到用户中止、强行抢占或权限 `ends_turn` 拒绝，已完成 1:1 抢救并安全退出。
    Interrupted { reason: TurnInterruptReason },
}

impl LoopEnd {
    /// 映射为供观测事件与 `LoopStateSnapshot` 使用的纯 `Copy` 终态摘要。
    #[must_use]
    pub const fn to_loop_outcome(&self) -> LoopOutcome {
        match self {
            Self::Natural
            | Self::HookStopped { .. }
            | Self::ToolStopped
            | Self::ModelStopped { .. } => LoopOutcome::Completed,
            Self::MaxTurnsReached => LoopOutcome::MaxTurnsReached,
            Self::Deferred(_) => LoopOutcome::Deferred,
            Self::Interrupted { .. } => LoopOutcome::Interrupted,
        }
    }

    /// 若该终态附带面向日志/事件的文本原因，则返回其引用。
    #[must_use]
    pub fn message(&self) -> Option<Arc<str>> {
        match self {
            Self::HookStopped { reason } => Some(Arc::clone(reason)),
            Self::Natural
            | Self::MaxTurnsReached
            | Self::ToolStopped
            | Self::ModelStopped { .. }
            | Self::Deferred(_)
            | Self::Interrupted { .. } => None,
        }
    }
}

/// 跨 Turn 累积状态（按 C4 故意不派生 `Clone`，外部只读查看统一构造 `LoopStateSnapshot<'_>`）。
#[derive(Debug, Default)]
pub struct LoopState {
    pub total_usage: Usage,
    pub turn_count: u32,
    pub next_turn: TurnIndex,
    pub context_compacted: bool,
    /// 纯 `Copy` 终态摘要（与 `aelita_hooks::LoopStateSnapshot::outcome` 一一对齐）。
    pub outcome: Option<LoopOutcome>,
    /// 仅当返回 `Ok(LoopEnd::Natural)` 时按 `!phase.is_nonterminal()` 逆序认定；
    /// `AgentLoop` 不直接置位 `AssistantItem.final_output`，留待外圈持久化确认后落标。
    pub final_output_index: Option<usize>,
    pub trigger_prompt_id: Option<PromptId>,
    pub duration_ms: DurationMs,
}

impl LoopState {
    #[must_use]
    pub fn snapshot(&self) -> LoopStateSnapshot<'_> {
        LoopStateSnapshot {
            total_usage: &self.total_usage,
            turn_count: self.turn_count,
            context_compacted: self.context_compacted,
            outcome: self.outcome,
            duration_ms: self.duration_ms,
        }
    }
}

fn assistant_has_non_blank_text(assistant: &AssistantItem) -> bool {
    for block in &assistant.content {
        if let ContentBlock::Text(text) = block
            && !text.as_str().trim().is_empty()
        {
            return true;
        }
    }
    if let Some(native) = assistant.messages_content.as_ref() {
        for block in native.iter() {
            if let MessagesContentBlock::Text(text) = block
                && !text.text.trim().is_empty()
            {
                return true;
            }
        }
    }
    false
}

fn assistant_has_terminal_text(assistant: &AssistantItem) -> bool {
    !assistant.phase.is_some_and(AssistantPhase::is_nonterminal)
        && assistant_has_non_blank_text(assistant)
}

/// 在末轮 `assistant_range` 内逆序查找首条满足终态且包含非空白文本的助手回复索引。
///
/// 纯思考回复、`Commentary` / `PartialAnswer` 阶段消息或空范围返回 `None`。
#[must_use]
pub fn compute_final_output_index(context: &Context, range: Range<usize>) -> Option<usize> {
    let items = context.conversations();
    let end = range.end.min(items.len());
    let start = range.start.min(end);
    for idx in (start..end).rev() {
        let Some(item) = items.get(idx) else {
            continue;
        };
        match item {
            ConversationItem::Assistant(assistant) => {
                if assistant_has_terminal_text(assistant) {
                    return Some(idx);
                }
            }
            ConversationItem::ResponsesOutput(history) => {
                if history.items.iter().rev().any(|inner| {
                    matches!(
                        inner,
                        ConversationItem::Assistant(assistant)
                            if assistant_has_terminal_text(assistant)
                    )
                }) {
                    return Some(idx);
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => {}
        }
    }
    None
}

/// 提取末轮 `assistant_range` 内最后一条非空白可见助手正文（供 `StopHookContext.last_assistant_text` 使用）。
///
/// 纯思考回复不含可见正文，返回 `None`。
#[must_use]
pub fn extract_last_assistant_text(context: &Context, range: Range<usize>) -> Option<String> {
    let items = context.conversations();
    let end = range.end.min(items.len());
    let start = range.start.min(end);
    for idx in (start..end).rev() {
        let Some(item) = items.get(idx) else {
            continue;
        };
        match item {
            ConversationItem::Assistant(assistant) => {
                let text = assistant.text_content();
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
            ConversationItem::ResponsesOutput(history) => {
                for inner in history.items.iter().rev() {
                    if let ConversationItem::Assistant(assistant) = inner {
                        let text = assistant.text_content();
                        if !text.trim().is_empty() {
                            return Some(text);
                        }
                    }
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => {}
        }
    }
    None
}
