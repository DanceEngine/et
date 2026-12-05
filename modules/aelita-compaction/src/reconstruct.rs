//! 压缩后上下文确定性重建 Trait（[`ContextReconstructor`]）与预算化默认重建器。

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt::{Arguments, Write as FmtWrite};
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
}

pub trait ContextReconstructor: Send + Sync {
    fn reconstruct(
        &self,
        input: &ReconstructionInput<'_>,
    ) -> Result<ReconstructionOutput, CompactionError>;
    fn reconstruct_fallback(&self, input: &ReconstructionInput<'_>) -> ReconstructionOutput;
}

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
        if let Some(b) = render_core_and_env_section(input.snapshot, input.carryover) {
            out.items.push(make_reminder_item("state", b, input.now));
        }
        let Some(snap) = input.snapshot else {
            return Ok(out);
        };
        let tail = TailDeduplicationIndex::from_tail(input.retained_tail);
        if let Some(p) = snap.plan.as_ref() {
            out.items.push(make_reminder_item(
                "plan",
                render_plan_section(p),
                input.now,
            ));
        }
        let (fb, fn_, an) = render_files_section(
            &snap.recent_files,
            &tail,
            self.budget,
            input.bytes_per_token,
        );
        out.restored_files = fn_;
        out.restored_artifacts = an;
        if let Some(b) = fb {
            out.items.push(make_reminder_item("files", b, input.now));
        }
        let (sb, sn, reload) = render_skills_section(
            &snap.invoked_skills,
            &tail,
            self.budget,
            input.bytes_per_token,
        );
        out.restored_skills = sn;
        out.skills_to_reload = reload;
        if let Some(b) = sb {
            out.items.push(make_reminder_item("skills", b, input.now));
        }
        if let Some((b, n)) = render_tasks_section(&snap.active_tasks, self.budget) {
            out.restored_tasks = n;
            out.items.push(make_reminder_item("tasks", b, input.now));
        }
        if let Some((b, n, t)) = render_handbacks_section(&snap.pending_handbacks, self.budget) {
            out.restored_handbacks = n;
            out.truncated_handbacks = t;
            out.items
                .push(make_reminder_item("handbacks", b, input.now));
        }
        for (idx, extra) in snap.extra_reminders.iter().enumerate() {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                let key = idx.to_string();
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
        let hdr = critical.len();
        append_carryover_and_goal(&mut critical, input.carryover, input.snapshot, "");
        if critical.len() > hdr {
            critical.push_str("</post-compaction-state>");
            out.items
                .push(make_reminder_item("fallback_state", critical, input.now));
        }
        let Some(snap) = input.snapshot else {
            return out;
        };
        if let Some(p) = snap.plan.as_ref()
            && p.in_plan_mode
        {
            out.items.push(make_reminder_item(
                "fallback_plan",
                render_plan_section(p),
                input.now,
            ));
        }
        if let Some((b, n, t)) = render_handbacks_section(&snap.pending_handbacks, self.budget) {
            out.restored_handbacks = n;
            out.truncated_handbacks = t;
            out.items
                .push(make_reminder_item("fallback_handbacks", b, input.now));
        }
        out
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
                        if let ToolExecOutput::Text(t) = p {
                            idx.push_slice(t.as_str());
                        }
                    }
                }
                ConversationItem::User(u)
                    if u.synthetic_reason == SyntheticReason::SystemReminder =>
                {
                    for p in &u.prompt.content {
                        if let PromptContent::Text(t) = p {
                            idx.push_slice(t.as_str());
                        }
                    }
                }
                _ => {}
            }
        }
        if !result_ids.is_empty() {
            for item in tail {
                if let ConversationItem::Assistant(a) = item {
                    for b in &a.content {
                        if let ContentBlock::ToolUse(tu) = b
                            && result_ids.contains(tu.id.as_str())
                        {
                            idx.completed_tool_calls
                                .push((tu.name.as_str(), &tu.input.0));
                        }
                    }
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
                if after.strip_prefix(val).is_some_and(|r| r.starts_with('"')) {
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

#[inline]
fn fmt_into(out: &mut String, args: Arguments<'_>) {
    let Ok(()) = out.write_fmt(args) else {
        return;
    };
}
#[inline]
fn write_xml_block(out: &mut String, tag: &str, attrs: Arguments<'_>, body: &str) {
    fmt_into(out, format_args!("<{tag} {attrs}>\n{body}\n</{tag}>\n"));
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
    if let Some(c) = carryover {
        if !c.active_dynamic_tools.is_empty() {
            fmt_into(out, format_args!("{prefix}Active dynamic tools: "));
            push_comma_joined(out, c.active_dynamic_tools.iter().map(|t| t.as_str()));
            out.push('\n');
        }
        if !c.pending_deferred_calls.is_empty() {
            fmt_into(out, format_args!("{prefix}Pending deferred tool calls: "));
            push_comma_joined(out, c.pending_deferred_calls.iter().map(|id| id.as_str()));
            out.push('\n');
        }
    }
    if let Some(goal) = snap
        .and_then(|s| s.active_goal.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fmt_into(out, format_args!("{prefix}Active goal: {goal}\n"));
    }
}

fn render_core_and_env_section(
    snap: Option<&ReconstructionSnapshot>,
    carryover: Option<&CompactionCarryover>,
) -> Option<String> {
    let mut out = String::from("<system-reminder type=\"post_compaction_state\">\n");
    let hdr = out.len();
    append_carryover_and_goal(&mut out, carryover, None, "- ");
    if let Some(g) = carryover.and_then(|c| c.cwd_generation) {
        fmt_into(
            &mut out,
            format_args!("- Working directory generation: {g}\n"),
        );
    }
    if let Some(s) = snap {
        append_carryover_and_goal(&mut out, None, Some(s), "- ");
        if !s.pending_todos.is_empty() {
            out.push_str("- Pending TODOs:\n");
            for t in s
                .pending_todos
                .iter()
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
            {
                fmt_into(&mut out, format_args!("  - {t}\n"));
            }
        }
        if !s.environment_facts.is_empty() {
            out.push_str("- Environment:\n");
            for (k, v) in &s.environment_facts {
                fmt_into(&mut out, format_args!("  - {k}: {v}\n"));
            }
        }
        if let Some(h) = s
            .transcript_archive_hint
            .as_deref()
            .map(str::trim)
            .filter(|x| !x.is_empty())
        {
            fmt_into(
                &mut out,
                format_args!("- Pre-compaction transcript archive path: {h}\n"),
            );
        }
    }
    finish_reminder(out, hdr)
}

fn render_plan_section(plan: &RestoredPlan) -> String {
    let (mode, body) = (
        if plan.in_plan_mode {
            "active"
        } else {
            "reference"
        },
        plan.content.trim(),
    );
    let mut out =
        String::with_capacity(128 + plan.path.as_deref().map_or(0, str::len) + body.len());
    fmt_into(
        &mut out,
        format_args!("<system-reminder type=\"restored_plan\" mode=\"{mode}\">\n"),
    );
    if let Some(p) = plan.path.as_deref() {
        fmt_into(&mut out, format_args!("Plan path: {p}\n"));
    }
    if plan.in_plan_mode {
        out.push_str("Plan mode is active.\n");
    }
    fmt_into(&mut out, format_args!("{body}\n</system-reminder>"));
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
                fmt_into(
                    &mut out,
                    format_args!("<restored-artifact path=\"{path}\" />\n"),
                );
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
        write_xml_block(
            &mut out,
            "restored-file",
            format_args!("path=\"{path}\""),
            &excerpt,
        );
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
        write_xml_block(
            &mut out,
            "restored-skill",
            format_args!("name=\"{name}\""),
            &excerpt,
        );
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

fn render_tasks_section(
    tasks: &[RestoredTask],
    budget: ReconstructionBudget,
) -> Option<(String, usize)> {
    if tasks.is_empty() {
        return None;
    }
    let mut out = String::from("<system-reminder type=\"restored_tasks\">\n");
    for t in tasks {
        fmt_into(
            &mut out,
            format_args!(
                "- [{}] id={} status={}",
                t.kind.label(),
                t.task_id,
                t.status
            ),
        );
        if let Some(c) = t.command.as_deref() {
            out.push_str(" cmd=\"");
            push_escaped_inline(
                &mut out,
                truncate_chars_prefix(c, budget.task_command_max_chars),
            );
            out.push('"');
        }
        if let Some(d) = t.description.as_deref() {
            out.push_str(" desc=\"");
            push_escaped_inline(
                &mut out,
                truncate_chars_prefix(d, budget.task_description_max_chars),
            );
            out.push('"');
        }
        if let Some(p) = t.output_path.as_deref() {
            fmt_into(&mut out, format_args!(" output={p}"));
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
    let total = budget.handback_total_max_chars;
    if handbacks.is_empty() || total == 0 {
        return None;
    }
    let lengths: Vec<usize> = handbacks.iter().map(|h| h.content.len()).collect();
    let grants = allocate_fair_budgets(&lengths, total);
    let mut out = String::with_capacity(
        total
            .saturating_add(handbacks.len().saturating_mul(64))
            .min(256 * 1024),
    );
    out.push_str("<system-reminder type=\"restored_handbacks\">\n");
    let (mut rem, mut restored, mut truncated) = (total, 0_usize, 0_usize);
    for (hb, grant) in handbacks.iter().zip(grants) {
        if rem == 0 && !hb.content.is_empty() {
            break;
        }
        let eff = grant
            .max(hb.content.len().min(budget.handback_min_item_chars))
            .min(rem);
        rem = rem.saturating_sub(eff);
        let excerpt = truncate_middle_bytes(&hb.content, eff, "\n[…handback truncated…]\n");
        if excerpt.len() < hb.content.len() {
            truncated = truncated.saturating_add(1);
        }
        write_xml_block(
            &mut out,
            "peer-handback",
            format_args!("id=\"{}\" source=\"{}\"", hb.id, hb.source),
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
