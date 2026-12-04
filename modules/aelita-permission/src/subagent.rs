//! 子 Agent 预定义权限配置与单调收紧派生工具。

use aelita_types::id::ToolName;
use ahash::AHashSet;
use serde::{Deserialize, Serialize};

use crate::mode::{PermissionMode, PolicyLock, narrow_mode};
use crate::rule::{PermissionRule, RuleLayer};

/// 子 Agent 遇到 `Ask` 时的交互策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentInteraction {
    /// 默认（后台/并行子 Agent）：禁止弹窗，自动收紧为 `DontAsk`（或 `ReadOnly`），未放行即 `Deny`。
    #[default]
    NonInteractive,
    /// 前台协作子 Agent：允许产生 `AdmissionDecision::Ask` 由宿主统一弹窗，
    /// 其运行中新增的 `AllowSession` 仅在子 Agent 独立实例内生效，绝不回写父会话。
    BubbleAsk,
}

/// 预定义子 Agent 职责配置中的权限声明。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentPermissionSpec {
    /// 允许使用的工具白名单；`Some` 时未列出的工具一律前置硬拒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<AHashSet<ToolName>>,
    /// 显式禁用的工具黑名单（恒优先于 `allowed_tools`）。
    #[serde(default)]
    pub disallowed_tools: AHashSet<ToolName>,
    /// 该子 Agent 预定义期望的权限模式（与父级取单调收紧交集，不可升权）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// 该子 Agent 职责专属的附加规则（`Managed` 层会被降级为 `Project`，不可覆盖父级强制层）。
    #[serde(default)]
    pub extra_rules: Vec<PermissionRule>,
    /// 遇 `Ask` 时的交互策略（默认 `NonInteractive`）。
    #[serde(default)]
    pub interaction: SubagentInteraction,
}

/// 计算单调收紧后的子 Agent 权限模式。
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
    let narrowed = narrow_mode(parent_mode, requested, lock);
    match interaction {
        SubagentInteraction::NonInteractive => match narrowed {
            PermissionMode::ReadOnly => PermissionMode::ReadOnly,
            PermissionMode::DontAsk
            | PermissionMode::Default
            | PermissionMode::AcceptEdits
            | PermissionMode::Auto
            | PermissionMode::Bypass => PermissionMode::DontAsk,
        },
        SubagentInteraction::BubbleAsk => narrowed,
    }
}

/// 对父子工具白名单求交集、黑名单求并集（保证多层嵌套子 Agent 权限单调收紧）。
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
        (Some(parent_set), Some(spec_set)) => {
            let mut inter = AHashSet::with_capacity(parent_set.len().min(spec_set.len()));
            for name in parent_set {
                if spec_set.contains(name) {
                    inter.insert(name.clone());
                }
            }
            Some(inter)
        }
        (Some(parent_set), None) => Some(parent_set.clone()),
        (None, Some(spec_set)) => Some(spec_set.clone()),
        (None, None) => None,
    };

    (allowed, disallowed)
}

/// 清洗子 Agent 附加规则：防止子配置伪造 `Managed` 强制层。
#[must_use]
pub fn sanitize_subagent_rule(rule: &PermissionRule) -> PermissionRule {
    let mut cloned = rule.clone();
    if cloned.layer == RuleLayer::Managed {
        cloned.layer = RuleLayer::Project;
    }
    cloned
}
