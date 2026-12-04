//! 工具无关的参数分析扩展契约（默认 `ToolDescriptor` 兜底 + 可插拔 `ToolAnalyzer` 注册表）。

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind, ToolSource};
use aelita_types::basic_types::ToolUse;
use aelita_types::id::ToolName;
use ahash::AHashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::error::ToolPermissionError;
use crate::rule::{PermissionRule, RuleAction, RuleLayer, ToolSelector, ToolSourceKind};

/// 从工具入参提取出的单条标准化待匹配目标（完全工具无关）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTarget {
    /// 目标类别标识（由具体分析器约定，如 `"command"` / `"path"` / `"domain"`）。
    pub kind: Arc<str>,
    /// 已标准化后的待匹配值。
    pub value: Arc<str>,
    /// 可选：该子目标自身的只读判定（用于复合动作逐段识别）。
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

/// 授权提案作用范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantScope {
    /// 精确匹配本次工具与目标。
    Exact,
    /// 边界前缀匹配（如命令前缀或目录前缀）。
    Prefix,
    /// 整个工具放行。
    Tool,
}

/// 工具分析器提出的候选授权项（触发 `Ask` 时经内核红线校验后签发给宿主）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantOffer {
    pub label: Arc<str>,
    pub scope: GrantScope,
    /// 采纳该提案后写入的规则（由服务端持有，客户端只能按下标选用）。
    pub rule: PermissionRule,
    /// 分析器判断是否适合持久化（仍须经内核 `PolicyLock` 与安全红线二次复核）。
    pub suggest_persistable: bool,
}

/// 工具分析器对单次工具调用的结构化分析报告（按 C4 不派生 `Clone`）。
#[derive(Debug, Default)]
pub struct ToolAnalysis {
    /// 参数级只读判定；`None` 时回退到 `ToolDescriptor.kind` 静态判定。
    pub is_read_only: Option<bool>,
    /// 是否属于破坏性操作（强制视为非只读并提高警示权重）。
    pub is_destructive: bool,
    /// 必须人工确认（压过 `Auto` / `Bypass` / 缓存）。
    pub force_human_only: bool,
    /// 工具分析器直接认定的硬拒绝理由（命中时短路为 `Deny`）。
    pub hard_deny_reason: Option<Arc<str>>,
    /// 拆分后的待匹配目标列表（空列表表示仅按整工具维度匹配）。
    pub targets: SmallVec<[MatchTarget; 2]>,
    /// 面向审批卡片与审查器的结构化展示信息。
    pub purpose: Option<Arc<str>>,
    pub reasons: Vec<(Arc<str>, Arc<str>)>,
    pub command_preview: Option<Arc<str>>,
    /// 显式指定的候选授权提案列表；`None` 表示仅在真正触发 `Ask` 冷路径时按需生成默认整工具提案（`Allow` 热路径零分配），
    /// `Some(空)` 表示明确不向用户提供任何“记住授权”选项（遵守 C1）。
    pub grant_offers: Option<SmallVec<[GrantOffer; 2]>>,
}

impl ToolAnalysis {
    /// 结合分析报告与静态 `ToolDescriptor` 计算本次调用的最终只读属性。
    #[must_use]
    pub fn effective_is_read_only(&self, descriptor: Option<&ToolDescriptor>) -> bool {
        if self.is_destructive {
            return false;
        }
        if !self.targets.is_empty() {
            let mut saw_read_only = false;
            let mut all_explicit_read_only = true;
            for target in &self.targets {
                match target.is_read_only {
                    Some(false) => return false,
                    Some(true) => saw_read_only = true,
                    None => all_explicit_read_only = false,
                }
            }
            if saw_read_only && all_explicit_read_only {
                return true;
            }
        }
        match self.is_read_only {
            Some(flag) => flag,
            None => descriptor.is_some_and(is_descriptor_read_only),
        }
    }
}

/// 工具专属语义分析扩展接口（外圈按工具名 / MCP Server / `ToolSourceKind` / `ToolKind` 注册）。
pub trait ToolAnalyzer: Send + Sync {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        descriptor: Option<&ToolDescriptor>,
        services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError>;
}

/// 可插拔分析器注册表（所有表项均为 `Arc<dyn ToolAnalyzer>`，子 Agent 派生仅递增引用计数）。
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

    /// 按“精确工具名 > MCP Server > 来源大类 > ToolKind”定位匹配的分析器（零分配查表）。
    #[must_use]
    pub fn resolve(
        &self,
        tool_name: &str,
        descriptor: Option<&ToolDescriptor>,
    ) -> Option<&dyn ToolAnalyzer> {
        if let Some(analyzer) = self.by_name.get(tool_name) {
            return Some(analyzer.as_ref());
        }
        let desc = descriptor?;
        if let ToolSource::Mcp { server } = &desc.source
            && let Some(analyzer) = self.by_mcp_server.get(server.as_ref())
        {
            return Some(analyzer.as_ref());
        }
        let source_kind = ToolSourceKind::from_tool_source(&desc.source);
        if let Some(analyzer) = self.by_source_kind.get(&source_kind) {
            return Some(analyzer.as_ref());
        }
        self.by_kind.get(&desc.kind).map(Arc::as_ref)
    }

    /// 执行参数分析；未命中任何已注册分析器时回落至默认 `ToolDescriptor` 投影。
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

/// 内置默认兜底投影（未注册外部 `ToolAnalyzer` 时使用；`Allow`/`Deny` 热路径全程零堆分配）。
#[must_use]
pub fn default_analysis(_tool_use: &ToolUse, descriptor: Option<&ToolDescriptor>) -> ToolAnalysis {
    let is_read_only = descriptor.map(is_descriptor_read_only);
    let force_human_only = descriptor.is_some_and(|d| d.requires_user_interaction);

    ToolAnalysis {
        is_read_only,
        is_destructive: false,
        force_human_only,
        hard_deny_reason: None,
        targets: SmallVec::new(),
        purpose: None,
        reasons: Vec::new(),
        command_preview: None,
        grant_offers: None,
    }
}

/// 仅在冷路径触发 `Ask` 且分析器未显式覆盖 `grant_offers` 时按需构造默认整工具授权提案。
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
