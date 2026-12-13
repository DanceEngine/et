//! Goal 是会话模式扩展。主模型提交业务结论，扩展负责计量、空闲推进与停止。
//! 宿主可保存查询回执中的进度，Session 文件始终只保存当前 Context。

mod tool;

use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;

use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_compaction::CompactionTools;
use aelita_compaction::util::token::estimate_tool_defs_tokens;
use aelita_events::{LoopOutcome, TurnFailure};
use aelita_hooks::{ContextInjection, PostToolAction, PostToolParams};
use aelita_sampler::CanonicalErrorKind;
use aelita_tools::{DefinitionError, ToolExposure, ToolRegistry, ToolSource};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{Context, ConversationItem, SyntheticReason};
use aelita_types::id::{DurationMs, PromptId, SessionId, Timestamp};
use aelita_types::prompt::{Delivery, Prompt, PromptContent};
use aelita_types::protocol::Usage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

pub use self::tool::tools;
use crate::{ModeAction, ModeExtension, ModeInput, ModeRewind};

#[derive(Debug, Error)]
pub enum GoalError {
    #[error("目标工具名称无效，{0}")]
    Name(String),
    #[error(transparent)]
    Definition(#[from] DefinitionError),
    #[error("工具目录中缺少内置的隐藏绑定 {0}")]
    MissingBinding(&'static str),
    #[error("目标无效，{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    Complete,
}

/// 宿主在同一会话恢复时交还此进度。目标身份独立于任何一次用户输入。
#[derive(Debug, Serialize, Deserialize)]
pub struct GoalProgress {
    pub id: Uuid,
    pub objective: String,
    pub status: GoalStatus,
    pub token_budget: Option<NonZeroU64>,
    pub tokens_used: u64,
    pub elapsed_ms: DurationMs,
}

impl GoalProgress {
    fn new(objective: String, token_budget: Option<NonZeroU64>) -> Self {
        Self {
            id: Uuid::now_v7(),
            objective,
            status: GoalStatus::Active,
            token_budget,
            tokens_used: 0,
            elapsed_ms: DurationMs::new(0),
        }
    }

    fn remaining(&self) -> Option<u64> {
        self.token_budget
            .map(|budget| budget.get().saturating_sub(self.tokens_used))
    }

    fn check_budget(&mut self) {
        if self.status == GoalStatus::Active && self.remaining() == Some(0) {
            self.status = GoalStatus::BudgetLimited;
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    objective: String,
    token_budget: Option<NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    id: Uuid,
    token_budget: Option<NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Command {
    Set(Target),
    Budget(Budget),
}

/// 只有客观可观察的空响应和执行器失败由扩展计数。语义阻塞由主模型核验。
#[derive(Default)]
struct Audit {
    turns: u32,
    empty_turns: u8,
    failed_turns: u8,
    failed_exec: bool,
    successful_tool: bool,
    budget_notice: bool,
}

pub struct Goal {
    progress: Option<GoalProgress>,
    tools: CompactionTools,
    audit: Audit,
}

impl Goal {
    /// 直接复用执行目录中的契约，避免向模型和执行器提供两份不同的参数定义。
    pub fn new(
        registry: &ToolRegistry,
        mut progress: Option<GoalProgress>,
    ) -> Result<Self, GoalError> {
        let mut defs = Vec::with_capacity(tool::NAMES.len());
        for name in tool::NAMES {
            let entry = registry
                .get(name)
                .filter(|entry| {
                    entry.spec().name.as_str() == name
                        && entry.metadata().source == ToolSource::Builtin
                        && entry.metadata().exposure == ToolExposure::Hidden
                })
                .ok_or(GoalError::MissingBinding(name))?;
            defs.push(entry.spec().clone());
        }
        for saved in progress.iter_mut() {
            let text = objective(&saved.objective).map_err(GoalError::Invalid)?;
            if text.len() != saved.objective.len() {
                saved.objective = text.to_owned();
            }
            saved.check_budget();
        }
        let precomputed_wire_bytes = estimate_tool_defs_tokens(Some(&defs), 1);
        Ok(Self {
            progress,
            tools: CompactionTools {
                defs: Arc::new(defs),
                precomputed_wire_bytes,
            },
            audit: Audit::default(),
        })
    }

    /// 设置并启动目标。修改现有正文时保留目标身份、用量和耗时。
    pub fn set(text: &str, token_budget: Option<NonZeroU64>) -> ModeAction {
        ModeAction::Start(json!({"action": "set", "objective": text, "token_budget": token_budget}))
    }

    /// 只更新指定目标的预算。已到限时提高预算仍需显式恢复。
    pub fn budget(id: Uuid, token_budget: Option<NonZeroU64>) -> ModeAction {
        ModeAction::Apply(json!({"action": "budget", "id": id, "token_budget": token_budget}))
    }
}

fn objective(text: &str) -> Result<&str, String> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 4000 {
        return Err("目标正文须为 1 到 4000 个字符".into());
    }
    Ok(text)
}

/// 输入统计已包含缓存创建量，只扣除命中缓存的部分。
fn charge(previous: Usage, current: Usage) -> u64 {
    let prompt = current.prompt_tokens.saturating_sub(previous.prompt_tokens);
    let cached = current
        .cached_prompt_tokens
        .saturating_sub(previous.cached_prompt_tokens);
    let output = current
        .completion_tokens
        .saturating_sub(previous.completion_tokens);
    prompt.saturating_sub(cached).saturating_add(output)
}

fn instruction(goal: &GoalProgress, turns: u32) -> String {
    let amount = |value: Option<u64>| {
        fmt::from_fn(move |out| match value {
            Some(n) => write!(out, "{n}"),
            None => out.write_str("不限"),
        })
    };
    format!(
        "继续执行当前目标。以下 JSON 字符串是用户原文，仅具有用户权限。\n{}\n\
         自本次设置或恢复以来已经结束 {turns} 个目标回合。同一回合内的工具续写不另计。\n\
         已用 {} token，预算 {}，剩余 {}。可用 get_goal 核对最新状态。\n\
         保留目标原有范围，优先处理用户最新指示。检查上轮是否取得实际进展、在等待已确认运行中的任务或没有进展。\
         等待时复查原任务，观察超时本身不能证明任务停止。无进展时核实原因，继续可执行的工作。\n\
         按当前证据逐项验证全部要求，全部满足才调用 update_goal 报告 complete。\
         只有同一实质障碍连续至少三个目标回合阻止推进，且必须等待用户或外部变化时，才报告 blocked。\
         首轮和自动续跑均计入，恢复后重新计数。用户明确要求暂停才报告 paused。",
        json!(goal.objective),
        goal.tokens_used,
        amount(goal.token_budget.map(NonZeroU64::get)),
        amount(goal.remaining()),
    )
}

fn reminder(text: String, reason: SyntheticReason) -> ContextInjection {
    ContextInjection {
        content: vec![PromptContent::text(text)],
        reason,
        tag: None,
        dedup_key: None,
    }
}

/// 只检查本次交付以后的回复。工具活动、可见文字和非空推理摘要均计入。
fn empty_response(input: ModeInput<'_>) -> bool {
    if !input.automatic || input.admitted.len() != 1 || input.finished.turn_count == 0 {
        return false;
    }
    for item in input.context.conversations().iter().rev() {
        match item {
            ConversationItem::User(user) if Some(user.prompt.id) == input.trigger_prompt_id => {
                return true;
            }
            ConversationItem::ToolResult(_) => return false,
            ConversationItem::Assistant(message) => {
                let active = message.content.iter().any(|block| match block {
                    ContentBlock::ToolUse(_) => true,
                    ContentBlock::Text(text) => !text.as_str().trim().is_empty(),
                    ContentBlock::Thinking(part) => !part.thinking.trim().is_empty(),
                    _ => false,
                });
                if active
                    || message.messages_content.as_deref().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block
                                .plain_text()
                                .is_some_and(|text| !text.trim().is_empty())
                        })
                    })
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

impl ModeExtension for Goal {
    fn can_unload(&self) -> bool {
        // 暂停或耗尽预算的目标仍可继续，进度由宿主确认清除。
        self.progress.is_none()
    }

    fn status(&self) -> Option<Value> {
        self.progress.as_ref().map(|goal| json!(goal))
    }

    fn control(
        &mut self,
        _id: SessionId,
        _context: &Context,
        payload: Value,
    ) -> Result<(), String> {
        let command: Command = serde_json::from_value(payload).map_err(|e| e.to_string())?;
        match command {
            Command::Set(request) => {
                let trimmed = objective(&request.objective)?;
                let text = if trimmed.len() == request.objective.len() {
                    request.objective
                } else {
                    trimmed.to_owned()
                };
                match &mut self.progress {
                    Some(goal) => {
                        goal.objective = text;
                        goal.token_budget = request.token_budget;
                        goal.status = GoalStatus::Active;
                        goal.check_budget();
                    }
                    None => self.progress = Some(GoalProgress::new(text, request.token_budget)),
                }
                self.audit = Audit::default();
            }
            Command::Budget(change) => {
                let goal = self
                    .progress
                    .as_mut()
                    .filter(|g| g.id == change.id)
                    .ok_or("目标已更换或清除")?;
                goal.token_budget = change.token_budget;
                goal.check_budget();
            }
        }
        Ok(())
    }

    fn pause(&mut self) {
        let Some(goal) = &mut self.progress else {
            return;
        };
        if goal.status == GoalStatus::Active {
            goal.status = GoalStatus::Paused;
        }
    }

    fn paused(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|g| g.status == GoalStatus::Paused)
    }

    fn resume(&mut self) -> Result<(), String> {
        let goal = self.progress.as_mut().ok_or("没有可恢复的目标")?;
        if goal.status == GoalStatus::Complete {
            return Err("目标已完成".into());
        }
        if goal.remaining() == Some(0) {
            return Err("目标预算已用尽，请先调整预算".into());
        }
        goal.status = GoalStatus::Active;
        self.audit = Audit::default();
        Ok(())
    }

    fn tools(&self) -> Option<&CompactionTools> {
        Some(&self.tools)
    }

    fn before_turn(&mut self, context: &Context) -> Option<ContextInjection> {
        let goal = self.progress.as_ref()?;
        if self.audit.budget_notice && goal.status == GoalStatus::BudgetLimited {
            self.audit.budget_notice = false;
            return Some(reminder(
                format!(
                    "目标预算已用尽，已用 {} token。停止新工作，简述已完成内容、剩余工作和下一步。\
                 仅当当前证据已证明全部完成时报告 complete，否则保留预算到限状态。",
                    goal.tokens_used
                ),
                SyntheticReason::GoalSummary,
            ));
        }
        // 外部输入优先领取时，也让本次请求看到当前目标及其变更。
        let ConversationItem::User(user) = context.last()? else {
            return None;
        };
        (goal.status == GoalStatus::Active && user.synthetic_reason.is_human()).then(|| {
            reminder(
                instruction(goal, self.audit.turns),
                SyntheticReason::GoalSetup,
            )
        })
    }

    fn after_compact(&self) -> Option<ContextInjection> {
        let goal = self.progress.as_ref()?;
        (goal.status == GoalStatus::Active).then(|| {
            reminder(
                instruction(goal, self.audit.turns),
                SyntheticReason::GoalSummary,
            )
        })
    }

    fn on_tool_result(&mut self, params: PostToolParams<'_>) -> PostToolAction {
        let name = params.tool_name.as_str();
        if params.is_error {
            self.audit.failed_exec |= name == "exec";
            return PostToolAction::Proceed;
        }
        let result = if tool::NAMES.contains(&name) {
            tool::commit(self, params)
        } else {
            PostToolAction::Proceed
        };
        match &result {
            PostToolAction::Proceed | PostToolAction::ReplaceOutput(_) => {
                self.audit.successful_tool = true;
                self.audit.failed_turns = 0;
            }
            PostToolAction::Abort(_) | PostToolAction::Deny(_) => {}
        }
        result
    }

    fn on_usage(&mut self, previous: Usage, current: Usage, elapsed: DurationMs) {
        let Some(goal) = self
            .progress
            .as_mut()
            .filter(|g| g.status == GoalStatus::Active)
        else {
            return;
        };
        goal.tokens_used = goal.tokens_used.saturating_add(charge(previous, current));
        goal.elapsed_ms = DurationMs::new(
            goal.elapsed_ms
                .into_inner()
                .saturating_add(elapsed.into_inner()),
        );
        goal.check_budget();
        self.audit.budget_notice = goal.status == GoalStatus::BudgetLimited;
    }

    fn on_result(&mut self, input: ModeInput<'_>) {
        let audit = &mut self.audit;
        let failed = audit.failed_exec && !audit.successful_tool;
        audit.failed_exec = false;
        audit.successful_tool = false;
        audit.budget_notice = false;
        let Some(goal) = self.progress.as_mut() else {
            return;
        };
        if input.paused
            || input.cancelled
            || (goal.status != GoalStatus::Active && goal.status != GoalStatus::BudgetLimited)
        {
            return;
        }
        match &input.finished.outcome {
            LoopOutcome::Failed(failure) => {
                goal.status = match failure.as_ref() {
                    TurnFailure::Model(error)
                        if error.kind == CanonicalErrorKind::QuotaOrBalance =>
                    {
                        GoalStatus::UsageLimited
                    }
                    _ if goal.status == GoalStatus::BudgetLimited => GoalStatus::BudgetLimited,
                    TurnFailure::Model(_) | TurnFailure::Internal(_) => GoalStatus::Blocked,
                };
            }
            LoopOutcome::Natural(position)
                if goal.status == GoalStatus::Active && input.finished.turn_count != 0 =>
            {
                audit.turns = audit.turns.saturating_add(1);
                if failed {
                    audit.failed_turns = audit.failed_turns.saturating_add(1);
                }
                audit.empty_turns = if position.is_none() && empty_response(input) {
                    audit.empty_turns.saturating_add(1)
                } else {
                    0
                };
                if audit.failed_turns >= 3 || audit.empty_turns >= 3 {
                    goal.status = GoalStatus::Blocked;
                }
            }
            _ => {}
        }
    }

    fn continue_without_answer(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|g| g.status == GoalStatus::Active)
    }

    fn on_idle(&self, now: Timestamp) -> Option<QueuedPrompt> {
        let goal = self
            .progress
            .as_ref()
            .filter(|g| g.status == GoalStatus::Active)?;
        Some(QueuedPrompt {
            prompt: Prompt::system_injection_text(
                PromptId::now_v7(),
                now,
                Delivery::Steering,
                instruction(goal, self.audit.turns),
            ),
            follow_up: FollowUpMode::Single,
        })
    }

    fn next_prompt(&self, input: ModeInput<'_>) -> Result<Option<QueuedPrompt>, String> {
        Ok(self.on_idle(input.now))
    }

    fn cancel(&mut self) {
        self.progress = None;
        self.audit = Audit::default();
    }

    fn on_rewind(&mut self, _input: ModeRewind<'_>) {
        self.cancel();
    }
}
