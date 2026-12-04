//! 四态决策格、4 级规则来源分层、预编译零回溯匹配器与 `ToolFilterPolicy` 导出。

use std::sync::Arc;

use aelita_tools::{ToolDescriptor, ToolFilterPolicy, ToolKind, ToolSource};
use aelita_types::id::ToolName;
use ahash::{AHashMap, AHashSet};
use blake3::Hasher;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::analyzer::MatchTarget;
use crate::error::RuleCompileError;
use crate::mode::PolicyLock;

/// 四态全序决策格（默认 `Deny`，遵循 Fail-Closed / CWE-1188）。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow = 0,
    Ask = 1,
    /// 必须人工确认：压过 `AutoReviewer`、`Bypass` 与会话缓存。
    HumanOnly = 2,
    #[default]
    Deny = 3,
}

impl RuleAction {
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Ask => 1,
            Self::HumanOnly => 2,
            Self::Deny => 3,
        }
    }
}

/// 4 级规则来源层级（数值越小可信度与优先级越高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLayer {
    /// 强制策略层：其 `Deny` / `HumanOnly` 永不可被低层或 `Bypass` 绕过。
    Managed = 0,
    /// 项目配置层。
    Project = 1,
    /// 用户全局配置层（含 `AllowAlways` 持久化规则）。
    User = 2,
    /// 当前会话内存临时授权层（`AllowSession`）。
    Session = 3,
}

impl RuleLayer {
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Managed => 0,
            Self::Project => 1,
            Self::User => 2,
            Self::Session => 3,
        }
    }
}

/// 工具来源大类（与 `aelita_tools::ToolSource` 对应，便于规则匹配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSourceKind {
    Core,
    BuiltinDeferred,
    Mcp,
    Plugin,
    Dynamic,
}

impl ToolSourceKind {
    #[must_use]
    pub const fn from_tool_source(source: &ToolSource) -> Self {
        match source {
            ToolSource::Core => Self::Core,
            ToolSource::BuiltinDeferred => Self::BuiltinDeferred,
            ToolSource::Mcp { .. } => Self::Mcp,
            ToolSource::Plugin { .. } => Self::Plugin,
            ToolSource::Dynamic => Self::Dynamic,
        }
    }

    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Core => 0,
            Self::BuiltinDeferred => 1,
            Self::Mcp => 2,
            Self::Plugin => 3,
            Self::Dynamic => 4,
        }
    }
}

/// 工具维度选择器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolSelector {
    Any,
    Exact { name: ToolName },
    Glob { pattern: Arc<str> },
    Kind { kind: ToolKind },
    McpServer { server: Arc<str> },
    SourceKind { source: ToolSourceKind },
}

/// 参数目标维度匹配器（作用于 `ToolAnalyzer` 提取的 `MatchTarget`，完全工具无关）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetMatcher {
    Exact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<Arc<str>>,
        value: Arc<str>,
    },
    /// 边界安全前缀匹配：仅在结尾、空白符、`/` 或 `\` 处断界。
    BoundaryPrefix {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<Arc<str>>,
        prefix: Arc<str>,
    },
    Glob {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<Arc<str>>,
        pattern: Arc<str>,
    },
}

/// 单条声明式权限规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub layer: RuleLayer,
    pub action: RuleAction,
    pub tool: ToolSelector,
    /// `None` 表示整工具生效；`Some` 表示仅当提取出的目标命中时生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetMatcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Arc<str>>,
}

/// 单次规则匹配命中的最严归并结果。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RuleMatchSummary {
    /// 命中 `Managed` 层规则的最严动作（如有）。
    pub managed_action: Option<RuleAction>,
    /// 命中 `Managed` 层最严规则的说明（如有）。
    pub managed_reason: Option<Arc<str>>,
    /// 跨全层折叠后的最终动作（木桶折叠后的结果）。
    pub action: Option<RuleAction>,
    /// 决定最终动作的最严规则所属层级。
    pub layer: Option<RuleLayer>,
    /// 决定最终动作的规则说明。
    pub reason: Option<Arc<str>>,
}

/// 最大 NFA 状态数（使用 `u128` 寄存器位图实现严格 O(N) 时间、0 字节堆分配匹配）。
const MAX_GLOB_STATES: usize = 127;

#[derive(Debug, Clone)]
enum GlobNode {
    Literal(char),
    AnyChar,
    Class {
        negated: bool,
        ranges: SmallVec<[(char, char); 4]>,
    },
    /// `*` / `**`：匹配任意长度字符序列（epsilon 前进 + 自环）。
    AnySeq,
    /// `**/` 入口态：epsilon 跳过（0 级目录）、`/` 跳至后继、或任意字符进入 `DirBody`。
    DirEntry,
    /// `**/` 目录体态：任意字符自环，遇到 `/` 或 `\` 同步推进至后继。
    DirBody,
}

/// 预编译零堆分配 Thompson NFA 通配匹配器（跨平台 Windows/Linux/macOS 全程 0 分配、零 ReDoS）。
#[derive(Debug, Clone)]
struct CompiledGlob {
    nodes: Box<[GlobNode]>,
    /// 仅包含 `AnySeq` 与 `DirEntry` 状态位，用于 O(1) 跳过无 epsilon 展开的字符步进。
    epsilon_mask: u128,
}

impl CompiledGlob {
    fn compile(pattern: &Arc<str>) -> Result<Self, RuleCompileError> {
        if pattern.is_empty() {
            return Err(RuleCompileError::EmptyMatcher);
        }
        let chars: Vec<char> = pattern.chars().collect();
        let mut nodes = Vec::with_capacity(chars.len());
        let mut i = 0;

        while let Some(&ch) = chars.get(i) {
            match ch {
                '*' => {
                    let is_double_star = chars.get(i + 1) == Some(&'*');
                    if is_double_star {
                        while chars.get(i) == Some(&'*') {
                            i += 1;
                        }
                        if matches!(chars.get(i), Some('/' | '\\')) {
                            i += 1;
                            if !matches!(nodes.last(), Some(GlobNode::DirBody)) {
                                nodes.push(GlobNode::DirEntry);
                                nodes.push(GlobNode::DirBody);
                            }
                        } else if !matches!(nodes.last(), Some(GlobNode::AnySeq)) {
                            nodes.push(GlobNode::AnySeq);
                        }
                    } else {
                        while chars.get(i) == Some(&'*') {
                            i += 1;
                        }
                        if !matches!(nodes.last(), Some(GlobNode::AnySeq)) {
                            nodes.push(GlobNode::AnySeq);
                        }
                    }
                }
                '?' => {
                    nodes.push(GlobNode::AnyChar);
                    i += 1;
                }
                '[' => {
                    i += 1;
                    let negated = matches!(chars.get(i), Some('!' | '^'));
                    if negated {
                        i += 1;
                    }
                    let mut ranges = SmallVec::new();
                    let mut closed = false;
                    while let Some(&c) = chars.get(i) {
                        if c == ']' && !ranges.is_empty() {
                            closed = true;
                            i += 1;
                            break;
                        }
                        if chars.get(i + 1) == Some(&'-')
                            && let Some(&end) = chars.get(i + 2)
                            && end != ']'
                        {
                            if c > end {
                                return Err(RuleCompileError::InvalidGlob {
                                    pattern: Arc::clone(pattern),
                                    detail: Arc::from("descending character range in `[...]`"),
                                });
                            }
                            ranges.push((c, end));
                            i += 3;
                        } else {
                            ranges.push((c, c));
                            i += 1;
                        }
                    }
                    if !closed {
                        return Err(RuleCompileError::InvalidGlob {
                            pattern: Arc::clone(pattern),
                            detail: Arc::from("unclosed character class `[`"),
                        });
                    }
                    nodes.push(GlobNode::Class { negated, ranges });
                }
                lit => {
                    nodes.push(GlobNode::Literal(lit));
                    i += 1;
                }
            }
            if nodes.len() > MAX_GLOB_STATES {
                return Err(RuleCompileError::InvalidGlob {
                    pattern: Arc::clone(pattern),
                    detail: Arc::from("glob pattern exceeds maximum 127 NFA states"),
                });
            }
        }

        let mut epsilon_mask = 0_u128;
        for (idx, node) in nodes.iter().enumerate() {
            if matches!(node, GlobNode::AnySeq | GlobNode::DirEntry) {
                epsilon_mask |= 1_u128 << idx;
            }
        }

        Ok(Self {
            nodes: nodes.into_boxed_slice(),
            epsilon_mask,
        })
    }

    #[inline]
    fn epsilon_closure(&self, mut states: u128) -> u128 {
        if (states & self.epsilon_mask) == 0 {
            return states;
        }
        let mut pending = states & self.epsilon_mask;
        while pending != 0 {
            let idx = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            let Some(node) = self.nodes.get(idx) else {
                continue;
            };
            let target_bit = match node {
                GlobNode::AnySeq => 1_u128 << (idx + 1),
                GlobNode::DirEntry => 1_u128 << (idx + 2),
                GlobNode::Literal(_)
                | GlobNode::AnyChar
                | GlobNode::Class { .. }
                | GlobNode::DirBody => continue,
            };
            if (states & target_bit) == 0 {
                states |= target_bit;
                pending |= target_bit & self.epsilon_mask;
            }
        }
        states
    }

    #[must_use]
    fn is_match(&self, text: &str) -> bool {
        let accept_bit = 1_u128 << self.nodes.len();
        let mut current = self.epsilon_closure(1_u128);

        for ch in text.chars() {
            if current == 0 {
                return false;
            }
            let mut next = 0_u128;
            let mut active = current;
            while active != 0 {
                let idx = active.trailing_zeros() as usize;
                active &= active - 1;
                let Some(node) = self.nodes.get(idx) else {
                    continue;
                };
                match node {
                    GlobNode::Literal(lit) => {
                        if ch == *lit {
                            next |= 1_u128 << (idx + 1);
                        }
                    }
                    GlobNode::AnyChar => {
                        next |= 1_u128 << (idx + 1);
                    }
                    GlobNode::Class { negated, ranges } => {
                        let hit = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                        if hit != *negated {
                            next |= 1_u128 << (idx + 1);
                        }
                    }
                    GlobNode::AnySeq => {
                        next |= 1_u128 << idx;
                    }
                    GlobNode::DirEntry => {
                        next |= 1_u128 << (idx + 1);
                        if ch == '/' || ch == '\\' {
                            next |= 1_u128 << (idx + 2);
                        }
                    }
                    GlobNode::DirBody => {
                        next |= 1_u128 << idx;
                        if ch == '/' || ch == '\\' {
                            next |= 1_u128 << (idx + 1);
                        }
                    }
                }
            }
            current = self.epsilon_closure(next);
        }

        (current & accept_bit) != 0
    }
}

fn compile_tool_glob(selector: &ToolSelector) -> Result<Option<CompiledGlob>, RuleCompileError> {
    match selector {
        ToolSelector::Any | ToolSelector::Exact { .. } | ToolSelector::Kind { .. } | ToolSelector::SourceKind { .. } => {
            Ok(None)
        }
        ToolSelector::Glob { pattern } => {
            if pattern.trim().is_empty() {
                return Err(RuleCompileError::EmptyMatcher);
            }
            Ok(Some(CompiledGlob::compile(pattern)?))
        }
        ToolSelector::McpServer { server } => {
            if server.trim().is_empty() {
                return Err(RuleCompileError::EmptyMatcher);
            }
            Ok(None)
        }
    }
}

fn compile_target_glob(
    matcher: Option<&TargetMatcher>,
) -> Result<Option<CompiledGlob>, RuleCompileError> {
    match matcher {
        None => Ok(None),
        Some(TargetMatcher::Exact { value, .. }) => {
            if value.is_empty() {
                return Err(RuleCompileError::EmptyMatcher);
            }
            Ok(None)
        }
        Some(TargetMatcher::BoundaryPrefix { prefix, .. }) => {
            if prefix.is_empty() {
                return Err(RuleCompileError::EmptyMatcher);
            }
            Ok(None)
        }
        Some(TargetMatcher::Glob { pattern, .. }) => {
            if pattern.is_empty() {
                return Err(RuleCompileError::EmptyMatcher);
            }
            Ok(Some(CompiledGlob::compile(pattern)?))
        }
    }
}

#[inline]
fn kind_matches(expected: Option<&str>, actual: &str) -> bool {
    match expected {
        Some(expected_kind) => expected_kind == actual,
        None => true,
    }
}

/// 边界安全前缀匹配：使用 `strip_prefix` + 首字符检查，零字节切片、UTF-8 安全。
#[must_use]
pub fn matches_boundary_prefix(value: &str, prefix: &str) -> bool {
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    if prefix.ends_with(['/', '\\']) || prefix.chars().last().is_some_and(char::is_whitespace) {
        return true;
    }
    rest.chars()
        .next()
        .is_some_and(|ch| ch.is_whitespace() || ch == '/' || ch == '\\')
}

/// 预编译规则项：直接借用 `raw` 避免重复克隆字段，仅在需要时保存编译期 NFA。
#[derive(Debug, Clone)]
struct CompiledRule {
    raw: PermissionRule,
    tool_glob: Option<CompiledGlob>,
    target_glob: Option<CompiledGlob>,
}

impl CompiledRule {
    fn compile(rule: PermissionRule) -> Result<Self, RuleCompileError> {
        let tool_glob = compile_tool_glob(&rule.tool)?;
        let target_glob = compile_target_glob(rule.target.as_ref())?;
        Ok(Self {
            raw: rule,
            tool_glob,
            target_glob,
        })
    }

    fn matches_tool(&self, tool_name: &str, descriptor: Option<&ToolDescriptor>) -> bool {
        match &self.raw.tool {
            ToolSelector::Any => true,
            ToolSelector::Exact { name } => name.as_str() == tool_name,
            ToolSelector::Glob { .. } => self
                .tool_glob
                .as_ref()
                .is_some_and(|matcher| matcher.is_match(tool_name)),
            ToolSelector::Kind { kind } => descriptor.is_some_and(|d| d.kind == *kind),
            ToolSelector::McpServer { server } => descriptor.is_some_and(|d| match &d.source {
                ToolSource::Mcp { server: actual } => actual.as_ref() == server.as_ref(),
                _ => false,
            }),
            ToolSelector::SourceKind { source } => {
                descriptor.is_some_and(|d| ToolSourceKind::from_tool_source(&d.source) == *source)
            }
        }
    }

    fn matches_target(&self, target: Option<&MatchTarget>) -> bool {
        match (&self.raw.target, target) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(TargetMatcher::Exact { kind, value }), Some(actual)) => {
                kind_matches(kind.as_deref(), actual.kind.as_ref())
                    && actual.value.as_ref() == value.as_ref()
            }
            (Some(TargetMatcher::BoundaryPrefix { kind, prefix }), Some(actual)) => {
                kind_matches(kind.as_deref(), actual.kind.as_ref())
                    && matches_boundary_prefix(actual.value.as_ref(), prefix.as_ref())
            }
            (Some(TargetMatcher::Glob { kind, .. }), Some(actual)) => {
                kind_matches(kind.as_deref(), actual.kind.as_ref())
                    && self
                        .target_glob
                        .as_ref()
                        .is_some_and(|matcher| matcher.is_match(actual.value.as_ref()))
            }
        }
    }
}

/// 预编译规则集合（按精确工具名分桶 O(1) 定位，零锁、支持增量追加与快照分叉）。
#[derive(Debug, Clone)]
pub struct CompiledPolicy {
    rules: Vec<CompiledRule>,
    /// 精确工具名 -> 规则下标桶（`Arc<str>: Borrow<str>` 支持零分配 `&str` 查表）。
    exact_tool_buckets: AHashMap<Arc<str>, SmallVec<[usize; 4]>>,
    /// 非精确工具名规则（`Any` / `Glob` / `Kind` / `McpServer` / `SourceKind`）下标列表。
    general_indices: Vec<usize>,
    /// 静态规则 + `PolicyLock` 的确定性 `blake3` 指纹（不含运行期 `Session` 层规则）。
    pub fingerprint: [u8; 32],
}

impl CompiledPolicy {
    /// 编译初始规则列表并计算确定性策略指纹。
    pub fn compile(
        rules: impl IntoIterator<Item = PermissionRule>,
        lock: &PolicyLock,
    ) -> Result<Self, RuleCompileError> {
        let mut policy = Self {
            rules: Vec::new(),
            exact_tool_buckets: AHashMap::new(),
            general_indices: Vec::new(),
            fingerprint: [0_u8; 32],
        };
        for rule in rules {
            policy.push_rule_without_rehash(rule)?;
        }
        policy.fingerprint = compute_static_fingerprint(&policy.rules, lock);
        Ok(policy)
    }

    /// 构造空策略。
    #[must_use]
    pub fn empty(lock: &PolicyLock) -> Self {
        let fingerprint = compute_static_fingerprint(&[], lock);
        Self {
            rules: Vec::new(),
            exact_tool_buckets: AHashMap::new(),
            general_indices: Vec::new(),
            fingerprint,
        }
    }

    /// 增量追加单条规则；若属静态层则刷新策略指纹。
    pub fn push_rule(
        &mut self,
        rule: PermissionRule,
        lock: &PolicyLock,
    ) -> Result<(), RuleCompileError> {
        let is_static = rule.layer != RuleLayer::Session;
        self.push_rule_without_rehash(rule)?;
        if is_static {
            self.fingerprint = compute_static_fingerprint(&self.rules, lock);
        }
        Ok(())
    }

    /// 批量追加多条规则，仅在包含静态层规则时于尾部一次性重算策略指纹。
    pub fn extend_rules(
        &mut self,
        rules: impl IntoIterator<Item = PermissionRule>,
        lock: &PolicyLock,
    ) -> Result<(), RuleCompileError> {
        let mut saw_static = false;
        for rule in rules {
            saw_static |= rule.layer != RuleLayer::Session;
            self.push_rule_without_rehash(rule)?;
        }
        if saw_static {
            self.fingerprint = compute_static_fingerprint(&self.rules, lock);
        }
        Ok(())
    }

    /// 将指定下标规则原地提升为目标层级并刷新静态指纹（用于 `add_persistent_deny_rule` 写盘成功后避免重复入表）。
    pub(crate) fn promote_rule_layer(
        &mut self,
        idx: usize,
        layer: RuleLayer,
        lock: &PolicyLock,
    ) {
        if let Some(entry) = self.rules.get_mut(idx) {
            entry.raw.layer = layer;
            if layer != RuleLayer::Session {
                self.fingerprint = compute_static_fingerprint(&self.rules, lock);
            }
        }
    }

    /// 当前规则总数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// 当前策略是否不含任何规则。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 仅读访问原始规则迭代器（供子 Agent 派生与审计）。
    pub fn rules(&self) -> impl Iterator<Item = &PermissionRule> {
        self.rules.iter().map(|compiled| &compiled.raw)
    }

    /// 针对单个工具调用与提取出的目标列表执行规则匹配与木桶折叠（热路径零堆分配）。
    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
        targets: &[MatchTarget],
    ) -> RuleMatchSummary {
        let exact_bucket = self.exact_tool_buckets.get(tool_name).map(SmallVec::as_slice);

        // 无参数子目标时，仅评估整工具级（target == None）规则。
        if targets.is_empty() {
            return self.evaluate_single_target(tool_name, descriptor, None, exact_bucket);
        }

        // 复合目标木桶原则：逐条目标独立评估，最终结果取最严（Allow < Ask < HumanOnly < Deny）。
        // 关键边界：若有子目标命中 Allow、另一子目标未命中任何规则，则整体不能视为 Allow（必须退回模式判定/Ask）。
        let mut managed_action: Option<RuleAction> = None;
        let mut managed_reason: Option<Arc<str>> = None;
        let mut strictest_restrictive: Option<(RuleAction, RuleLayer, Option<Arc<str>>)> = None;
        let mut all_targets_allowed = true;
        let mut allow_best_layer: Option<RuleLayer> = None;
        let mut allow_reason: Option<Arc<str>> = None;

        for target in targets {
            let sub =
                self.evaluate_single_target(tool_name, descriptor, Some(target), exact_bucket);

            if let Some(m_act) = sub.managed_action {
                update_strictest_opt(&mut managed_action, &mut managed_reason, m_act, sub.managed_reason);
            }

            match (sub.action, sub.layer) {
                (Some(RuleAction::Allow), Some(layer)) => {
                    let replace = match allow_best_layer {
                        None => true,
                        Some(prev) => layer < prev,
                    };
                    if replace {
                        allow_best_layer = Some(layer);
                        allow_reason = sub.reason;
                    }
                }
                (Some(restrictive), Some(layer)) => {
                    all_targets_allowed = false;
                    update_strictest_triple(
                        &mut strictest_restrictive,
                        restrictive,
                        layer,
                        sub.reason,
                    );
                }
                _ => {
                    all_targets_allowed = false;
                }
            }
        }

        if let Some((action, layer, reason)) = strictest_restrictive {
            return RuleMatchSummary {
                managed_action,
                managed_reason,
                action: Some(action),
                layer: Some(layer),
                reason,
            };
        }

        if all_targets_allowed {
            return RuleMatchSummary {
                managed_action,
                managed_reason,
                action: Some(RuleAction::Allow),
                layer: allow_best_layer,
                reason: allow_reason,
            };
        }

        RuleMatchSummary {
            managed_action,
            managed_reason,
            action: None,
            layer: None,
            reason: None,
        }
    }

    /// 导出 `aelita_tools::ToolFilterPolicy`，在发包前剔除整工具 `Deny` 与子 Agent 不允许的工具。
    #[must_use]
    pub fn export_tool_filter(
        &self,
        allowed_tools: Option<&AHashSet<ToolName>>,
        disallowed_tools: &AHashSet<ToolName>,
    ) -> ToolFilterPolicy {
        let mut denylist = AHashSet::with_capacity(disallowed_tools.len());
        for name in disallowed_tools {
            denylist.insert(Arc::<str>::from(name.as_str()));
        }

        for compiled in &self.rules {
            if compiled.raw.action == RuleAction::Deny
                && compiled.raw.target.is_none()
                && let ToolSelector::Exact { name } = &compiled.raw.tool
            {
                denylist.insert(Arc::<str>::from(name.as_str()));
            }
        }

        let allowlist = allowed_tools.map(|set| {
            let mut out = AHashSet::with_capacity(set.len());
            for name in set {
                out.insert(Arc::<str>::from(name.as_str()));
            }
            out
        });

        ToolFilterPolicy {
            allowlist,
            denylist,
            keep_meta_tools: true,
        }
    }

    fn evaluate_single_target(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
        target: Option<&MatchTarget>,
        exact_bucket: Option<&[usize]>,
    ) -> RuleMatchSummary {
        let mut managed_action: Option<RuleAction> = None;
        let mut managed_reason: Option<&Arc<str>> = None;
        let mut overall: Option<(RuleAction, RuleLayer, Option<&Arc<str>>)> = None;

        let exact_iter = exact_bucket.into_iter().flatten().copied();
        let general_iter = self.general_indices.iter().copied();

        for idx in exact_iter.chain(general_iter) {
            let Some(compiled) = self.rules.get(idx) else {
                continue;
            };
            if !compiled.matches_tool(tool_name, descriptor) || !compiled.matches_target(target) {
                continue;
            }

            let action = compiled.raw.action;
            let layer = compiled.raw.layer;
            let reason = compiled.raw.reason.as_ref();

            if layer == RuleLayer::Managed {
                update_strictest_opt(&mut managed_action, &mut managed_reason, action, reason);
            }
            update_strictest_triple(&mut overall, action, layer, reason);
        }

        let (action, layer, reason) = match overall {
            Some((act, lay, rsn)) => (Some(act), Some(lay), rsn.map(Arc::clone)),
            None => (None, None, None),
        };

        RuleMatchSummary {
            managed_action,
            managed_reason: managed_reason.map(Arc::clone),
            action,
            layer,
            reason,
        }
    }

    fn push_rule_without_rehash(&mut self, rule: PermissionRule) -> Result<(), RuleCompileError> {
        let compiled = CompiledRule::compile(rule)?;
        let idx = self.rules.len();
        match &compiled.raw.tool {
            ToolSelector::Exact { name } => {
                self.exact_tool_buckets
                    .entry(Arc::<str>::from(name.as_str()))
                    .or_default()
                    .push(idx);
            }
            ToolSelector::Any
            | ToolSelector::Glob { .. }
            | ToolSelector::Kind { .. }
            | ToolSelector::McpServer { .. }
            | ToolSelector::SourceKind { .. } => {
                self.general_indices.push(idx);
            }
        }
        self.rules.push(compiled);
        Ok(())
    }
}

fn update_strictest_opt<T>(
    slot_action: &mut Option<RuleAction>,
    slot_reason: &mut Option<T>,
    action: RuleAction,
    reason: Option<T>,
) {
    let should_replace = match *slot_action {
        None => true,
        Some(prev) => action > prev || (action == prev && slot_reason.is_none() && reason.is_some()),
    };
    if should_replace {
        *slot_action = Some(action);
        *slot_reason = reason;
    }
}

fn update_strictest_triple<T>(
    slot: &mut Option<(RuleAction, RuleLayer, Option<T>)>,
    action: RuleAction,
    layer: RuleLayer,
    reason: Option<T>,
) {
    let should_replace = match slot {
        None => true,
        Some((prev_action, prev_layer, prev_reason)) => {
            action > *prev_action
                || (action == *prev_action
                    && (layer < *prev_layer
                        || (layer == *prev_layer && prev_reason.is_none() && reason.is_some())))
        }
    };
    if should_replace {
        *slot = Some((action, layer, reason));
    }
}

/// 校验单条规则的匹配器语法（零临时策略表构建、零哈希开销）。
pub(crate) fn validate_rule(rule: &PermissionRule) -> Result<(), RuleCompileError> {
    let _tool = compile_tool_glob(&rule.tool)?;
    let _target = compile_target_glob(rule.target.as_ref())?;
    Ok(())
}

/// 将单条规则确定性写入 `blake3::Hasher`（零堆分配）。
pub(crate) fn hash_rule(hasher: &mut Hasher, raw: &PermissionRule) {
    hasher.update(&[raw.layer.tag_byte(), raw.action.tag_byte()]);
    match &raw.tool {
        ToolSelector::Any => {
            hasher.update(&[0]);
        }
        ToolSelector::Exact { name } => {
            hasher.update(&[1]);
            hash_len_prefixed(hasher, name.as_str().as_bytes());
        }
        ToolSelector::Glob { pattern } => {
            hasher.update(&[2]);
            hash_len_prefixed(hasher, pattern.as_bytes());
        }
        ToolSelector::Kind { kind } => {
            hasher.update(&[3, tool_kind_tag(*kind)]);
        }
        ToolSelector::McpServer { server } => {
            hasher.update(&[4]);
            hash_len_prefixed(hasher, server.as_bytes());
        }
        ToolSelector::SourceKind { source } => {
            hasher.update(&[5, source.tag_byte()]);
        }
    }
    match &raw.target {
        None => {
            hasher.update(&[0]);
        }
        Some(TargetMatcher::Exact { kind, value }) => {
            hasher.update(&[1]);
            hash_opt_str(hasher, kind.as_deref());
            hash_len_prefixed(hasher, value.as_bytes());
        }
        Some(TargetMatcher::BoundaryPrefix { kind, prefix }) => {
            hasher.update(&[2]);
            hash_opt_str(hasher, kind.as_deref());
            hash_len_prefixed(hasher, prefix.as_bytes());
        }
        Some(TargetMatcher::Glob { kind, pattern }) => {
            hasher.update(&[3]);
            hash_opt_str(hasher, kind.as_deref());
            hash_len_prefixed(hasher, pattern.as_bytes());
        }
    }
}

fn compute_static_fingerprint(rules: &[CompiledRule], lock: &PolicyLock) -> [u8; 32] {
    let mut hasher = Hasher::new();
    hasher.update(b"aelita-permission-policy-v1");
    hasher.update(&[
        u8::from(lock.forbid_bypass),
        u8::from(lock.forbid_auto),
        u8::from(lock.forbid_persistence),
        lock.max_mode.map_or(u8::MAX, |m| m.tag_byte()),
    ]);

    for compiled in rules {
        if compiled.raw.layer == RuleLayer::Session {
            continue;
        }
        hash_rule(&mut hasher, &compiled.raw);
    }

    *hasher.finalize().as_bytes()
}

fn hash_opt_str(hasher: &mut Hasher, value: Option<&str>) {
    match value {
        Some(text) => {
            hasher.update(&[1]);
            hash_len_prefixed(hasher, text.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_len_prefixed(hasher: &mut Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

const fn tool_kind_tag(kind: ToolKind) -> u8 {
    match kind {
        ToolKind::Read => 0,
        ToolKind::Write => 1,
        ToolKind::Edit => 2,
        ToolKind::Search => 3,
        ToolKind::Execute => 4,
        ToolKind::Network => 5,
        ToolKind::Subagent => 6,
        ToolKind::Control => 7,
        ToolKind::MetaSearch => 8,
        ToolKind::MetaInvoke => 9,
        ToolKind::Mcp => 10,
        ToolKind::Other => 11,
    }
}
