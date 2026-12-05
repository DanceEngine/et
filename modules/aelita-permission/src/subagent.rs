//! 子 Agent 预定义权限配置与单调收紧派生。

use crate::mode::{PermissionMode, PolicyLock, narrow_mode};
use crate::rule::{PermissionRule, RuleAction, RuleLayer};
use aelita_types::id::ToolName;
use ahash::AHashSet;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentInteraction {
    #[default]
    NonInteractive,
    BubbleAsk,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentPermissionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<AHashSet<ToolName>>,
    #[serde(default)]
    pub disallowed_tools: AHashSet<ToolName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    #[serde(default)]
    pub extra_rules: Vec<PermissionRule>,
    #[serde(default)]
    pub interaction: SubagentInteraction,
}

#[must_use]
pub const fn resolve_subagent_mode(
    parent_mode: PermissionMode,
    spec_mode: Option<PermissionMode>,
    interaction: SubagentInteraction,
    lock: &PolicyLock,
) -> PermissionMode {
    let requested = match spec_mode {
        Some(m) => m,
        None => parent_mode,
    };
    match (interaction, narrow_mode(parent_mode, requested, lock)) {
        (SubagentInteraction::BubbleAsk, m) => m,
        (SubagentInteraction::NonInteractive, PermissionMode::ReadOnly) => PermissionMode::ReadOnly,
        (SubagentInteraction::NonInteractive, _) => PermissionMode::DontAsk,
    }
}

#[must_use]
pub fn narrow_tool_sets(
    parent_allowed: Option<&AHashSet<ToolName>>,
    parent_disallowed: &AHashSet<ToolName>,
    spec: &SubagentPermissionSpec,
) -> (Option<AHashSet<ToolName>>, AHashSet<ToolName>) {
    let mut disallowed =
        AHashSet::with_capacity(parent_disallowed.len() + spec.disallowed_tools.len());
    disallowed.extend(parent_disallowed.iter().cloned());
    disallowed.extend(spec.disallowed_tools.iter().cloned());
    let allowed = match (parent_allowed, spec.allowed_tools.as_ref()) {
        (Some(p), Some(s)) => Some(p.iter().filter(|n| s.contains(*n)).cloned().collect()),
        (Some(p), None) => Some(p.clone()),
        (None, Some(s)) => Some(s.clone()),
        (None, None) => None,
    };
    (allowed, disallowed)
}

#[must_use]
pub fn sanitize_subagent_rule(rule: &PermissionRule) -> PermissionRule {
    let mut out = rule.clone();
    if out.layer == RuleLayer::Managed {
        out.layer = RuleLayer::Project;
    }
    if out.action == RuleAction::Allow {
        out.action = RuleAction::Ask;
    }
    out
}
