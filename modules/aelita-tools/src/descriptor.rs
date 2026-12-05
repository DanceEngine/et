//! 工具静态元数据描述（构建期冻结，运行期零分配借用）。

use aelita_types::id::{ToolAlias, ToolName};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolSource {
    Core,
    BuiltinDeferred,
    Mcp { server: Arc<str> },
    Plugin { plugin_id: Arc<str> },
    Dynamic,
}

impl ToolSource {
    #[must_use]
    pub const fn segment_rank(&self) -> u8 {
        match self {
            Self::Core => 0,
            Self::BuiltinDeferred => 1,
            Self::Mcp { .. } => 2,
            Self::Plugin { .. } | Self::Dynamic => 3,
        }
    }
    #[must_use]
    pub const fn is_core(&self) -> bool {
        matches!(self, Self::Core)
    }
    #[must_use]
    pub const fn is_external(&self) -> bool {
        matches!(self, Self::Mcp { .. } | Self::Plugin { .. } | Self::Dynamic)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    Direct,
    Deferred,
    Hidden,
}

impl ToolExposure {
    #[must_use]
    pub const fn is_direct(self) -> bool {
        matches!(self, Self::Direct)
    }
    #[must_use]
    pub const fn is_deferred(self) -> bool {
        matches!(self, Self::Deferred)
    }
    #[must_use]
    pub const fn is_hidden(self) -> bool {
        matches!(self, Self::Hidden)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundingPolicy {
    #[default]
    Never,
    Detach,
    SelfManaged,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Write,
    Edit,
    Search,
    Execute,
    Network,
    Subagent,
    Control,
    MetaSearch,
    MetaInvoke,
    Mcp,
    #[default]
    Other,
}
impl ToolKind {
    #[must_use]
    pub const fn is_meta(self) -> bool {
        matches!(self, Self::MetaSearch | Self::MetaInvoke)
    }
}

#[derive(Debug)]
pub struct ToolDescriptor {
    pub name: ToolName,
    pub aliases: SmallVec<[ToolAlias; 2]>,
    pub description: Arc<str>,
    pub source: ToolSource,
    pub exposure: ToolExposure,
    pub kind: ToolKind,
    pub backgrounding: BackgroundingPolicy,
    pub starts_after_response: bool,
    pub timeout: Option<Duration>,
    pub max_result_chars: Option<usize>,
    pub skip_aggregate_budget: bool,
    pub search_hint: Option<Arc<str>>,
    pub strict_schema: bool,
    pub requires_user_interaction: bool,
    pub namespace: Option<Arc<str>>,
    pub namespace_description: Option<Arc<str>>,
}

impl ToolDescriptor {
    #[must_use]
    pub fn core(name: ToolName, description: impl Into<Arc<str>>, kind: ToolKind) -> Self {
        Self {
            name,
            aliases: SmallVec::new(),
            description: description.into(),
            source: ToolSource::Core,
            exposure: ToolExposure::Direct,
            kind,
            backgrounding: BackgroundingPolicy::Never,
            starts_after_response: false,
            timeout: None,
            max_result_chars: None,
            skip_aggregate_budget: false,
            search_hint: None,
            strict_schema: false,
            requires_user_interaction: false,
            namespace: None,
            namespace_description: None,
        }
    }

    #[must_use]
    pub fn deferred(
        name: ToolName,
        description: impl Into<Arc<str>>,
        source: ToolSource,
        kind: ToolKind,
    ) -> Self {
        let mut desc = Self::core(name, description, kind);
        desc.source = source;
        desc.exposure = ToolExposure::Deferred;
        desc
    }
}
