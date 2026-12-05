//! 四态决策格、4 级规则分层、分桶预编译匹配器与 `ToolFilterPolicy` 导出。

use crate::analyzer::MatchTarget;
use crate::error::RuleCompileError;
use crate::mode::PolicyLock;
use aelita_tools::{ToolDescriptor, ToolFilterPolicy, ToolKind, ToolSource};
use aelita_types::id::ToolName;
use ahash::{AHashMap, AHashSet};
use blake3::Hasher;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::{array, iter, sync::Arc};

#[repr(u8)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow = 0,
    Ask = 1,
    HumanOnly = 2,
    #[default]
    Deny = 3,
}
impl RuleAction {
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        self as u8
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLayer {
    Managed = 0,
    Project = 1,
    User = 2,
    Session = 3,
}
impl RuleLayer {
    #[must_use]
    pub const fn tag_byte(self) -> u8 {
        self as u8
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSourceKind {
    Core = 0,
    BuiltinDeferred = 1,
    Mcp = 2,
    Plugin = 3,
    Dynamic = 4,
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
        self as u8
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetMatcher {
    Exact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<Arc<str>>,
        value: Arc<str>,
    },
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
impl TargetMatcher {
    pub(crate) fn kind_and_value(&self) -> (Option<&str>, &str) {
        match self {
            Self::Exact { kind, value } => (kind.as_deref(), value),
            Self::BoundaryPrefix { kind, prefix } => (kind.as_deref(), prefix),
            Self::Glob { kind, pattern } => (kind.as_deref(), pattern),
        }
    }
    pub(crate) fn raw_value(&self) -> &str {
        self.kind_and_value().1
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub layer: RuleLayer,
    pub action: RuleAction,
    pub tool: ToolSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetMatcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Arc<str>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RuleMatchSummary {
    pub managed_action: Option<RuleAction>,
    pub managed_reason: Option<Arc<str>>,
    pub action: Option<RuleAction>,
    pub layer: Option<RuleLayer>,
    pub reason: Option<Arc<str>>,
}

const MAX_GLOB_STATES: usize = 127;

#[derive(Debug, Clone)]
enum GlobNode {
    Literal(char),
    AnyChar,
    Class {
        negated: bool,
        ranges: SmallVec<[(char, char); 4]>,
    },
    AnySeq,
    DirEntry,
    DirBody,
}

#[derive(Debug, Clone)]
struct CompiledGlob {
    nodes: Box<[GlobNode]>,
    epsilon_mask: u128,
}

fn invalid_glob(pattern: &Arc<str>, detail: &'static str) -> RuleCompileError {
    RuleCompileError::InvalidGlob {
        pattern: Arc::clone(pattern),
        detail: Arc::from(detail),
    }
}

impl CompiledGlob {
    fn compile(pattern: &Arc<str>) -> Result<Self, RuleCompileError> {
        if pattern.is_empty() {
            return Err(RuleCompileError::EmptyMatcher);
        }
        let chars: Vec<char> = pattern.chars().collect();
        let (mut nodes, mut i) = (Vec::with_capacity(chars.len()), 0);
        while let Some(&ch) = chars.get(i) {
            match ch {
                '*' => {
                    let start = i;
                    while chars.get(i) == Some(&'*') {
                        i += 1;
                    }
                    if i - start >= 2 && matches!(chars.get(i), Some('/' | '\\')) {
                        i += 1;
                        if !matches!(nodes.last(), Some(GlobNode::DirBody)) {
                            nodes.push(GlobNode::DirEntry);
                            nodes.push(GlobNode::DirBody);
                        }
                    } else if !matches!(nodes.last(), Some(GlobNode::AnySeq)) {
                        nodes.push(GlobNode::AnySeq);
                    }
                }
                '?' => {
                    nodes.push(GlobNode::AnyChar);
                    i += 1;
                }
                '[' => {
                    i += 1;
                    let negated = matches!(chars.get(i), Some('!' | '^'));
                    i += usize::from(negated);
                    let (mut ranges, mut closed) = (SmallVec::new(), false);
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
                                return Err(invalid_glob(
                                    pattern,
                                    "descending character range in `[...]`",
                                ));
                            }
                            ranges.push((c, end));
                            i += 3;
                        } else {
                            ranges.push((c, c));
                            i += 1;
                        }
                    }
                    if !closed {
                        return Err(invalid_glob(pattern, "unclosed character class `[`"));
                    }
                    nodes.push(GlobNode::Class { negated, ranges });
                }
                lit => {
                    nodes.push(GlobNode::Literal(lit));
                    i += 1;
                }
            }
            if nodes.len() > MAX_GLOB_STATES {
                return Err(invalid_glob(
                    pattern,
                    "glob pattern exceeds maximum 127 NFA states",
                ));
            }
        }
        let epsilon_mask = nodes.iter().enumerate().fold(0_u128, |m, (idx, n)| {
            if matches!(n, GlobNode::AnySeq | GlobNode::DirEntry) {
                m | (1_u128 << idx)
            } else {
                m
            }
        });
        Ok(Self {
            nodes: nodes.into_boxed_slice(),
            epsilon_mask,
        })
    }

    #[inline]
    fn epsilon_closure(&self, mut states: u128) -> u128 {
        let mut pending = states & self.epsilon_mask;
        while pending != 0 {
            let idx = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            let bit = match self.nodes.get(idx) {
                Some(GlobNode::AnySeq) => 1_u128 << (idx + 1),
                Some(GlobNode::DirEntry) => 1_u128 << (idx + 2),
                _ => continue,
            };
            if (states & bit) == 0 {
                states |= bit;
                pending |= bit & self.epsilon_mask;
            }
        }
        states
    }

    fn is_match(&self, text: &str) -> bool {
        let accept_bit = 1_u128 << self.nodes.len();
        let mut current = self.epsilon_closure(1_u128);
        for ch in text.chars() {
            if current == 0 {
                return false;
            }
            let (mut next, mut active) = (0_u128, current);
            while active != 0 {
                let idx = active.trailing_zeros() as usize;
                active &= active - 1;
                match self.nodes.get(idx) {
                    Some(GlobNode::Literal(lit)) if ch == *lit => next |= 1_u128 << (idx + 1),
                    Some(GlobNode::AnyChar) => next |= 1_u128 << (idx + 1),
                    Some(GlobNode::Class { negated, ranges })
                        if ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi) != *negated =>
                    {
                        next |= 1_u128 << (idx + 1)
                    }
                    Some(GlobNode::AnySeq) => next |= 1_u128 << idx,
                    Some(GlobNode::DirEntry) => {
                        next |= 1_u128 << (idx + 1);
                        if ch == '/' || ch == '\\' {
                            next |= 1_u128 << (idx + 2);
                        }
                    }
                    Some(GlobNode::DirBody) => {
                        next |= 1_u128 << idx;
                        if ch == '/' || ch == '\\' {
                            next |= 1_u128 << (idx + 1);
                        }
                    }
                    _ => {}
                }
            }
            current = self.epsilon_closure(next);
        }
        (current & accept_bit) != 0
    }
}

#[derive(Debug, Clone)]
enum GlobMatcher {
    Any,
    Literal(Arc<str>),
    Prefix(Arc<str>),
    Suffix(Arc<str>),
    Contains(Arc<str>),
    Nfa(Box<CompiledGlob>),
}

impl GlobMatcher {
    fn compile(pattern: &Arc<str>) -> Result<Self, RuleCompileError> {
        let nfa = CompiledGlob::compile(pattern)?;
        let nodes = nfa.nodes.as_ref();
        if let [GlobNode::AnySeq] = nodes {
            return Ok(Self::Any);
        }
        if nodes.iter().all(|n| matches!(n, GlobNode::Literal(_))) {
            return Ok(Self::Literal(Arc::clone(pattern)));
        }
        if let Some((GlobNode::AnySeq, rest)) = nodes.split_last()
            && let Some(p) = literals_to_arc(rest)
        {
            return Ok(Self::Prefix(p));
        }
        if let Some((GlobNode::AnySeq, rest)) = nodes.split_first() {
            if let Some(s) = literals_to_arc(rest) {
                return Ok(Self::Suffix(s));
            }
            if let Some((GlobNode::AnySeq, mid)) = rest.split_last()
                && let Some(m) = literals_to_arc(mid)
            {
                return Ok(Self::Contains(m));
            }
        }
        Ok(Self::Nfa(Box::new(nfa)))
    }

    #[inline]
    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(l) => text == l.as_ref(),
            Self::Prefix(p) => text.starts_with(p.as_ref()),
            Self::Suffix(s) => text.ends_with(s.as_ref()),
            Self::Contains(m) => text.contains(m.as_ref()),
            Self::Nfa(nfa) => nfa.is_match(text),
        }
    }
}

fn literals_to_arc(slice: &[GlobNode]) -> Option<Arc<str>> {
    if !slice.iter().all(|n| matches!(n, GlobNode::Literal(_))) {
        return None;
    }
    let s: String = slice
        .iter()
        .filter_map(|n| match n {
            GlobNode::Literal(ch) => Some(*ch),
            _ => None,
        })
        .collect();
    Some(Arc::from(s))
}

fn compile_tool_glob(selector: &ToolSelector) -> Result<Option<GlobMatcher>, RuleCompileError> {
    match selector {
        ToolSelector::Glob { pattern } if pattern.trim().is_empty() => {
            Err(RuleCompileError::EmptyMatcher)
        }
        ToolSelector::Glob { pattern } => Ok(Some(GlobMatcher::compile(pattern)?)),
        ToolSelector::McpServer { server } if server.trim().is_empty() => {
            Err(RuleCompileError::EmptyMatcher)
        }
        _ => Ok(None),
    }
}

fn compile_target_glob(
    matcher: Option<&TargetMatcher>,
) -> Result<Option<GlobMatcher>, RuleCompileError> {
    let Some(m) = matcher else {
        return Ok(None);
    };
    if m.raw_value().is_empty() {
        return Err(RuleCompileError::EmptyMatcher);
    }
    match m {
        TargetMatcher::Glob { pattern, .. } => Ok(Some(GlobMatcher::compile(pattern)?)),
        _ => Ok(None),
    }
}

#[must_use]
pub fn matches_boundary_prefix(value: &str, prefix: &str) -> bool {
    let Some(rest) = value.strip_prefix(prefix) else {
        return false;
    };
    rest.is_empty()
        || prefix.ends_with(['/', '\\'])
        || prefix.chars().last().is_some_and(char::is_whitespace)
        || rest
            .chars()
            .next()
            .is_some_and(|ch| ch.is_whitespace() || ch == '/' || ch == '\\')
}

#[derive(Debug, Clone)]
struct CompiledRule {
    raw: PermissionRule,
    tool_glob: Option<GlobMatcher>,
    target_glob: Option<GlobMatcher>,
}

impl CompiledRule {
    fn compile(rule: PermissionRule) -> Result<Self, RuleCompileError> {
        let (tool_glob, target_glob) = (
            compile_tool_glob(&rule.tool)?,
            compile_target_glob(rule.target.as_ref())?,
        );
        Ok(Self {
            raw: rule,
            tool_glob,
            target_glob,
        })
    }

    fn matches_target(&self, target: Option<&MatchTarget>) -> bool {
        let (Some(matcher), Some(actual)) = (&self.raw.target, target) else {
            return self.raw.target.is_none();
        };
        let (expected_kind, raw_val) = matcher.kind_and_value();
        if expected_kind.is_some_and(|k| k != actual.kind.as_ref()) {
            return false;
        }
        match matcher {
            TargetMatcher::Exact { .. } => actual.value.as_ref() == raw_val,
            TargetMatcher::BoundaryPrefix { .. } => {
                matches_boundary_prefix(actual.value.as_ref(), raw_val)
            }
            TargetMatcher::Glob { .. } => self
                .target_glob
                .as_ref()
                .is_some_and(|m| m.is_match(actual.value.as_ref())),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Strictest<'a>(Option<(RuleAction, RuleLayer, Option<&'a Arc<str>>)>);

impl<'a> Strictest<'a> {
    #[inline]
    fn merge(&mut self, action: RuleAction, layer: RuleLayer, reason: Option<&'a Arc<str>>) {
        let replace = match self.0 {
            None => true,
            Some((pa, pl, pr)) => {
                action > pa
                    || (action == pa
                        && (layer < pl || (layer == pl && pr.is_none() && reason.is_some())))
            }
        };
        if replace {
            self.0 = Some((action, layer, reason));
        }
    }
}

fn build_summary(managed: Strictest<'_>, overall: Strictest<'_>) -> RuleMatchSummary {
    let (managed_action, managed_reason) = managed
        .0
        .map_or((None, None), |(a, _, r)| (Some(a), r.map(Arc::clone)));
    let (action, layer, reason) = overall.0.map_or((None, None, None), |(a, l, r)| {
        (Some(a), Some(l), r.map(Arc::clone))
    });
    RuleMatchSummary {
        managed_action,
        managed_reason,
        action,
        layer,
        reason,
    }
}

#[derive(Debug, Clone)]
pub struct CompiledPolicy {
    rules: Vec<CompiledRule>,
    exact_tool_buckets: AHashMap<Arc<str>, SmallVec<[usize; 4]>>,
    kind_buckets: [SmallVec<[usize; 4]>; 12],
    source_kind_buckets: [SmallVec<[usize; 4]>; 5],
    mcp_server_buckets: AHashMap<Arc<str>, SmallVec<[usize; 4]>>,
    general_indices: Vec<usize>,
    pub fingerprint: [u8; 32],
}

impl CompiledPolicy {
    fn blank() -> Self {
        Self {
            rules: Vec::new(),
            exact_tool_buckets: AHashMap::new(),
            kind_buckets: array::from_fn(|_| SmallVec::new()),
            source_kind_buckets: array::from_fn(|_| SmallVec::new()),
            mcp_server_buckets: AHashMap::new(),
            general_indices: Vec::new(),
            fingerprint: [0_u8; 32],
        }
    }

    pub fn compile(
        rules: impl IntoIterator<Item = PermissionRule>,
        lock: &PolicyLock,
    ) -> Result<Self, RuleCompileError> {
        let mut policy = Self::blank();
        for rule in rules {
            policy.push_rule_without_rehash(rule)?;
        }
        policy.refresh_fingerprint(lock);
        Ok(policy)
    }
    #[must_use]
    pub fn empty(lock: &PolicyLock) -> Self {
        let mut p = Self::blank();
        p.refresh_fingerprint(lock);
        p
    }
    pub fn push_rule(
        &mut self,
        rule: PermissionRule,
        lock: &PolicyLock,
    ) -> Result<(), RuleCompileError> {
        self.extend_rules(iter::once(rule), lock)
    }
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
            self.refresh_fingerprint(lock);
        }
        Ok(())
    }
    pub(crate) fn refresh_fingerprint(&mut self, lock: &PolicyLock) {
        self.fingerprint = compute_static_fingerprint(&self.rules, lock);
    }
    pub(crate) fn promote_rule_layer(&mut self, idx: usize, layer: RuleLayer, lock: &PolicyLock) {
        if let Some(entry) = self.rules.get_mut(idx) {
            entry.raw.layer = layer;
            if layer != RuleLayer::Session {
                self.refresh_fingerprint(lock);
            }
        }
    }
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
    pub fn rules(&self) -> impl Iterator<Item = &PermissionRule> {
        self.rules.iter().map(|c| &c.raw)
    }

    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
        targets: &[MatchTarget],
    ) -> RuleMatchSummary {
        if targets.len() <= 1 {
            let (mut managed, mut overall) = (Strictest::default(), Strictest::default());
            self.for_each_matching_rule(tool_name, descriptor, |idx| {
                self.apply_rule(idx, targets.first(), &mut managed, &mut overall)
            });
            return build_summary(managed, overall);
        }
        let mut matched = SmallVec::<[usize; 32]>::new();
        self.for_each_matching_rule(tool_name, descriptor, |idx| matched.push(idx));
        if matched.is_empty() {
            return RuleMatchSummary::default();
        }

        let (mut managed, mut restrictive, mut best_allow, mut all_allowed) = (
            Strictest::default(),
            Strictest::default(),
            Strictest::default(),
            true,
        );
        for target in targets {
            let mut sub = Strictest::default();
            for &idx in &matched {
                self.apply_rule(idx, Some(target), &mut managed, &mut sub);
            }
            match sub.0 {
                Some((RuleAction::Allow, layer, reason)) => {
                    best_allow.merge(RuleAction::Allow, layer, reason)
                }
                Some((action, layer, reason)) => {
                    all_allowed = false;
                    restrictive.merge(action, layer, reason);
                }
                None => all_allowed = false,
            }
        }
        let overall = if restrictive.0.is_some() {
            restrictive
        } else if all_allowed {
            best_allow
        } else {
            Strictest::default()
        };
        build_summary(managed, overall)
    }

    #[must_use]
    pub fn export_tool_filter(
        &self,
        allowed_tools: Option<&AHashSet<ToolName>>,
        disallowed_tools: &AHashSet<ToolName>,
    ) -> ToolFilterPolicy {
        let mut denylist: AHashSet<Arc<str>> = disallowed_tools
            .iter()
            .map(|n| Arc::<str>::from(n.as_str()))
            .collect();
        for c in &self.rules {
            if c.raw.action == RuleAction::Deny
                && c.raw.target.is_none()
                && let ToolSelector::Exact { name } = &c.raw.tool
            {
                denylist.insert(Arc::<str>::from(name.as_str()));
            }
        }
        let allowlist =
            allowed_tools.map(|set| set.iter().map(|n| Arc::<str>::from(n.as_str())).collect());
        ToolFilterPolicy {
            allowlist,
            denylist,
            keep_meta_tools: true,
        }
    }

    #[inline]
    fn apply_rule<'a>(
        &'a self,
        idx: usize,
        target: Option<&MatchTarget>,
        managed: &mut Strictest<'a>,
        overall: &mut Strictest<'a>,
    ) {
        if let Some(r) = self.rules.get(idx)
            && r.matches_target(target)
        {
            let reason = r.raw.reason.as_ref();
            if r.raw.layer == RuleLayer::Managed {
                managed.merge(r.raw.action, RuleLayer::Managed, reason);
            }
            overall.merge(r.raw.action, r.raw.layer, reason);
        }
    }

    fn for_each_matching_rule(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
        mut visit: impl FnMut(usize),
    ) {
        let mut emit = |slice: &[usize]| {
            for &idx in slice {
                visit(idx);
            }
        };
        if let Some(b) = self.exact_tool_buckets.get(tool_name) {
            emit(b);
        }
        if let Some(desc) = descriptor {
            if let Some(b) = self.kind_buckets.get(usize::from(tool_kind_tag(desc.kind))) {
                emit(b);
            }
            if let Some(b) = self.source_kind_buckets.get(usize::from(
                ToolSourceKind::from_tool_source(&desc.source).tag_byte(),
            )) {
                emit(b);
            }
            if let ToolSource::Mcp { server } = &desc.source
                && let Some(b) = self.mcp_server_buckets.get(server.as_ref())
            {
                emit(b);
            }
        }
        for &idx in &self.general_indices {
            if let Some(r) = self.rules.get(idx)
                && r.tool_glob.as_ref().is_none_or(|g| g.is_match(tool_name))
            {
                visit(idx);
            }
        }
    }

    fn push_rule_without_rehash(&mut self, rule: PermissionRule) -> Result<(), RuleCompileError> {
        let (compiled, idx) = (CompiledRule::compile(rule)?, self.rules.len());
        match &compiled.raw.tool {
            ToolSelector::Exact { name } => self
                .exact_tool_buckets
                .entry(Arc::<str>::from(name.as_str()))
                .or_default()
                .push(idx),
            ToolSelector::Kind { kind } => {
                if let Some(b) = self.kind_buckets.get_mut(usize::from(tool_kind_tag(*kind))) {
                    b.push(idx);
                }
            }
            ToolSelector::SourceKind { source } => {
                if let Some(b) = self
                    .source_kind_buckets
                    .get_mut(usize::from(source.tag_byte()))
                {
                    b.push(idx);
                }
            }
            ToolSelector::McpServer { server } => self
                .mcp_server_buckets
                .entry(Arc::clone(server))
                .or_default()
                .push(idx),
            ToolSelector::Any | ToolSelector::Glob { .. } => self.general_indices.push(idx),
        }
        self.rules.push(compiled);
        Ok(())
    }
}

pub(crate) fn validate_rule(rule: &PermissionRule) -> Result<(), RuleCompileError> {
    let (_tool, _target) = (
        compile_tool_glob(&rule.tool)?,
        compile_target_glob(rule.target.as_ref())?,
    );
    Ok(())
}

pub(crate) fn hash_rule(hasher: &mut Hasher, raw: &PermissionRule) {
    hasher.update(&[raw.layer.tag_byte(), raw.action.tag_byte()]);
    match &raw.tool {
        ToolSelector::Any => {
            hasher.update(&[0]);
        }
        ToolSelector::Exact { name } => hash_tagged_bytes(hasher, 1, name.as_str().as_bytes()),
        ToolSelector::Glob { pattern } => hash_tagged_bytes(hasher, 2, pattern.as_bytes()),
        ToolSelector::Kind { kind } => {
            hasher.update(&[3, tool_kind_tag(*kind)]);
        }
        ToolSelector::McpServer { server } => hash_tagged_bytes(hasher, 4, server.as_bytes()),
        ToolSelector::SourceKind { source } => {
            hasher.update(&[5, source.tag_byte()]);
        }
    }
    match &raw.target {
        None => {
            hasher.update(&[0]);
        }
        Some(m) => {
            let tag = match m {
                TargetMatcher::Exact { .. } => 1,
                TargetMatcher::BoundaryPrefix { .. } => 2,
                TargetMatcher::Glob { .. } => 3,
            };
            let (kind, val) = m.kind_and_value();
            hasher.update(&[tag]);
            match kind {
                Some(k) => hash_tagged_bytes(hasher, 1, k.as_bytes()),
                None => {
                    hasher.update(&[0]);
                }
            }
            hash_len_prefixed(hasher, val.as_bytes());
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
    for c in rules.iter().filter(|c| c.raw.layer != RuleLayer::Session) {
        hash_rule(&mut hasher, &c.raw);
    }
    *hasher.finalize().as_bytes()
}

fn hash_tagged_bytes(hasher: &mut Hasher, tag: u8, bytes: &[u8]) {
    hasher.update(&[tag]);
    hash_len_prefixed(hasher, bytes);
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
