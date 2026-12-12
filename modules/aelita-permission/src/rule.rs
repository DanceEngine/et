//! 预编译配置，在规范工具名下合并静态策略、持久授权和会话授权。

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use aelita_absolute_path::{is_path_within_root, lexical_normalize_path};
use aelita_tools::{ToolDescriptor, ToolSource};
use aelita_types::id::{Namespace, ToolName};
use globset::{GlobBuilder, GlobSet};
use serde::{Deserialize, Serialize};

use crate::{Access, MatchTarget, RuleCompileError};

/// 排序直接决定冲突时的裁决，所有来源的限制均优先于允许。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
    Ask,
    HumanOnly,
    #[default]
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLayer {
    Managed,
    Project,
    User,
    Session,
}

// 仅用于规则落盘，运行时直接使用工具目录的来源类型。
#[derive(Serialize, Deserialize)]
#[serde(remote = "ToolSource", rename_all = "snake_case")]
pub(crate) enum SourceWire {
    Builtin,
    Mcp(Namespace),
    Plugin(Namespace),
    Dynamic(Namespace),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSelector {
    Any,
    Exact(ToolName),
    Glob(Arc<str>),
    Source(#[serde(with = "SourceWire")] ToolSource),
    Access(Access),
    /// 人工签发的授权同时绑定提供方、规范名和实际操作类别。
    Grant(#[serde(with = "SourceWire")] ToolSource, ToolName, Access),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "data")]
pub enum TargetPattern {
    Exact(Arc<str>),
    BoundaryPrefix(Arc<str>),
    Glob(Arc<str>),
}

impl TargetPattern {
    pub(crate) fn value(&self) -> &str {
        match self {
            Self::Exact(s) | Self::BoundaryPrefix(s) | Self::Glob(s) => s,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetMatcher {
    pub kind: Option<Arc<str>>,
    pub pattern: TargetPattern,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub layer: RuleLayer,
    pub action: RuleAction,
    pub tool: ToolSelector,
    pub target: Option<TargetMatcher>,
    pub reason: Option<Arc<str>>,
}

fn compile_glob(pattern: &str, path: bool) -> Result<GlobSet, RuleCompileError> {
    if pattern.trim().is_empty() {
        return Err(RuleCompileError::EmptyMatcher);
    }
    // 策略中的反斜线表示 Windows 分隔符。统一后 **/ 同时覆盖零层和多层目录。
    let glob = GlobBuilder::new(&pattern.replace('\\', "/"))
        .backslash_escape(false)
        .case_insensitive(path && cfg!(windows))
        .build()?;
    Ok(GlobSet::builder().add(glob).build()?)
}

fn glob_matches(matcher: &GlobSet, value: &str) -> bool {
    if !cfg!(windows) && value.contains('\\') {
        return matcher.is_match(value.replace('\\', "/"));
    }
    matcher.is_match(value)
}

pub(crate) fn boundary_prefix(target: &MatchTarget<'_>, prefix: &str, action: RuleAction) -> bool {
    let value = target.value.as_ref();
    if target.kind == "path" {
        return is_path_within_root(Path::new(value), Path::new(prefix));
    }
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    let boundary = |ch: char| ch.is_whitespace() || ch == '/' || ch == '\\';
    rest.is_empty()
        || prefix.ends_with(boundary)
        || rest.starts_with(boundary)
        || (target.kind == "command"
            && action != RuleAction::Allow
            && rest.starts_with([';', '|', '&', '<', '>']))
}

#[derive(Clone)]
pub(crate) struct CompiledRule {
    rule: PermissionRule,
    tool_glob: Option<GlobSet>,
    target_glob: Option<GlobSet>,
    // 未限定 kind 的规则同时适用于路径和其他文本，Windows 路径独立折叠大小写。
    windows_path_glob: Option<GlobSet>,
}

impl CompiledRule {
    pub fn compile(rule: PermissionRule) -> Result<Self, RuleCompileError> {
        let tool_glob = match &rule.tool {
            ToolSelector::Glob(pattern) => Some(compile_glob(pattern, false)?),
            ToolSelector::Any
            | ToolSelector::Exact(_)
            | ToolSelector::Source(_)
            | ToolSelector::Access(_)
            | ToolSelector::Grant(..) => None,
        };
        let (target_glob, windows_path_glob) = match &rule.target {
            None => (None, None),
            Some(target) => {
                if target.pattern.value().trim().is_empty()
                    || target
                        .kind
                        .as_deref()
                        .is_some_and(|kind| kind.trim().is_empty())
                {
                    return Err(RuleCompileError::EmptyMatcher);
                }
                match &target.pattern {
                    TargetPattern::Glob(pattern) => {
                        let kind = target.kind.as_deref();
                        let regular = compile_glob(pattern, kind == Some("path"))?;
                        let path = if cfg!(windows) && kind.is_none() {
                            Some(compile_glob(pattern, true)?)
                        } else {
                            None
                        };
                        (Some(regular), path)
                    }
                    TargetPattern::Exact(_) | TargetPattern::BoundaryPrefix(_) => (None, None),
                }
            }
        };
        Ok(Self {
            rule,
            tool_glob,
            target_glob,
            windows_path_glob,
        })
    }

    fn applies_to(&self, tool: &ToolDescriptor, access: Option<Access>) -> bool {
        let name = &tool.spec().name;
        let source = &tool.metadata().source;
        match &self.rule.tool {
            ToolSelector::Any => true,
            ToolSelector::Exact(expected) => name == expected,
            ToolSelector::Source(expected) => source == expected,
            ToolSelector::Access(expected) => access == Some(*expected),
            ToolSelector::Grant(origin, expected, kind) => {
                source == origin && name == expected && access == Some(*kind)
            }
            ToolSelector::Glob(_) => self
                .tool_glob
                .as_ref()
                .is_some_and(|glob| glob_matches(glob, name.as_str())),
        }
    }

    fn covers(&self, actual: Option<&MatchTarget<'_>>, access: Access) -> bool {
        let Some(matcher) = &self.rule.target else {
            // 人工授权时没有目标的操作，不能覆盖之后解析出具体目标的调用。
            return match &self.rule.tool {
                ToolSelector::Grant(..) => {
                    actual.is_none() || self.rule.action != RuleAction::Allow
                }
                ToolSelector::Any
                | ToolSelector::Exact(_)
                | ToolSelector::Glob(_)
                | ToolSelector::Source(_)
                | ToolSelector::Access(_) => true,
            };
        };
        let Some(target) = actual else {
            // 缺少工具语义时不能把未解析的目标当作已避开限制。
            return access == Access::Other && self.rule.action != RuleAction::Allow;
        };
        if matcher
            .kind
            .as_deref()
            .is_some_and(|kind| kind != target.kind)
        {
            return false;
        }
        match &matcher.pattern {
            TargetPattern::Exact(value)
                if target.kind == "path" && value.as_ref() != target.value =>
            {
                let path = Path::new(target.value.as_ref());
                let expected = Path::new(value.as_ref());
                is_path_within_root(path, expected) && is_path_within_root(expected, path)
            }
            TargetPattern::Exact(value) => value.as_ref() == target.value,
            TargetPattern::BoundaryPrefix(prefix) => {
                boundary_prefix(target, prefix, self.rule.action)
            }
            TargetPattern::Glob(_) if target.kind == "path" => self
                .windows_path_glob
                .as_ref()
                .or(self.target_glob.as_ref())
                .is_some_and(|glob| {
                    let path = lexical_normalize_path(Path::new(target.value.as_ref()));
                    glob.is_match(path)
                }),
            TargetPattern::Glob(_) => self
                .target_glob
                .as_ref()
                .is_some_and(|glob| glob_matches(glob, &target.value)),
        }
    }
}

/// 按规范名索引高频精确规则。替换时先编译完整的新集合，失败保留上次快照。
#[derive(Default, Clone)]
pub(crate) struct Rules {
    named: HashMap<ToolName, Vec<CompiledRule>>,
    general: Vec<CompiledRule>,
}

impl Rules {
    pub fn compile(
        rules: impl IntoIterator<Item = PermissionRule>,
    ) -> Result<Self, RuleCompileError> {
        let mut result = Self::default();
        for rule in rules {
            if rule.layer == RuleLayer::Session {
                return Err(RuleCompileError::SessionLayer);
            }
            result.insert(CompiledRule::compile(rule)?);
        }
        Ok(result)
    }

    fn bucket(&mut self, selector: &ToolSelector) -> &mut Vec<CompiledRule> {
        match selector {
            ToolSelector::Exact(name) | ToolSelector::Grant(_, name, _) => {
                self.named.entry(name.clone()).or_default()
            }
            ToolSelector::Any
            | ToolSelector::Glob(_)
            | ToolSelector::Access(_)
            | ToolSelector::Source(_) => &mut self.general,
        }
    }

    pub fn insert(&mut self, entry: CompiledRule) {
        self.bucket(&entry.rule.tool).push(entry);
    }

    /// 只移除已经转入持久快照的拒绝，不复制整个会话规则集。
    pub fn remove_denial(&mut self, rule: &PermissionRule) {
        self.bucket(&rule.tool).retain(|entry| entry.rule != *rule);
    }

    fn candidates<'a>(
        &'a self,
        tool: &ToolDescriptor,
    ) -> impl Iterator<Item = &'a CompiledRule> + use<'a> {
        self.named
            .get(&tool.spec().name)
            .into_iter()
            .flatten()
            .chain(&self.general)
    }

    pub fn excludes(&self, tool: &ToolDescriptor) -> bool {
        self.candidates(tool).any(|entry| {
            entry.rule.action == RuleAction::Deny
                && entry.rule.target.is_none()
                && entry.applies_to(tool, None)
        })
    }
}

fn priority(rule: &PermissionRule) -> (RuleAction, Reverse<RuleLayer>) {
    (rule.action, Reverse(rule.layer))
}

/// 每个目标分别取最严格命中。局部允许不能给同一次调用里的其他目标签发许可。
pub(crate) fn evaluate<'a>(
    policies: [&'a Rules; 3],
    tool: &ToolDescriptor,
    access: Access,
    targets: &[MatchTarget<'_>],
) -> Option<&'a PermissionRule> {
    let strongest = |target: Option<&MatchTarget<'_>>| {
        policies
            .into_iter()
            .flat_map(|rules| rules.candidates(tool))
            .filter(|entry| entry.applies_to(tool, Some(access)) && entry.covers(target, access))
            .map(|entry| &entry.rule)
            .max_by_key(|rule| priority(rule))
    };
    if targets.is_empty() {
        return strongest(None);
    }
    let mut all_covered = true;
    let winner = targets
        .iter()
        .filter_map(|target| {
            let hit = strongest(Some(target));
            all_covered &= hit.is_some();
            hit
        })
        .max_by_key(|rule| priority(rule));
    winner.filter(|rule| rule.action != RuleAction::Allow || all_covered)
}
