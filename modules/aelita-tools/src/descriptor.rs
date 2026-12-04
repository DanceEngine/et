//! 工具静态元数据描述（构建期冻结，运行期零分配借用）。

use std::sync::Arc;
use std::time::Duration;

use aelita_types::id::{ToolAlias, ToolName};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

/// 工具来源分类（同时决定四段确定性排序的前缀槽位，保 KV Cache 稳定）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolSource {
    /// 系统固定核心工具（排在最前段，禁止被外部工具覆盖）。
    Core,
    /// 低频内置延迟工具。
    BuiltinDeferred,
    /// MCP 服务器工具（命名规范 `mcp__<server>__<tool>`）。
    Mcp { server: Arc<str> },
    /// 插件贡献工具。
    Plugin { plugin_id: Arc<str> },
    /// 宿主运行期注入动态工具。
    Dynamic,
}

impl ToolSource {
    /// 返回四段稳定排序的段优先级（越小越靠前，防止异步外源扰动 Core 前缀）。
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

/// 工具向模型的暴露策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    /// 直接进入顶层 `tools[]`（受首轮 `held_inline_tools` 锁存保护）。
    Direct,
    /// 默认不进入顶层 `tools[]`，进入 Tool Search 索引按需发现。
    Deferred,
    /// 仅注册在表内响应直调/历史回调，不向模型暴露且并发强制独占屏障。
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

/// 工具执行期转后台策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundingPolicy {
    /// 不支持后台化；超时或取消直接中止。
    #[default]
    Never,
    /// 执行器可在超时或外部信号时将其剥离至后台服务。
    Detach,
    /// 工具内部自行管理后台任务句柄（如 Shell PTY / 子 Agent）。
    SelfManaged,
}

/// 工具语义分类。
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

/// 工具静态元数据（公开字段，无冗余 getter/setter）。
#[derive(Debug)]
pub struct ToolDescriptor {
    pub name: ToolName,
    pub aliases: SmallVec<[ToolAlias; 2]>,
    pub description: Arc<str>,
    pub source: ToolSource,
    pub exposure: ToolExposure,
    pub kind: ToolKind,
    pub backgrounding: BackgroundingPolicy,
    /// 须等待模型响应流完全闭合后才可启动（即使 `concurrency_safe == true`）。
    pub starts_after_response: bool,
    /// 工具声明的单次执行超时（None 使用执行器默认值）。
    pub timeout: Option<Duration>,
    /// 单条结果文本字符上限；`Some(usize::MAX)` 表示豁免单条截断。
    pub max_result_chars: Option<usize>,
    /// 是否豁免单 Turn 聚合预算（200K chars）。
    pub skip_aggregate_budget: bool,
    /// Tool Search 检索提示词（权重高于 description）。
    pub search_hint: Option<Arc<str>>,
    /// 是否启用严格 JSON Schema 校验。
    pub strict_schema: bool,
    /// 是否需要人工交互（禁止自动分类器静默放行）。
    pub requires_user_interaction: bool,
    /// 供 Tool Search 归组与 Delta 摘要展示的命名空间名与描述。
    pub namespace: Option<Arc<str>>,
    pub namespace_description: Option<Arc<str>>,
}

impl ToolDescriptor {
    /// 构造最小核心工具描述（默认 `Core`、`Direct`、`BackgroundingPolicy::Never`）。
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

    /// 构造延迟加载工具描述（默认 `Deferred`）。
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
