//! 压缩后上下文确定性重建 Trait（[`ContextReconstructor`]）与预算化默认重建器。
//!
//! 融合 Claude Code `XWe` / `zas`、Grok Build `<system-reminder>` 与 Codex `WorldState` 机制：
//! 压缩完成后不依赖摘要记忆易失工作态，而是按严格 token/字符预算确定性重建近期文件、
//! 已调用 Skills、Plan、活跃后台任务、未消费 Handback、已激活动态工具、活跃目标与环境基线；
//! 完整重建发生异常时自动降级调用 [`ContextReconstructor::reconstruct_fallback`]，绝不阻断压缩。

use std::cmp::Reverse;
use std::collections::HashSet;
use std::str;
use std::sync::Arc;

use aelita_types::basic_types::{ContentBlock, ToolExecOutput};
use aelita_types::context::{ConversationItem, SyntheticReason};
use aelita_types::id::Timestamp;
use aelita_types::prompt::PromptContent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CompactionError;
use crate::types::CompactionCarryover;
use crate::util::grouping::synthetic_compaction_user;
use crate::util::token::estimate_text_tokens;
use crate::util::truncation::{
    allocate_fair_budgets, truncate_middle_bytes, truncate_middle_tokens,
};

/// 压缩后重建预算默认常量（对齐 Claude Code `XWe` 生产参数）。
pub const DEFAULT_MAX_RESTORED_FILES: usize = 5;
pub const DEFAULT_MAX_RESTORED_ARTIFACTS: usize = 5;
pub const DEFAULT_PER_FILE_MAX_TOKENS: u64 = 5_000;
pub const DEFAULT_TOTAL_FILES_MAX_TOKENS: u64 = 50_000;
pub const DEFAULT_PER_SKILL_MAX_TOKENS: u64 = 5_000;
pub const DEFAULT_TOTAL_SKILLS_MAX_TOKENS: u64 = 25_000;
pub const DEFAULT_TASK_COMMAND_MAX_CHARS: usize = 500;
pub const DEFAULT_TASK_DESCRIPTION_MAX_CHARS: usize = 200;
pub const DEFAULT_HANDBACK_TOTAL_MAX_CHARS: usize = 50_000;
pub const DEFAULT_HANDBACK_MIN_ITEM_CHARS: usize = 4_000;

/// 压缩后上下文重建预算配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconstructionBudget {
    pub max_files: usize,
    pub max_artifacts: usize,
    pub per_file_max_tokens: u64,
    pub total_files_max_tokens: u64,
    pub per_skill_max_tokens: u64,
    pub total_skills_max_tokens: u64,
    pub task_command_max_chars: usize,
    pub task_description_max_chars: usize,
    pub handback_total_max_chars: usize,
    pub handback_min_item_chars: usize,
}

impl Default for ReconstructionBudget {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_RESTORED_FILES,
            max_artifacts: DEFAULT_MAX_RESTORED_ARTIFACTS,
            per_file_max_tokens: DEFAULT_PER_FILE_MAX_TOKENS,
            total_files_max_tokens: DEFAULT_TOTAL_FILES_MAX_TOKENS,
            per_skill_max_tokens: DEFAULT_PER_SKILL_MAX_TOKENS,
            total_skills_max_tokens: DEFAULT_TOTAL_SKILLS_MAX_TOKENS,
            task_command_max_chars: DEFAULT_TASK_COMMAND_MAX_CHARS,
            task_description_max_chars: DEFAULT_TASK_DESCRIPTION_MAX_CHARS,
            handback_total_max_chars: DEFAULT_HANDBACK_TOTAL_MAX_CHARS,
            handback_min_item_chars: DEFAULT_HANDBACK_MIN_ITEM_CHARS,
        }
    }
}

/// 待重建的近期读取文件或已保存产物。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredFile {
    pub path: Arc<str>,
    pub content: Arc<str>,
    pub updated_at: Timestamp,
    /// 为 `true` 时视作 Artifact，仅恢复路径引用不内联全文。
    pub is_artifact: bool,
}

/// 待重建的已调用 Skill。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredSkill {
    pub name: Arc<str>,
    pub content: Arc<str>,
    pub invoked_at: Timestamp,
}

/// 待重建的 Plan 文件与 Plan Mode 状态。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredPlan {
    pub path: Option<Arc<str>>,
    pub content: Arc<str>,
    pub in_plan_mode: bool,
}

/// 活跃后台任务类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoredTaskKind {
    Agent,
    Shell,
    Workflow,
}

impl RestoredTaskKind {
    #[inline]
    const fn label(self) -> &'static str {
        match self {
            Self::Agent => "Agent",
            Self::Shell => "Shell",
            Self::Workflow => "Workflow",
        }
    }
}

/// 待重建的活跃后台任务摘要。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredTask {
    pub task_id: Arc<str>,
    pub kind: RestoredTaskKind,
    pub status: Arc<str>,
    pub command: Option<Arc<str>>,
    pub description: Option<Arc<str>>,
    pub output_path: Option<Arc<str>>,
}

/// 待重建的未消费 Peer Handback 消息。
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredHandback {
    pub id: Arc<str>,
    pub source: Arc<str>,
    pub content: Arc<str>,
}

/// 压缩后重建所需的完整运行期状态快照（由外圈 Session / Hook 采集传入，内圈零 I/O，按 C4 故意不派生 `Clone`）。
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconstructionSnapshot {
    pub recent_files: Vec<RestoredFile>,
    pub invoked_skills: Vec<RestoredSkill>,
    pub plan: Option<RestoredPlan>,
    pub active_tasks: Vec<RestoredTask>,
    pub pending_handbacks: Vec<RestoredHandback>,
    pub active_goal: Option<Arc<str>>,
    pub pending_todos: Vec<Arc<str>>,
    pub environment_facts: Vec<(Arc<str>, Arc<str>)>,
    pub transcript_archive_hint: Option<Arc<str>>,
    pub extra_reminders: Vec<Arc<str>>,
}

impl ReconstructionSnapshot {
    /// 快照是否全部为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.recent_files.is_empty()
            && self.invoked_skills.is_empty()
            && self.plan.is_none()
            && self.active_tasks.is_empty()
            && self.pending_handbacks.is_empty()
            && self.active_goal.is_none()
            && self.pending_todos.is_empty()
            && self.environment_facts.is_empty()
            && self.transcript_archive_hint.is_none()
            && self.extra_reminders.is_empty()
    }
}

/// 传递给 [`ContextReconstructor`] 的输入上下文视图。
#[derive(Debug, Clone, Copy)]
pub struct ReconstructionInput<'a> {
    pub snapshot: Option<&'a ReconstructionSnapshot>,
    pub carryover: Option<&'a CompactionCarryover>,
    /// 已保留在压缩后上下文中的最近原文尾部（用于去重，避免重复注入已在尾部出现的文件/Skill）。
    pub retained_tail: &'a [ConversationItem],
    pub bytes_per_token: u64,
    pub now: Timestamp,
}

/// 压缩后上下文重建结果（持有重建出的 `Vec<ConversationItem>`，不派生 `Clone` 防止大容器隐式复制）。
#[derive(Debug, Default, PartialEq)]
pub struct ReconstructionOutput {
    pub items: Vec<ConversationItem>,
    pub restored_files: usize,
    pub restored_artifacts: usize,
    pub restored_skills: usize,
    /// 因单条截断或总预算耗尽需提示模型重新加载的 Skill 名称。
    pub skills_to_reload: Vec<Arc<str>>,
    pub restored_tasks: usize,
    pub restored_handbacks: usize,
    pub truncated_handbacks: usize,
    pub used_fallback: bool,
}

/// 可插拔的压缩后上下文重建接口（`dyn`-compatible，无锁）。
pub trait ContextReconstructor: Send + Sync {
    /// 执行完整预算化上下文重建。
    fn reconstruct(
        &self,
        input: &ReconstructionInput<'_>,
    ) -> Result<ReconstructionOutput, CompactionError>;

    /// 完整重建抛错时的降级兜底重建（仅保留 Plan Mode、未消费 Handback、活跃目标与 Core 能力基线）。
    fn reconstruct_fallback(&self, input: &ReconstructionInput<'_>) -> ReconstructionOutput;
}

/// 默认预算化上下文重建器（对齐 Claude Code `XWe` + `zas` 与 Grok Build `<system-reminder>`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultContextReconstructor {
    pub budget: ReconstructionBudget,
}

impl DefaultContextReconstructor {
    #[must_use]
    pub const fn new(budget: ReconstructionBudget) -> Self {
        Self { budget }
    }
}

impl ContextReconstructor for DefaultContextReconstructor {
    fn reconstruct(
        &self,
        input: &ReconstructionInput<'_>,
    ) -> Result<ReconstructionOutput, CompactionError> {
        let mut out = ReconstructionOutput::default();
        if let Some(state_block) = render_core_and_env_section(input.snapshot, input.carryover) {
            out.items
                .push(make_reminder_item("state", state_block, input.now));
        }

        let Some(snap) = input.snapshot else {
            return Ok(out);
        };
        let tail_index = TailDeduplicationIndex::from_tail(input.retained_tail);

        if let Some(plan) = snap.plan.as_ref() {
            let block = render_plan_section(plan);
            out.items.push(make_reminder_item("plan", block, input.now));
        }

        let (file_block, files_n, artifacts_n) = render_files_section(
            &snap.recent_files,
            &tail_index,
            self.budget,
            input.bytes_per_token,
        );
        out.restored_files = files_n;
        out.restored_artifacts = artifacts_n;
        if let Some(block) = file_block {
            out.items
                .push(make_reminder_item("files", block, input.now));
        }

        let (skill_block, skills_n, reload_names) = render_skills_section(
            &snap.invoked_skills,
            &tail_index,
            self.budget,
            input.bytes_per_token,
        );
        out.restored_skills = skills_n;
        out.skills_to_reload = reload_names;
        if let Some(block) = skill_block {
            out.items
                .push(make_reminder_item("skills", block, input.now));
        }

        if let Some((task_block, count)) = render_tasks_section(&snap.active_tasks, self.budget) {
            out.restored_tasks = count;
            out.items
                .push(make_reminder_item("tasks", task_block, input.now));
        }

        if let Some((hb_block, count, trunc_count)) =
            render_handbacks_section(&snap.pending_handbacks, self.budget)
        {
            out.restored_handbacks = count;
            out.truncated_handbacks = trunc_count;
            out.items
                .push(make_reminder_item("handbacks", hb_block, input.now));
        }

        for (idx, extra) in snap.extra_reminders.iter().enumerate() {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                let mut key = String::with_capacity(24);
                push_u64(&mut key, idx as u64);
                if trimmed.len() == extra.len() {
                    out.items
                        .push(make_reminder_item(&key, Arc::clone(extra), input.now));
                } else {
                    out.items.push(make_reminder_item(&key, trimmed, input.now));
                }
            }
        }

        Ok(out)
    }

    fn reconstruct_fallback(&self, input: &ReconstructionInput<'_>) -> ReconstructionOutput {
        let mut out = ReconstructionOutput {
            used_fallback: true,
            ..ReconstructionOutput::default()
        };

        let mut critical = String::from("<post-compaction-state fallback=\"true\">\n");
        let header_len = critical.len();
        if let Some(carryover) = input.carryover {
            if !carryover.active_dynamic_tools.is_empty() {
                critical.push_str("Active dynamic tools: ");
                push_comma_joined(
                    &mut critical,
                    carryover.active_dynamic_tools.iter().map(|t| t.as_str()),
                );
                critical.push('\n');
            }
            if !carryover.pending_deferred_calls.is_empty() {
                critical.push_str("Pending deferred tool calls: ");
                push_comma_joined(
                    &mut critical,
                    carryover
                        .pending_deferred_calls
                        .iter()
                        .map(|id| id.as_str()),
                );
                critical.push('\n');
            }
        }
        if let Some(snap) = input.snapshot
            && let Some(goal) = snap
                .active_goal
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            critical.push_str("Active goal: ");
            critical.push_str(goal);
            critical.push('\n');
        }
        if critical.len() > header_len {
            critical.push_str("</post-compaction-state>");
            out.items
                .push(make_reminder_item("fallback_state", critical, input.now));
        }

        let Some(snap) = input.snapshot else {
            return out;
        };

        if let Some(plan) = snap.plan.as_ref()
            && plan.in_plan_mode
        {
            let block = render_plan_section(plan);
            out.items
                .push(make_reminder_item("fallback_plan", block, input.now));
        }

        if let Some((hb_block, count, trunc_count)) =
            render_handbacks_section(&snap.pending_handbacks, self.budget)
        {
            out.restored_handbacks = count;
            out.truncated_handbacks = trunc_count;
            out.items.push(make_reminder_item(
                "fallback_handbacks",
                hb_block,
                input.now,
            ));
        }

        out
    }
}

/// 零字符串拷贝的 `retained_tail` 借用索引：
/// 仅借用保尾中的工具结果、系统提醒文本切片与已闭合工具调用的 JSON 参数引用，
/// 避免将整段保尾拼接或序列化为新 `String`，同时不因用户口头提及路径而误跳过重建。
struct TailDeduplicationIndex<'a> {
    text_slices: Vec<&'a str>,
    completed_tool_calls: Vec<(&'a str, &'a Value)>,
}

impl<'a> TailDeduplicationIndex<'a> {
    fn from_tail(retained_tail: &'a [ConversationItem]) -> Self {
        if retained_tail.is_empty() {
            return Self {
                text_slices: Vec::new(),
                completed_tool_calls: Vec::new(),
            };
        }

        let mut result_ids: HashSet<&'a str> = HashSet::new();
        let mut text_slices: Vec<&'a str> = Vec::new();

        for item in retained_tail {
            match item {
                ConversationItem::ToolResult(tr) => {
                    result_ids.insert(tr.tool_call_id.as_str());
                    for part in &tr.content {
                        if let ToolExecOutput::Text(t) = part
                            && !t.as_str().is_empty()
                        {
                            text_slices.push(t.as_str());
                        }
                    }
                }
                ConversationItem::User(user)
                    if user.synthetic_reason == SyntheticReason::SystemReminder =>
                {
                    for part in &user.prompt.content {
                        if let PromptContent::Text(t) = part
                            && !t.as_str().is_empty()
                        {
                            text_slices.push(t.as_str());
                        }
                    }
                }
                _ => {}
            }
        }

        let mut completed_tool_calls = Vec::new();
        if !result_ids.is_empty() {
            for item in retained_tail {
                if let ConversationItem::Assistant(assistant) = item {
                    for block in &assistant.content {
                        if let ContentBlock::ToolUse(tu) = block
                            && result_ids.contains(tu.id.as_str())
                        {
                            completed_tool_calls.push((tu.name.as_str(), &tu.input.0));
                        }
                    }
                }
            }
        }

        Self {
            text_slices,
            completed_tool_calls,
        }
    }

    fn is_empty(&self) -> bool {
        self.text_slices.is_empty() && self.completed_tool_calls.is_empty()
    }

    fn has_completed_tool_mention(&self, needle: &str) -> bool {
        self.completed_tool_calls
            .iter()
            .any(|&(name, input)| name.contains(needle) || json_value_contains_str(input, needle))
    }

    fn has_tag_attribute(&self, tag_prefix: &str, attr_value: &str) -> bool {
        self.text_slices.iter().any(|slice| {
            let mut rest = *slice;
            while let Some(pos) = rest.find(tag_prefix) {
                let Some(after) = rest.get(pos.saturating_add(tag_prefix.len())..) else {
                    break;
                };
                if let Some(after_val) = after.strip_prefix(attr_value)
                    && after_val.starts_with('"')
                {
                    return true;
                }
                rest = after;
            }
            false
        })
    }

    fn already_has_file(&self, path: &str, content: &str, is_artifact: bool) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.has_tag_attribute("<restored-file path=\"", path)
            || self.has_tag_attribute("<restored-artifact path=\"", path)
            || self.has_completed_tool_mention(path)
        {
            return true;
        }
        if is_artifact {
            return self.text_slices.iter().any(|s| s.contains(path));
        }
        let trimmed = content.trim();
        trimmed.len() >= 32 && self.text_slices.iter().any(|s| s.contains(trimmed))
    }

    fn already_has_skill(&self, name: &str, content: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.has_tag_attribute("<restored-skill name=\"", name)
            || self.has_completed_tool_mention(name)
        {
            return true;
        }
        let trimmed = content.trim();
        trimmed.len() >= 32 && self.text_slices.iter().any(|s| s.contains(trimmed))
    }
}

fn json_value_contains_str(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(s) => s.contains(needle),
        Value::Array(arr) => arr.iter().any(|v| json_value_contains_str(v, needle)),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains(needle) || json_value_contains_str(v, needle)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn push_comma_joined<'a>(out: &mut String, iter: impl Iterator<Item = &'a str>) {
    for (idx, item) in iter.enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(item);
    }
}

fn render_core_and_env_section(
    snap: Option<&ReconstructionSnapshot>,
    carryover: Option<&CompactionCarryover>,
) -> Option<String> {
    let mut out = String::from("<system-reminder type=\"post_compaction_state\">\n");
    let header_len = out.len();

    if let Some(carryover) = carryover {
        if !carryover.active_dynamic_tools.is_empty() {
            out.push_str("- Active dynamic tools: ");
            push_comma_joined(
                &mut out,
                carryover.active_dynamic_tools.iter().map(|t| t.as_str()),
            );
            out.push('\n');
        }
        if !carryover.pending_deferred_calls.is_empty() {
            out.push_str("- Pending deferred tool calls: ");
            push_comma_joined(
                &mut out,
                carryover
                    .pending_deferred_calls
                    .iter()
                    .map(|id| id.as_str()),
            );
            out.push('\n');
        }
        if let Some(gen_id) = carryover.cwd_generation {
            out.push_str("- Working directory generation: ");
            push_u64(&mut out, gen_id);
            out.push('\n');
        }
    }
    if let Some(snap) = snap {
        if let Some(goal) = snap
            .active_goal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push_str("- Active goal: ");
            out.push_str(goal);
            out.push('\n');
        }
        if !snap.pending_todos.is_empty() {
            out.push_str("- Pending TODOs:\n");
            for todo in &snap.pending_todos {
                let trimmed = todo.trim();
                if !trimmed.is_empty() {
                    out.push_str("  - ");
                    out.push_str(trimmed);
                    out.push('\n');
                }
            }
        }
        if !snap.environment_facts.is_empty() {
            out.push_str("- Environment:\n");
            for (k, v) in &snap.environment_facts {
                out.push_str("  - ");
                out.push_str(k);
                out.push_str(": ");
                out.push_str(v);
                out.push('\n');
            }
        }
        if let Some(hint) = snap
            .transcript_archive_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push_str("- Pre-compaction transcript archive path: ");
            out.push_str(hint);
            out.push('\n');
        }
    }

    if out.len() == header_len {
        None
    } else {
        out.push_str("</system-reminder>");
        Some(out)
    }
}

fn render_plan_section(plan: &RestoredPlan) -> String {
    let mode_attr = if plan.in_plan_mode {
        "active"
    } else {
        "reference"
    };
    let trimmed_content = plan.content.trim();
    let est_cap = 128_usize
        .saturating_add(plan.path.as_deref().map_or(0, str::len))
        .saturating_add(trimmed_content.len());
    let mut out = String::with_capacity(est_cap);
    out.push_str("<system-reminder type=\"restored_plan\" mode=\"");
    out.push_str(mode_attr);
    out.push_str("\">\n");
    if let Some(path) = plan.path.as_deref() {
        out.push_str("Plan path: ");
        out.push_str(path);
        out.push('\n');
    }
    if plan.in_plan_mode {
        out.push_str("Plan mode is active.\n");
    }
    out.push_str(trimmed_content);
    out.push_str("\n</system-reminder>");
    out
}

fn render_files_section(
    files: &[RestoredFile],
    tail_index: &TailDeduplicationIndex<'_>,
    budget: ReconstructionBudget,
    bpt: u64,
) -> (Option<String>, usize, usize) {
    if files.is_empty() {
        return (None, 0, 0);
    }

    let mut ordered: Vec<&RestoredFile> = files.iter().collect();
    ordered.sort_by_key(|a| Reverse(a.updated_at));

    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(ordered.len());
    let mut remaining_tokens = budget.total_files_max_tokens;
    let mut restored_files = 0_usize;
    let mut restored_artifacts = 0_usize;
    let mut out = String::from("<system-reminder type=\"restored_files\">\n");
    let header_len = out.len();

    for file in ordered {
        let path = file.path.trim();
        if path.is_empty()
            || !seen_paths.insert(path)
            || tail_index.already_has_file(path, &file.content, file.is_artifact)
        {
            continue;
        }
        if file.is_artifact {
            if restored_artifacts >= budget.max_artifacts {
                continue;
            }
            out.push_str("<restored-artifact path=\"");
            out.push_str(path);
            out.push_str("\" />\n");
            restored_artifacts = restored_artifacts.saturating_add(1);
            continue;
        }

        if restored_files >= budget.max_files || remaining_tokens == 0 {
            continue;
        }

        let per_file_cap = budget.per_file_max_tokens.min(remaining_tokens);
        let excerpt = truncate_middle_tokens(&file.content, per_file_cap, bpt);
        let used = estimate_text_tokens(&excerpt, bpt).max(1);
        if used > remaining_tokens {
            continue;
        }

        out.push_str("<restored-file path=\"");
        out.push_str(path);
        out.push_str("\">\n");
        out.push_str(&excerpt);
        out.push_str("\n</restored-file>\n");
        remaining_tokens = remaining_tokens.saturating_sub(used);
        restored_files = restored_files.saturating_add(1);
    }

    if out.len() == header_len {
        (None, 0, 0)
    } else {
        out.push_str("</system-reminder>");
        (Some(out), restored_files, restored_artifacts)
    }
}

fn render_skills_section(
    skills: &[RestoredSkill],
    tail_index: &TailDeduplicationIndex<'_>,
    budget: ReconstructionBudget,
    bpt: u64,
) -> (Option<String>, usize, Vec<Arc<str>>) {
    if skills.is_empty() {
        return (None, 0, Vec::new());
    }

    let mut ordered: Vec<&RestoredSkill> = skills.iter().collect();
    ordered.sort_by_key(|a| Reverse(a.invoked_at));

    let mut seen_names: HashSet<&str> = HashSet::with_capacity(ordered.len());
    let mut remaining_tokens = budget.total_skills_max_tokens;
    let mut restored_skills = 0_usize;
    let mut skills_to_reload = Vec::new();
    let mut out = String::from("<system-reminder type=\"restored_skills\">\n");
    let header_len = out.len();

    for skill in ordered {
        let name = skill.name.trim();
        if name.is_empty()
            || !seen_names.insert(name)
            || tail_index.already_has_skill(name, &skill.content)
        {
            continue;
        }
        if remaining_tokens == 0 {
            skills_to_reload.push(Arc::clone(&skill.name));
            continue;
        }

        let full_tokens = estimate_text_tokens(&skill.content, bpt);
        let cap = budget.per_skill_max_tokens.min(remaining_tokens);
        let excerpt = truncate_middle_tokens(&skill.content, cap, bpt);
        let was_truncated = full_tokens > cap || excerpt.len() < skill.content.len();
        if was_truncated {
            skills_to_reload.push(Arc::clone(&skill.name));
        }

        let used = estimate_text_tokens(&excerpt, bpt).max(1);
        out.push_str("<restored-skill name=\"");
        out.push_str(name);
        out.push_str("\">\n");
        out.push_str(&excerpt);
        out.push_str("\n</restored-skill>\n");
        remaining_tokens = remaining_tokens.saturating_sub(used);
        restored_skills = restored_skills.saturating_add(1);
    }

    if !skills_to_reload.is_empty() {
        out.push_str("Skills truncated or omitted by reconstruction budget: ");
        push_comma_joined(&mut out, skills_to_reload.iter().map(Arc::as_ref));
        out.push('\n');
    }

    if out.len() == header_len {
        (None, 0, skills_to_reload)
    } else {
        out.push_str("</system-reminder>");
        (Some(out), restored_skills, skills_to_reload)
    }
}

fn render_tasks_section(
    tasks: &[RestoredTask],
    budget: ReconstructionBudget,
) -> Option<(String, usize)> {
    if tasks.is_empty() {
        return None;
    }

    let mut out = String::from("<system-reminder type=\"restored_tasks\">\n");
    for task in tasks {
        out.push_str("- [");
        out.push_str(task.kind.label());
        out.push_str("] id=");
        out.push_str(&task.task_id);
        out.push_str(" status=");
        out.push_str(&task.status);
        if let Some(cmd) = task.command.as_deref() {
            let cut = truncate_chars_prefix(cmd, budget.task_command_max_chars);
            out.push_str(" cmd=\"");
            push_escaped_inline(&mut out, cut);
            out.push('"');
        }
        if let Some(desc) = task.description.as_deref() {
            let cut = truncate_chars_prefix(desc, budget.task_description_max_chars);
            out.push_str(" desc=\"");
            push_escaped_inline(&mut out, cut);
            out.push('"');
        }
        if let Some(out_path) = task.output_path.as_deref() {
            out.push_str(" output=");
            out.push_str(out_path);
        }
        out.push('\n');
    }
    out.push_str("</system-reminder>");

    Some((out, tasks.len()))
}

fn render_handbacks_section(
    handbacks: &[RestoredHandback],
    budget: ReconstructionBudget,
) -> Option<(String, usize, usize)> {
    if handbacks.is_empty() {
        return None;
    }

    let lengths: Vec<usize> = handbacks.iter().map(|h| h.content.len()).collect();
    let total_budget = budget
        .handback_total_max_chars
        .max(budget.handback_min_item_chars);
    let grants = allocate_fair_budgets(&lengths, total_budget);

    let est_cap = grants
        .iter()
        .copied()
        .fold(64_usize, usize::saturating_add)
        .saturating_add(handbacks.len().saturating_mul(64));
    let mut out = String::with_capacity(est_cap.min(256 * 1024));
    out.push_str("<system-reminder type=\"restored_handbacks\">\n");
    let mut restored = 0_usize;
    let mut truncated = 0_usize;

    for (hb, grant) in handbacks.iter().zip(grants) {
        let effective_grant = grant.max(hb.content.len().min(budget.handback_min_item_chars));
        let excerpt =
            truncate_middle_bytes(&hb.content, effective_grant, "\n[…handback truncated…]\n");
        if excerpt.len() < hb.content.len() {
            truncated = truncated.saturating_add(1);
        }
        out.push_str("<peer-handback id=\"");
        out.push_str(&hb.id);
        out.push_str("\" source=\"");
        out.push_str(&hb.source);
        out.push_str("\">\n");
        out.push_str(&excerpt);
        out.push_str("\n</peer-handback>\n");
        restored = restored.saturating_add(1);
    }
    out.push_str("</system-reminder>");

    Some((out, restored, truncated))
}

fn truncate_chars_prefix(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    if s.len() <= max_chars {
        return s;
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => s.split_at(byte_idx).0,
        None => s,
    }
}

fn push_escaped_inline(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
}

fn push_u64(out: &mut String, mut n: u64) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0_u8; 20];
    let mut idx = buf.len();
    while n > 0 {
        idx = idx.saturating_sub(1);
        if let Some(slot) = buf.get_mut(idx) {
            *slot = b'0' + (n % 10) as u8;
        }
        n /= 10;
    }
    if let Some(slice) = buf.get(idx..) {
        for &digit in slice {
            out.push(char::from(digit));
        }
    }
}

fn make_reminder_item(key: &str, text: impl Into<Arc<str>>, now: Timestamp) -> ConversationItem {
    synthetic_compaction_user(
        "reconstruct",
        key,
        text,
        SyntheticReason::SystemReminder,
        now,
    )
}
