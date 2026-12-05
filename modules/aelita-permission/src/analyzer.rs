//! 工具无关的参数分析扩展契约与默认 `ToolDescriptor` 兜底。

use crate::error::ToolPermissionError;
use crate::rule::{PermissionRule, RuleAction, RuleLayer, ToolSelector, ToolSourceKind};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind, ToolSource};
use aelita_types::{basic_types::ToolUse, id::ToolName};
use ahash::AHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTarget {
    pub kind: Arc<str>,
    pub value: Arc<str>,
    pub is_read_only: Option<bool>,
}
impl MatchTarget {
    #[must_use]
    pub fn new(kind: impl Into<Arc<str>>, value: impl Into<Arc<str>>) -> Self {
        Self {
            kind: kind.into(),
            value: value.into(),
            is_read_only: None,
        }
    }
    #[must_use]
    pub fn with_read_only(mut self, is_read_only: bool) -> Self {
        self.is_read_only = Some(is_read_only);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    Exact,
    Prefix,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantOffer {
    pub label: Arc<str>,
    pub scope: GrantScope,
    pub rule: PermissionRule,
    pub suggest_persistable: bool,
}

#[derive(Debug, Default)]
pub struct ToolAnalysis {
    pub is_read_only: Option<bool>,
    pub is_destructive: bool,
    pub force_human_only: bool,
    pub hard_deny_reason: Option<Arc<str>>,
    pub targets: SmallVec<[MatchTarget; 2]>,
    pub purpose: Option<Arc<str>>,
    pub reasons: Vec<(Arc<str>, Arc<str>)>,
    pub command_preview: Option<Arc<str>>,
    pub grant_offers: Option<SmallVec<[GrantOffer; 2]>>,
}

impl ToolAnalysis {
    #[must_use]
    pub fn effective_is_read_only(&self, descriptor: Option<&ToolDescriptor>) -> bool {
        if self.is_destructive {
            return false;
        }
        if !self.targets.is_empty() {
            if self.targets.iter().any(|t| t.is_read_only == Some(false)) {
                return false;
            }
            if self.targets.iter().all(|t| t.is_read_only == Some(true)) {
                return true;
            }
        }
        match self.is_read_only {
            Some(flag) => flag,
            None => descriptor.is_some_and(is_descriptor_read_only),
        }
    }
}

pub trait ToolAnalyzer: Send + Sync {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        descriptor: Option<&ToolDescriptor>,
        services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError>;
}

#[derive(Default, Clone)]
pub struct AnalyzerRegistry {
    by_name: AHashMap<Arc<str>, Arc<dyn ToolAnalyzer>>,
    by_mcp_server: AHashMap<Arc<str>, Arc<dyn ToolAnalyzer>>,
    by_source_kind: AHashMap<ToolSourceKind, Arc<dyn ToolAnalyzer>>,
    by_kind: AHashMap<ToolKind, Arc<dyn ToolAnalyzer>>,
}

impl Debug for AnalyzerRegistry {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnalyzerRegistry")
            .field("by_name_count", &self.by_name.len())
            .field("by_mcp_server_count", &self.by_mcp_server.len())
            .field("by_source_kind_count", &self.by_source_kind.len())
            .field("by_kind_count", &self.by_kind.len())
            .finish()
    }
}

impl AnalyzerRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn register_by_name(&mut self, name: ToolName, analyzer: Arc<dyn ToolAnalyzer>) {
        self.by_name
            .insert(Arc::<str>::from(name.as_str()), analyzer);
    }
    pub fn register_by_mcp_server(
        &mut self,
        server: impl Into<Arc<str>>,
        analyzer: Arc<dyn ToolAnalyzer>,
    ) {
        self.by_mcp_server.insert(server.into(), analyzer);
    }
    pub fn register_by_source_kind(
        &mut self,
        source_kind: ToolSourceKind,
        analyzer: Arc<dyn ToolAnalyzer>,
    ) {
        self.by_source_kind.insert(source_kind, analyzer);
    }
    pub fn register_by_kind(&mut self, kind: ToolKind, analyzer: Arc<dyn ToolAnalyzer>) {
        self.by_kind.insert(kind, analyzer);
    }

    #[must_use]
    pub fn resolve(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
    ) -> Option<&dyn ToolAnalyzer> {
        if let Some(a) = self.by_name.get(tool_name) {
            return Some(a.as_ref());
        }
        let desc = descriptor?;
        if let ToolSource::Mcp { server } = &desc.source
            && let Some(a) = self.by_mcp_server.get(server.as_ref())
        {
            return Some(a.as_ref());
        }
        if let Some(a) = self
            .by_source_kind
            .get(&ToolSourceKind::from_tool_source(&desc.source))
        {
            return Some(a.as_ref());
        }
        self.by_kind.get(&desc.kind).map(Arc::as_ref)
    }

    pub fn analyze(
        &self,
        tool_use: &ToolUse,
        descriptor: Option<&ToolDescriptor>,
        services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError> {
        match self.resolve(tool_use.name.as_str(), descriptor) {
            Some(analyzer) => analyzer.analyze(tool_use, descriptor, services),
            None => Ok(default_analysis(tool_use, descriptor)),
        }
    }
}

#[must_use]
pub fn default_analysis(_tool_use: &ToolUse, descriptor: Option<&ToolDescriptor>) -> ToolAnalysis {
    ToolAnalysis {
        is_read_only: descriptor.map(is_descriptor_read_only),
        force_human_only: descriptor.is_some_and(|d| d.requires_user_interaction),
        ..ToolAnalysis::default()
    }
}

#[must_use]
pub fn build_default_tool_offer(tool_name: &ToolName, force_human_only: bool) -> GrantOffer {
    GrantOffer {
        label: Arc::<str>::from(format!("Allow tool `{tool_name}`")),
        scope: GrantScope::Tool,
        rule: PermissionRule {
            layer: RuleLayer::Session,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: tool_name.clone(),
            },
            target: None,
            reason: None,
        },
        suggest_persistable: !force_human_only,
    }
}

#[must_use]
pub const fn is_descriptor_read_only(descriptor: &ToolDescriptor) -> bool {
    matches!(
        descriptor.kind,
        ToolKind::Read | ToolKind::Search | ToolKind::MetaSearch
    )
}
