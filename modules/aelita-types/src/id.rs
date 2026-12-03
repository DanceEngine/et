//! 全项目统一的强类型标识、时间、序号与容量新类型（基于 `nutype`）。
//!
//! 集中收口 L1–L3 共享的基础强类型，避免裸 `Uuid`、`String`、`Arc<str>` 与整数字段混用：
//! - 标识与时间：对齐 `通用类型定义_2026-11-30.md` §一、`观测事件定义_2026-11-30.md` §3.8。
//! - 序号、轮次、用量与容量：对齐 `PromptQueue细化设计_2026-11-30.md`、`AgentLoop执行状态机细化设计_2026-11-30.md`、
//!   `Session数据实体与控制器细化设计_2026-12-01.md` §1.6。
//! - 领域名称与外部标识：全部要求去空白后非空，并在反序列化边界自动校验。

use std::sync::Arc;

use nutype::nutype;
use url::{ParseError, Url};
use uuid::Uuid;

fn is_non_blank_arc_str(value: &Arc<str>) -> bool {
    !value.trim().is_empty()
}

/// 工具名称（去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct ToolName(Arc<str>);

impl ToolName {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 工具别名（去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct ToolAlias(Arc<str>);

impl ToolAlias {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 工具调用唯一标识（去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct ToolCallId(Arc<str>);

impl ToolCallId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 模型唯一标识（如 `"claude-sonnet-4-5"` / `"gpt-5.4"`，去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct ModelId(Arc<str>);

impl ModelId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 上游服务端点基础 URL（去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct EndpointUrl(Arc<str>);

impl EndpointUrl {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// 解析为强类型 [`Url`]。
    pub fn parse_url(&self) -> Result<Url, ParseError> {
        Url::parse(self.as_str())
    }
}

/// 上游文件对象标识（去空白后非空）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Clone,
        Debug,
        Display,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Serialize,
        Deserialize,
        AsRef
    )
)]
pub struct FileId(Arc<str>);

impl FileId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}




// ============================================================================
// UUID 标识与时间戳
// ============================================================================

/// 会话唯一标识（UUID v7，对齐 `通用类型定义_2026-11-30.md` §一）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    AsRef,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct SessionId(Uuid);

impl SessionId {
    /// 生成按时间有序的新 UUID v7 会话标识。
    #[must_use]
    pub fn now_v7() -> Self {
        Self::new(Uuid::now_v7())
    }
}

/// 本方收到模型响应时记录的唯一标识（UUID v7，对齐 `通用类型定义_2026-11-30.md` §一）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    AsRef,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct ResponseId(Uuid);

impl ResponseId {
    /// 生成按时间有序的新 UUID v7 响应标识。
    #[must_use]
    pub fn now_v7() -> Self {
        Self::new(Uuid::now_v7())
    }
}

/// Prompt 唯一标识（UUID v7，对齐 `通用类型定义_2026-11-30.md` §一）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    AsRef,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct PromptId(Uuid);

impl PromptId {
    /// 生成按时间有序的新 UUID v7 Prompt 标识。
    #[must_use]
    pub fn now_v7() -> Self {
        Self::new(Uuid::now_v7())
    }
}

/// 单次 LLM API 请求的唯一关联标识（UUID v7，对齐 `观测事件定义_2026-11-30.md` §3.8）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    AsRef,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct RequestId(Uuid);

impl RequestId {
    /// 生成按时间有序的新 UUID v7 请求标识。
    #[must_use]
    pub fn now_v7() -> Self {
        Self::new(Uuid::now_v7())
    }
}

/// Agent 间协作消息唯一标识（UUID v7）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    AsRef,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct MessageId(Uuid);

impl MessageId {
    /// 生成按时间有序的新 UUID v7 消息标识。
    #[must_use]
    pub fn now_v7() -> Self {
        Self::new(Uuid::now_v7())
    }
}

/// UTC 毫秒时间戳（对齐 `通用类型定义_2026-11-30.md` §一）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct Timestamp(i64);

// ============================================================================
// 序号、计数、耗时与边界容量
// ============================================================================

/// 单会话内严格单调递增的观测事件序号（对齐 `观测事件定义_2026-11-30.md` §一）。
#[nutype(
    default = 0,
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        From,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct EventSeq(u64);

impl EventSeq {
    /// 返回下一条严格单调序号；整数溢出时返回 `None`。
    #[must_use]
    pub fn checked_next(self) -> Option<Self> {
        self.into_inner().checked_add(1).map(Self::new)
    }
}

/// `PromptQueue` 读端接收队列记录时分配的严格递增到达序号（对齐 `PromptQueue细化设计_2026-11-30.md` §一、§三）。
#[nutype(
    default = 0,
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        From,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ArrivalSeq(u64);

impl ArrivalSeq {
    /// 返回下一条严格递增到达序号；整数溢出时返回 `None`。
    #[must_use]
    pub fn checked_next(self) -> Option<Self> {
        self.into_inner().checked_add(1).map(Self::new)
    }
}

/// 单次运行内的回合序号（对齐 `观测事件定义_2026-11-30.md` §二与 `Hook细化设计_2026-11-30.md` §2.2）。
#[nutype(
    default = 0,
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        From,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct TurnIndex(u32);

/// 上下文占用或估算的 token 数量（对齐 `AgentLoop执行状态机细化设计_2026-11-30.md` §一、§6.2）。
#[nutype(
    default = 0,
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        From,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct TokenCount(u32);

/// 模型上下文窗口容量（token，须大于 0，对齐 `通用类型定义_2026-11-30.md` §6.2）。
#[nutype(
    validate(greater = 0),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ContextWindow(u32);

/// 单次请求最大输出 token 上限（须大于 0，对齐 `通用类型定义_2026-11-30.md` §6.2）。
#[nutype(
    validate(greater = 0),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct MaxOutputTokens(u32);

/// 有界异步通道容量（须大于 0，默认 64，对齐 `Session数据实体与控制器细化设计_2026-12-01.md` §1.6）。
#[nutype(
    default = 64,
    validate(greater = 0),
    derive(
        Debug,
        Clone,
        Copy,
        Default,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ChannelCapacity(usize);

// ============================================================================
// 注册表句柄 ID（纯 u64，零框架依赖）
// ============================================================================

/// 模式注册条目唯一标识（对齐 `Cordis会话子作用域与插件机制细化设计_2026-12-01.md` §4.2）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct ModeRegistrationId(u64);

/// 会话插件注册条目唯一标识（对齐 `Cordis会话子作用域与插件机制细化设计_2026-12-01.md` §4.2）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct SessionPluginRegId(u64);

/// 工具注册条目唯一标识（对齐 `Cordis会话子作用域与插件机制细化设计_2026-12-01.md` §4.2）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct ToolRegistrationId(u64);

/// 钩子注册条目唯一标识（对齐 `Cordis会话子作用域与插件机制细化设计_2026-12-01.md` §4.3）。
#[nutype(derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    From,
    Into,
    Serialize,
    Deserialize
))]
pub struct HookRegistrationId(u64);

// ============================================================================
// 非空强类型领域字符串标识
// ============================================================================

/// 会话运行模式名称（如 `"default"`、`"goal"`、`"team"`，去空白后非空，对齐 `Session数据实体与控制器细化设计_2026-12-01.md` §1.1）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct ModeName(Arc<str>);

impl ModeName {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 钩子稳定名称（用于故障归因与按名移除，去空白后非空，对齐 `Hook细化设计_2026-11-30.md` §2.1）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct HookName(Arc<str>);

impl HookName {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 媒体 MIME 类型（如 `"image/png"`、`"audio/mp3"`，去空白后非空，对齐 `通用类型定义_2026-11-30.md` §4.1）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct MimeType(Arc<str>);

impl MimeType {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 媒体远程 URL（去空白后非空，对齐 `通用类型定义_2026-11-30.md` §4.1）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct MediaUrl(Arc<str>);

impl MediaUrl {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// 解析为强类型 [`Url`]。
    pub fn parse_url(&self) -> Result<Url, ParseError> {
        Url::parse(self.as_str())
    }
}

/// 会话级动态数据的稳定命名空间（去空白后非空，对齐 `Session数据实体与控制器细化设计_2026-12-01.md` §1.5）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct Namespace(Arc<str>);

impl Namespace {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 系统提示词段落归属标签（去空白后非空，对齐 `通用类型定义_2026-11-30.md` §五）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct PromptSegmentSource(Arc<str>);

impl PromptSegmentSource {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 钩子注入标签（去空白后非空，对齐 `Hook细化设计_2026-11-30.md` §2.2 与 `观测事件定义_2026-11-30.md` §二）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct InjectionTag(Arc<str>);

impl InjectionTag {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 转入后台执行的任务标识（去空白后非空，对齐 `Tool细化设计_2026-11-30.md` §二）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct TaskId(Arc<str>);

impl TaskId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 压缩摘要非空正文（去空白后非空，对齐 `Context数据结构细化设计_2026-11-30.md` §六与 `CompactionStrategy与错误分类细化设计_2026-12-01.md` §3.1）。
#[nutype(
    validate(predicate = is_non_blank_arc_str),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct CompactionSummaryText(Arc<str>);

impl CompactionSummaryText {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 厂商返回的原始消息 ID（如 `msg_...` / `resp_...`，自动修剪并校验非空，对齐 `Context数据结构细化设计_2026-11-30.md` §三）。
#[nutype(
    sanitize(trim),
    validate(not_empty),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct ProviderMessageId(String);

impl ProviderMessageId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// 模型指纹标识（自动修剪并校验非空，对齐 `Context数据结构细化设计_2026-11-30.md` §三）。
#[nutype(
    sanitize(trim),
    validate(not_empty),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct ModelFingerprint(String);

impl ModelFingerprint {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// Anthropic Messages 返回的容器 ID（用于 `pause_turn` 续传复用，自动修剪并校验非空，对齐 `Context数据结构细化设计_2026-11-30.md` §3.1）。
#[nutype(
    sanitize(trim),
    validate(not_empty),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        PartialOrd,
        Ord,
        Hash,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct ContainerId(String);

impl ContainerId {
    /// 返回底层字符串切片视图。
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}
