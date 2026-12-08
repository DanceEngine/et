//! `AgentLoop` 跨轮状态与终态枚举。

use aelita_events::{LoopOutcome, TurnInterruptReason};
use aelita_hooks::LoopStateSnapshot;
use aelita_tools::DeferredToolOutcome;
use aelita_types::{
    context::{Context, ConversationItem},
    id::{DurationMs, PromptId, TurnIndex},
    protocol::{AssistantPhase, StopReason, Usage},
};
use std::{slice, sync::Arc};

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

pub(crate) fn item_terminal_text(context: &Context, idx: usize) -> Option<String> {
    let sub = match context.conversations().get(idx)? {
        ConversationItem::ResponsesOutput(hist) => hist.items.as_slice(),
        other => slice::from_ref(other),
    };
    sub.iter().rev().find_map(|inner| match inner {
        ConversationItem::Assistant(asst)
            if !asst.phase.is_some_and(AssistantPhase::is_nonterminal) =>
        {
            let text = asst.text_content();
            (!text.trim().is_empty()).then_some(text)
        }
        _ => None,
    })
}
