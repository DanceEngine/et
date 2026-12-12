//! 子 Agent 预定义权限配置与单调收紧派生。

use crate::mode::PermissionMode;
use crate::rule::PermissionRule;
use aelita_types::id::ToolName;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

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
    pub allowed_tools: Option<HashSet<ToolName>>,
    #[serde(default)]
    pub disallowed_tools: HashSet<ToolName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    #[serde(default)]
    pub extra_rules: Vec<PermissionRule>,
    #[serde(default)]
    pub interaction: SubagentInteraction,
}

impl SubagentPermissionSpec {
    /// 非交互子任务保持父级只读限制，其他模式只接收已经获准的调用。
    pub(crate) fn effective_mode(&self, parent: PermissionMode) -> PermissionMode {
        let requested = self.mode.map_or(parent, |mode| parent.meet(mode));
        match self.interaction {
            SubagentInteraction::BubbleAsk => requested,
            SubagentInteraction::NonInteractive => requested.meet(PermissionMode::DontAsk),
        }
    }
}

#[must_use]
pub(crate) fn narrow_tool_sets(
    parent_allowed: Option<&HashSet<ToolName>>,
    parent_disallowed: &HashSet<ToolName>,
    spec: &SubagentPermissionSpec,
) -> (Option<HashSet<ToolName>>, HashSet<ToolName>) {
    let mut disallowed =
        HashSet::with_capacity(parent_disallowed.len() + spec.disallowed_tools.len());
    disallowed.extend(parent_disallowed.iter().cloned());
    disallowed.extend(spec.disallowed_tools.iter().cloned());
    let allowed = match (parent_allowed, spec.allowed_tools.as_ref()) {
        (Some(p), Some(s)) => Some(p.intersection(s).cloned().collect()),
        (Some(p), None) => Some(p.clone()),
        (None, Some(s)) => Some(s.clone()),
        (None, None) => None,
    };
    (allowed, disallowed)
}
