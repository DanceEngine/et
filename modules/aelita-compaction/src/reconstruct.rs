//! 按调用方提供的快照与可用预算重建压缩后的会话提醒。

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;

use aelita_types::basic_types::ToolExecOutput;
use aelita_types::context::{ConversationItem, SyntheticReason};
use aelita_types::id::Timestamp;
use aelita_types::prompt::PromptContent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::CompactionCarryover;
use crate::util::grouping::synthetic_compaction_user;
use crate::util::summary::neutralize_boundary_tags;
use crate::util::token::{estimate_item_tokens, estimate_items_tokens, estimate_text_tokens};
use crate::util::truncation::{allocate_fair_budgets, truncate_middle_tokens};

pub const DEFAULT_MAX_RESTORED_FILES: usize = 5;
pub const DEFAULT_MAX_RESTORED_ARTIFACTS: usize = 5;
pub const DEFAULT_PER_FILE_MAX_TOKENS: u64 = 5_000;
pub const DEFAULT_TOTAL_FILES_MAX_TOKENS: u64 = 50_000;
pub const DEFAULT_PER_SKILL_MAX_TOKENS: u64 = 5_000;
pub const DEFAULT_TOTAL_SKILLS_MAX_TOKENS: u64 = 25_000;
pub const DEFAULT_TASK_COMMAND_MAX_CHARS: usize = 500;
pub const DEFAULT_TASK_DESCRIPTION_MAX_CHARS: usize = 200;
pub const DEFAULT_HANDBACK_TOTAL_MAX_CHARS: usize = 50_000;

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
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredFile {
    pub path: Arc<str>,
    pub content: Arc<str>,
    pub updated_at: Timestamp,
    pub is_artifact: bool,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredSkill {
    pub name: Arc<str>,
    pub content: Arc<str>,
    pub invoked_at: Timestamp,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredPlan {
    pub path: Option<Arc<str>>,
    pub content: Arc<str>,
    pub in_plan_mode: bool,
}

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

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredTask {
    pub task_id: Arc<str>,
    pub kind: RestoredTaskKind,
    pub status: Arc<str>,
    pub command: Option<Arc<str>>,
    pub description: Option<Arc<str>>,
    pub output_path: Option<Arc<str>>,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredHandback {
    pub id: Arc<str>,
    pub source: Arc<str>,
    pub content: Arc<str>,
}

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

#[derive(Debug, Clone, Copy)]
pub struct ReconstructionInput<'a> {
    pub snapshot: Option<&'a ReconstructionSnapshot>,
    pub carryover: Option<&'a CompactionCarryover>,
    pub retained_tail: &'a [ConversationItem],
    pub bytes_per_token: u64,
    pub now: Timestamp,
}

#[derive(Debug, Default, PartialEq)]
pub struct ReconstructionOutput {
    pub items: Vec<ConversationItem>,
    pub restored_files: usize,
    pub restored_artifacts: usize,
    pub restored_skills: usize,
    pub skills_to_reload: Vec<Arc<str>>,
    pub restored_tasks: usize,
    pub restored_handbacks: usize,
    pub truncated_handbacks: usize,
    pub used_fallback: bool,
    /// 活跃目标、待执行调用或计划模式正文无法完整装入剩余空间。
    pub missing_critical_state: bool,
}

/// 完整重建超出可用空间时，保留当前目标、活跃计划和待交还结果。
#[must_use]
pub fn reconstruct_context(
    input: &ReconstructionInput<'_>,
    budget: ReconstructionBudget,
    available_tokens: u64,
) -> ReconstructionOutput {
    let mut output = ReconstructionOutput::default();
    output.items.extend(
        render_core_and_env_section(input.snapshot, input.carryover)
            .map(|body| make_reminder_item("state", body, input.now)),
    );
    restore_snapshot(input, budget, &mut output);
    if estimate_items_tokens(&output.items, input.bytes_per_token) <= available_tokens {
        return output;
    }

    // 完整恢复超窗时逐项验收关键态，避免在任意位置切断提醒边界。
    let mut remaining = available_tokens;
    let mut critical = ReconstructionOutput {
        used_fallback: true,
        ..ReconstructionOutput::default()
    };
    let mut state = String::from("<post-compaction-state fallback=\"true\">\n");
    let header = state.len();
    append_carryover_and_goal(&mut state, input.carryover, input.snapshot, "");
    if state.len() > header {
        state.push_str("</post-compaction-state>");
        let item = make_reminder_item("fallback_state", state, input.now);
        let cost = estimate_item_tokens(&item, input.bytes_per_token);
        if cost <= remaining {
            critical.items.push(item);
            remaining -= cost;
        } else {
            critical.missing_critical_state = true;
        }
    }
    let Some(data) = input.snapshot else {
        return critical;
    };
    critical.skills_to_reload = data
        .invoked_skills
        .iter()
        .map(|skill| Arc::clone(&skill.name))
        .collect();
    let plan = data
        .plan
        .as_ref()
        .filter(|plan| plan.in_plan_mode)
        .map(|plan| make_reminder_item("fallback_plan", render_plan_section(plan), input.now));
    critical.items.extend(plan.filter(|item| {
        let cost = estimate_item_tokens(item, input.bytes_per_token);
        if cost > remaining {
            critical.missing_critical_state = true;
            return false;
        }
        remaining -= cost;
        true
    }));
    let Some((body, count, truncated)) = render_handbacks_section(&data.pending_handbacks, budget)
    else {
        return critical;
    };
    let item = make_reminder_item("fallback_handbacks", body, input.now);
    if estimate_item_tokens(&item, input.bytes_per_token) <= remaining {
        critical.items.push(item);
        critical.restored_handbacks = count;
        critical.truncated_handbacks = truncated;
    }
    critical
}

fn restore_snapshot(
    input: &ReconstructionInput<'_>,
    budget: ReconstructionBudget,
    out: &mut ReconstructionOutput,
) {
    let Some(data) = input.snapshot else { return };
    let tail = TailDeduplicationIndex::from_tail(input.retained_tail);
    out.items.extend(
        data.plan
            .as_ref()
            .map(|plan| make_reminder_item("plan", render_plan_section(plan), input.now)),
    );
    let (files, count, artifacts) =
        render_files_section(&data.recent_files, &tail, budget, input.bytes_per_token);
    out.restored_files = count;
    out.restored_artifacts = artifacts;
    out.items
        .extend(files.map(|body| make_reminder_item("files", body, input.now)));

    let (skills, count, reload) =
        render_skills_section(&data.invoked_skills, &tail, budget, input.bytes_per_token);
    out.restored_skills = count;
    out.skills_to_reload = reload;
    out.items
        .extend(skills.map(|body| make_reminder_item("skills", body, input.now)));

    out.restored_tasks = data.active_tasks.len();
    out.items.extend(
        render_tasks_section(&data.active_tasks, budget)
            .map(|body| make_reminder_item("tasks", body, input.now)),
    );
    out.items.extend(
        render_handbacks_section(&data.pending_handbacks, budget).map(
            |(body, restored, truncated)| {
                out.restored_handbacks = restored;
                out.truncated_handbacks = truncated;
                make_reminder_item("handbacks", body, input.now)
            },
        ),
    );
    for (idx, extra) in data.extra_reminders.iter().enumerate() {
        let trimmed = extra.trim();
        if trimmed.is_empty() {
            continue;
        }
        let text = if trimmed.len() == extra.len() {
            Arc::clone(extra)
        } else {
            Arc::from(trimmed)
        };
        out.items
            .push(make_reminder_item(&idx.to_string(), text, input.now));
    }
}

struct TailDeduplicationIndex<'a> {
    text_slices: Vec<&'a str>,
    completed_tool_calls: Vec<(&'a str, &'a Value)>,
    max_slice_len: usize,
    has_restored_tag: bool,
}

impl<'a> TailDeduplicationIndex<'a> {
    #[inline]
    fn push_slice(&mut self, s: &'a str) {
        if !s.is_empty() {
            self.max_slice_len = self.max_slice_len.max(s.len());
            if !self.has_restored_tag && s.contains("<restored-") {
                self.has_restored_tag = true;
            }
            self.text_slices.push(s);
        }
    }

    fn from_tail(tail: &'a [ConversationItem]) -> Self {
        let mut idx = Self {
            text_slices: Vec::new(),
            completed_tool_calls: Vec::new(),
            max_slice_len: 0,
            has_restored_tag: false,
        };
        if tail.is_empty() {
            return idx;
        }
        let mut result_ids: HashSet<&'a str> = HashSet::new();
        for item in tail {
            match item {
                ConversationItem::ToolResult(tr) => {
                    result_ids.insert(tr.tool_call_id.as_str());
                    for p in &tr.content {
                        let ToolExecOutput::Text(text) = p else {
                            continue;
                        };
                        idx.push_slice(text.as_str());
                    }
                }
                ConversationItem::User(u)
                    if u.synthetic_reason == SyntheticReason::SystemReminder =>
                {
                    for p in &u.prompt.content {
                        let PromptContent::Text(text) = p else {
                            continue;
                        };
                        idx.push_slice(text.as_str());
                    }
                }
                ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::System(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::Compaction(_)
                | ConversationItem::MessagesPause(_)
                | ConversationItem::ResponsesOutput(_) => continue,
            }
        }
        if result_ids.is_empty() {
            return idx;
        }
        for item in tail {
            let ConversationItem::Assistant(assistant) = item else {
                continue;
            };
            for call in assistant.tool_uses() {
                if result_ids.contains(call.id.as_str()) {
                    idx.completed_tool_calls
                        .push((call.name.as_str(), call.input.as_value()));
                }
            }
        }
        idx
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.text_slices.is_empty() && self.completed_tool_calls.is_empty()
    }

    #[inline]
    fn slices_contain(&self, needle: &str) -> bool {
        needle.len() <= self.max_slice_len
            && self
                .text_slices
                .iter()
                .any(|s| s.len() >= needle.len() && s.contains(needle))
    }

    fn has_completed_tool_mention(&self, needle: &str) -> bool {
        self.completed_tool_calls.iter().any(|&(name, input)| {
            (name.len() >= needle.len() && name.contains(needle))
                || json_value_contains_str(input, needle)
        })
    }

    fn has_tag_attribute(&self, prefix: &str, val: &str) -> bool {
        let val = attribute(val);
        let min_len = prefix.len().saturating_add(val.len()).saturating_add(1);
        if !self.has_restored_tag || min_len > self.max_slice_len {
            return false;
        }
        self.text_slices.iter().any(|&slice| {
            if slice.len() < min_len {
                return false;
            }
            let mut rest = slice;
            while let Some(pos) = rest.find(prefix) {
                let Some(after) = rest.get(pos.saturating_add(prefix.len())..) else {
                    break;
                };
                if after
                    .strip_prefix(val.as_ref())
                    .is_some_and(|r| r.starts_with('"'))
                {
                    return true;
                }
                rest = after;
            }
            false
        })
    }

    fn already_has_named(
        &self,
        tag_prefixes: &[&str],
        key: &str,
        content: &str,
        match_key_in_slices: bool,
    ) -> bool {
        if self.is_empty() {
            return false;
        }
        if tag_prefixes.iter().any(|p| self.has_tag_attribute(p, key))
            || self.has_completed_tool_mention(key)
        {
            return true;
        }
        if match_key_in_slices {
            return self.slices_contain(key);
        }
        let trimmed = content.trim();
        trimmed.len() >= 32 && self.slices_contain(trimmed)
    }

    fn already_has_file(&self, path: &str, content: &str, is_artifact: bool) -> bool {
        self.already_has_named(
            &["<restored-file path=\"", "<restored-artifact path=\""],
            path,
            content,
            is_artifact,
        )
    }

    fn already_has_skill(&self, name: &str, content: &str) -> bool {
        self.already_has_named(&["<restored-skill name=\""], name, content, false)
    }
}

fn json_value_contains_str(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(s) => s.len() >= needle.len() && s.contains(needle),
        Value::Array(a) => a.iter().any(|v| json_value_contains_str(v, needle)),
        Value::Object(m) => m.iter().any(|(k, v)| {
            (k.len() >= needle.len() && k.contains(needle)) || json_value_contains_str(v, needle)
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// 只编码结构所需的属性字符，正文保留代码原文并中和伪造的提醒边界。
fn attribute(text: &str) -> Cow<'_, str> {
    if !text.contains(['&', '"', '<', '>']) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    )
}

fn write_xml_block(out: &mut String, tag: &str, attrs: &[(&str, &str)], body: &str) {
    out.push('<');
    out.push_str(tag);
    for &(key, value) in attrs {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        out.push_str(&attribute(value));
        out.push('"');
    }
    out.push_str(">\n");
    out.push_str(&neutralize_boundary_tags(body));
    out.push_str("\n</");
    out.push_str(tag);
    out.push_str(">\n");
}

fn push_comma_joined<'a>(out: &mut String, iter: impl Iterator<Item = &'a str>) {
    for (idx, item) in iter.enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(item);
    }
}

fn append_carryover_and_goal(
    out: &mut String,
    carryover: Option<&CompactionCarryover>,
    snap: Option<&ReconstructionSnapshot>,
    prefix: &str,
) {
    let tools = carryover
        .into_iter()
        .flat_map(|state| &state.active_dynamic_tools);
    let calls = carryover
        .into_iter()
        .flat_map(|state| &state.pending_deferred_calls);
    let mut tool_names = tools.map(|tool| tool.as_str()).peekable();
    let mut call_ids = calls.map(|call| call.as_str()).peekable();
    if tool_names.peek().is_some() {
        out.push_str(prefix);
        out.push_str("Active dynamic tools: ");
        push_comma_joined(out, tool_names);
        out.push('\n');
    }
    if call_ids.peek().is_some() {
        out.push_str(prefix);
        out.push_str("Pending deferred tool calls: ");
        push_comma_joined(out, call_ids);
        out.push('\n');
    }
    out.extend(
        carryover
            .and_then(|data| data.cwd_generation)
            .map(|generation| format!("{prefix}Working directory generation: {generation}\n")),
    );
    let Some(goal) = snap
        .and_then(|data| data.active_goal.as_deref())
        .map(str::trim)
        .filter(|goal| !goal.is_empty())
    else {
        return;
    };
    out.push_str(prefix);
    out.push_str("Active goal: ");
    out.push_str(&neutralize_boundary_tags(goal));
    out.push('\n');
}

fn render_core_and_env_section(
    snap: Option<&ReconstructionSnapshot>,
    carryover: Option<&CompactionCarryover>,
) -> Option<String> {
    let mut out = String::from("<system-reminder type=\"post_compaction_state\">\n");
    let hdr = out.len();
    append_carryover_and_goal(&mut out, carryover, snap, "- ");
    let Some(data) = snap else {
        return finish_reminder(out, hdr);
    };
    let mut todos = data
        .pending_todos
        .iter()
        .map(|task| task.trim())
        .filter(|task| !task.is_empty())
        .peekable();
    if todos.peek().is_some() {
        out.push_str("- Pending TODOs:\n");
        for task in todos {
            out.push_str("  - ");
            out.push_str(&neutralize_boundary_tags(task));
            out.push('\n');
        }
    }
    if !data.environment_facts.is_empty() {
        out.push_str("- Environment:\n");
        for (key, value) in &data.environment_facts {
            out.push_str(&format!(
                "  - {}: {}\n",
                neutralize_boundary_tags(key),
                neutralize_boundary_tags(value)
            ));
        }
    }
    out.extend(
        data.transcript_archive_hint
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(|path| {
                format!(
                    "- Pre-compaction transcript archive path: {}\n",
                    neutralize_boundary_tags(path)
                )
            }),
    );
    finish_reminder(out, hdr)
}

fn render_plan_section(plan: &RestoredPlan) -> String {
    let mode = if plan.in_plan_mode {
        "active"
    } else {
        "reference"
    };
    let mut out = format!("<system-reminder type=\"restored_plan\" mode=\"{mode}\">\n");
    out.extend(
        plan.path
            .as_deref()
            .map(|path| format!("Plan path: {}\n", neutralize_boundary_tags(path))),
    );
    if plan.in_plan_mode {
        out.push_str("Plan mode is active.\n");
    }
    out.push_str(&neutralize_boundary_tags(plan.content.trim()));
    out.push_str("\n</system-reminder>");
    out
}

fn collect_sorted_dedup<'a, T>(
    items: &'a [T],
    ts: impl Fn(&T) -> Timestamp,
    key_of: impl Fn(&'a T) -> &'a str,
    in_tail: impl Fn(&T, &str) -> bool,
) -> Vec<(&'a T, &'a str)> {
    let mut ordered: Vec<&T> = items.iter().collect();
    ordered.sort_by_key(|&a| Reverse(ts(a)));
    let mut seen: HashSet<&str> = HashSet::with_capacity(ordered.len());
    ordered
        .into_iter()
        .filter_map(|item| {
            let key = key_of(item).trim();
            (!key.is_empty() && seen.insert(key) && !in_tail(item, key)).then_some((item, key))
        })
        .collect()
}

fn finish_reminder(mut out: String, hdr: usize) -> Option<String> {
    (out.len() > hdr).then(|| {
        out.push_str("</system-reminder>");
        out
    })
}

fn render_files_section(
    files: &[RestoredFile],
    tail: &TailDeduplicationIndex<'_>,
    budget: ReconstructionBudget,
    bpt: u64,
) -> (Option<String>, usize, usize) {
    if files.is_empty() {
        return (None, 0, 0);
    }
    let (mut rem, mut n_files, mut n_art) = (budget.total_files_max_tokens, 0_usize, 0_usize);
    let mut out = String::from("<system-reminder type=\"restored_files\">\n");
    let hdr = out.len();
    for (f, path) in collect_sorted_dedup(
        files,
        |f| f.updated_at,
        |f| Arc::as_ref(&f.path),
        |f, p| tail.already_has_file(p, &f.content, f.is_artifact),
    ) {
        if f.is_artifact {
            if n_art < budget.max_artifacts {
                out.push_str(&format!(
                    "<restored-artifact path=\"{}\" />\n",
                    attribute(path)
                ));
                n_art = n_art.saturating_add(1);
            }
            continue;
        }
        if n_files >= budget.max_files || rem == 0 {
            continue;
        }
        let excerpt = truncate_middle_tokens(&f.content, budget.per_file_max_tokens.min(rem), bpt);
        let used = estimate_text_tokens(&excerpt, bpt).max(1);
        if used > rem {
            continue;
        }
        write_xml_block(&mut out, "restored-file", &[("path", path)], &excerpt);
        rem = rem.saturating_sub(used);
        n_files = n_files.saturating_add(1);
    }
    (finish_reminder(out, hdr), n_files, n_art)
}

fn render_skills_section(
    skills: &[RestoredSkill],
    tail: &TailDeduplicationIndex<'_>,
    budget: ReconstructionBudget,
    bpt: u64,
) -> (Option<String>, usize, Vec<Arc<str>>) {
    if skills.is_empty() {
        return (None, 0, Vec::new());
    }
    let (mut rem, mut n_skills, mut reload) = (budget.total_skills_max_tokens, 0_usize, Vec::new());
    let mut out = String::from("<system-reminder type=\"restored_skills\">\n");
    let hdr = out.len();
    for (s, name) in collect_sorted_dedup(
        skills,
        |s| s.invoked_at,
        |s| Arc::as_ref(&s.name),
        |s, n| tail.already_has_skill(n, &s.content),
    ) {
        if rem == 0 {
            reload.push(Arc::clone(&s.name));
            continue;
        }
        let cap = budget.per_skill_max_tokens.min(rem);
        let excerpt = truncate_middle_tokens(&s.content, cap, bpt);
        if estimate_text_tokens(&s.content, bpt) > cap || excerpt.len() < s.content.len() {
            reload.push(Arc::clone(&s.name));
        }
        write_xml_block(&mut out, "restored-skill", &[("name", name)], &excerpt);
        rem = rem.saturating_sub(estimate_text_tokens(&excerpt, bpt).max(1));
        n_skills = n_skills.saturating_add(1);
    }
    if !reload.is_empty() {
        out.push_str("Skills truncated or omitted by reconstruction budget: ");
        push_comma_joined(&mut out, reload.iter().map(Arc::as_ref));
        out.push('\n');
    }
    (finish_reminder(out, hdr), n_skills, reload)
}

fn render_tasks_section(tasks: &[RestoredTask], budget: ReconstructionBudget) -> Option<String> {
    if tasks.is_empty() {
        return None;
    }
    let mut out = String::from("<system-reminder type=\"restored_tasks\">\n");
    for task in tasks {
        out.push_str(&format!(
            "- [{}] id={} status={}",
            task.kind.label(),
            neutralize_boundary_tags(&task.task_id),
            neutralize_boundary_tags(&task.status)
        ));
        for (label, value, limit) in [
            (
                " cmd=",
                task.command.as_deref(),
                budget.task_command_max_chars,
            ),
            (
                " desc=",
                task.description.as_deref(),
                budget.task_description_max_chars,
            ),
            (" output=", task.output_path.as_deref(), usize::MAX),
        ] {
            let Some(text) = value else { continue };
            out.push_str(label);
            out.push('"');
            push_escaped_inline(
                &mut out,
                &neutralize_boundary_tags(truncate_chars_prefix(text, limit)),
            );
            out.push('"');
        }
        out.push('\n');
    }
    out.push_str("</system-reminder>");
    Some(out)
}

fn render_handbacks_section(
    handbacks: &[RestoredHandback],
    budget: ReconstructionBudget,
) -> Option<(String, usize, usize)> {
    let total = budget.handback_total_max_chars;
    if handbacks.is_empty() || total == 0 {
        return None;
    }
    let lengths: Vec<usize> = handbacks
        .iter()
        .map(|h| h.content.chars().count())
        .collect();
    let grants = allocate_fair_budgets(&lengths, total);
    let mut out = String::with_capacity(
        total
            .saturating_add(handbacks.len().saturating_mul(64))
            .min(256 * 1024),
    );
    out.push_str("<system-reminder type=\"restored_handbacks\">\n");
    let mut restored = 0_usize;
    let mut truncated = 0_usize;
    for ((hb, grant), length) in handbacks.iter().zip(grants).zip(lengths) {
        if grant == 0 {
            continue;
        }
        // 先为所有交还结果公平分配，再在单条内部保留首尾；不能让前一条透支后续额度。
        let excerpt = if grant < length {
            truncated += 1;
            let marker = "\n[…handback truncated…]\n";
            let marker_len = marker.chars().count();
            if grant <= marker_len {
                Cow::Borrowed(truncate_chars_prefix(&hb.content, grant))
            } else {
                let available = grant - marker_len;
                let head = truncate_chars_prefix(&hb.content, available / 2);
                let suffix = available - available / 2;
                let offset = truncate_chars_prefix(&hb.content, length - suffix).len();
                Cow::Owned(format!("{head}{marker}{}", hb.content.split_at(offset).1))
            }
        } else {
            Cow::Borrowed(hb.content.as_ref())
        };
        write_xml_block(
            &mut out,
            "peer-handback",
            &[("id", &hb.id), ("source", &hb.source)],
            &excerpt,
        );
        restored = restored.saturating_add(1);
    }
    (restored > 0).then(|| {
        out.push_str("</system-reminder>");
        (out, restored, truncated)
    })
}

fn truncate_chars_prefix(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    if s.len() <= max_chars {
        return s;
    }
    s.char_indices()
        .nth(max_chars)
        .map_or(s, |(i, _)| s.split_at(i).0)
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

fn make_reminder_item(key: &str, text: impl Into<Arc<str>>, now: Timestamp) -> ConversationItem {
    synthetic_compaction_user(
        "reconstruct",
        key,
        text,
        SyntheticReason::SystemReminder,
        now,
    )
}
