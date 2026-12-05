//! `AgentLoop` 单轮与跨轮状态、双轨用量账本、终态枚举与 `final_output_index` 严格认定。

use aelita_events::{LoopOutcome, TurnInterruptReason};
use aelita_hooks::{LoopStateSnapshot, TurnStateSnapshot};
use aelita_tools::DeferredToolOutcome;
use aelita_types::{
    anthropic::MessagesContentBlock,
    basic_types::ContentBlock,
    context::{AssistantItem, Context, ConversationItem},
    id::{DurationMs, PromptId, TurnIndex},
    protocol::{AssistantPhase, StopReason, Usage},
};
use std::{ops::Range, sync::Arc};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub sampling: Usage,
    pub compaction: Usage,
}
impl TurnUsage {
    #[must_use]
    pub fn total(self) -> Usage {
        self.sampling + self.compaction
    }
}

#[derive(Debug, Default)]
pub struct TurnState {
    pub turn: TurnIndex,
    pub usage: TurnUsage,
    pub has_tool_use: bool,
    pub context_compacted: bool,
    pub stop_reason: Option<StopReason>,
    pub response_complete: bool,
    pub tools_signal_stop: bool,
    pub assistant_range: Range<usize>,
    pub duration_ms: DurationMs,
}
impl TurnState {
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

#[derive(Debug)]
pub struct DeferredSuspension {
    pub turn: TurnIndex,
    pub deferred_call: DeferredToolOutcome,
}

#[derive(Debug)]
pub enum LoopEnd {
    Natural,
    MaxTurnsReached,
    HookStopped { reason: Arc<str> },
    ToolStopped,
    ModelStopped { reason: Option<StopReason> },
    Deferred(Box<DeferredSuspension>),
    Interrupted { reason: TurnInterruptReason },
}
impl LoopEnd {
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

    #[must_use]
    pub fn message(&self) -> Option<Arc<str>> {
        match self {
            Self::HookStopped { reason } => Some(Arc::clone(reason)),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct LoopState {
    pub total_usage: Usage,
    pub turn_count: u32,
    pub next_turn: TurnIndex,
    pub context_compacted: bool,
    pub outcome: Option<LoopOutcome>,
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

fn assistant_has_terminal_text(a: &AssistantItem) -> bool {
    !a.phase.is_some_and(AssistantPhase::is_nonterminal)
        && (a
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text(t) if !t.as_str().trim().is_empty()))
            || a.messages_content.as_ref().is_some_and(|n| {
                n.iter().any(
                    |b| matches!(b, MessagesContentBlock::Text(t) if !t.text.trim().is_empty()),
                )
            }))
}

fn rfind_assistant<T>(
    context: &Context,
    range: Range<usize>,
    mut f: impl FnMut(usize, &AssistantItem) -> Option<T>,
) -> Option<T> {
    let items = context.conversations();
    let end = range.end.min(items.len());
    for idx in (range.start.min(end)..end).rev() {
        match items.get(idx)? {
            ConversationItem::Assistant(a) => {
                if let Some(v) = f(idx, a) {
                    return Some(v);
                }
            }
            ConversationItem::ResponsesOutput(h) => {
                for inner in h.items.iter().rev() {
                    if let ConversationItem::Assistant(a) = inner
                        && let Some(v) = f(idx, a)
                    {
                        return Some(v);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[must_use]
pub fn compute_final_output_index(context: &Context, range: Range<usize>) -> Option<usize> {
    rfind_assistant(context, range, |idx, a| {
        assistant_has_terminal_text(a).then_some(idx)
    })
}

#[must_use]
pub fn extract_last_assistant_text(context: &Context, range: Range<usize>) -> Option<String> {
    rfind_assistant(context, range, |_, a| {
        if a.phase.is_some_and(AssistantPhase::is_nonterminal) {
            return None;
        }
        let text = a.text_content();
        (!text.trim().is_empty()).then_some(text)
    })
}
