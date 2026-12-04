# Aelita Permission 架构与细化设计

- **状态**：设计已收敛（待实现）
- **日期**：2026-12-05
- **上层概念模型**：[AgentCore抽象概念模型_2026-11-29.md](AgentCore抽象概念模型_2026-11-29.md)（实体 13 `ToolPermission`）
- **三家调研基线**：[ClaudeCode_Permission机制分析.md](ClaudeCode_Permission机制分析.md)、[GrokBuild_Permission机制分析.md](GrokBuild_Permission机制分析.md)、[Codex_Permission机制分析.md](Codex_Permission机制分析.md)
- **落地范围**：仅限 `modules/aelita-permission` 单个 crate（**不改动** `aelita-types`、`aelita-events`、`aelita-tools`、`aelita-tool-executor`、`aelita-agent-loop` 等任何其他 crate）

---

## 一、边界定位与三家取舍矩阵

### 1.1 内外圈职责边界

`aelita-permission` 是**纯通用、单所有权、零锁**的工具权限裁决内核，与具体工具语义、操作系统沙箱、磁盘 I/O 及 UI 渲染彻底解耦：

| 归属 | 职责范围 | 硬约束 |
| :--- | :--- | :--- |
| **内圈 `aelita-permission`** | 6 模式状态与策略锁（`PolicyLock`）、4 级来源分层规则引擎（`Deny > Ask > Allow`）、四态偏序决策格（`Allow < Ask < HumanOnly < Deny`）、复合目标木桶折叠、可插拔 `ToolAnalyzer` 注册调度、`PermissionPrompt` 与提案白名单防伪造、`PermissionRequest` 通道原语、`AutoReviewer` 契约 + 防注入上下文投影 + 拒绝熔断器、`PermissionStore` 持久化契约、子 Agent 单调收紧派生（`fork_for_subagent`）、`ToolFilterPolicy` 整工具裁剪导出 | **零具体工具硬编码**（不含 Shell/文件/网络/MCP/Plan/OS 沙箱逻辑）；<br>**零磁盘 I/O**（不读写文件、不操作 SQLite）；<br>**零锁、零后台 Actor 任务**（纯单所有权 `&mut` 状态，禁用 `Mutex`/`RwLock`/`DashMap`）；<br>**默认零网络依赖**（`aelita-sampler` 隔离在可选 feature `llm-reviewer`）；<br>**不改写 `SystemPrompt`**（保护 KV Cache） |
| **外圈扩展（Trait 注入）** | ① **具体工具分析器**（实现 `ToolAnalyzer`，解析 Shell AST / 文件路径 / URL / 补丁预览，拆分复合子目标，给出只读/破坏性与授权提案）；<br>② **持久化存储**（实现 `PermissionStore`，承接 TOML/SQLite/MDM 读写与落盘并发控制）；<br>③ **审批交互宿主**（消费 `PermissionRequestSender`，渲染 TUI/GUI/ACP/SDK 审批卡片并通过 `oneshot` 回传 `PermissionAnswer`）；<br>④ **自定义自动审查器**（实现 `AutoReviewer` 或启用内置 `llm-reviewer` feature） | 所有外圈故障通过强类型错误原样上报内核，严格遵守 Fail-Closed 与错误链保留 |

### 1.2 依赖拓扑（只读复用现有 crate）

```text
aelita-types ◀── aelita-events ◀── aelita-tools (只读复用 ToolDescriptor / ToolKind / ToolSource / ToolFilterPolicy / ServiceMap)
     ▲                 ▲                 ▲
     └─────────────────┼─────────────────┘
                       │
              aelita-permission
                       │
                       └── [optional feature = "llm-reviewer"] ──▶ aelita-sampler, aelita-protocol-serialization
```

- `aelita-permission` 与 `aelita-tool-executor`、`aelita-agent-loop` **互相零依赖**；不要求修改任何既有 crate。
- `Cargo.toml` 依赖全部复用根 `Cargo.toml` 已声明的 workspace 依赖：`aelita-types`、`aelita-events`、`aelita-tools`、`ahash`、`blake3`、`futures`、`serde`、`serde_json`、`smallvec`、`thiserror`、`tokio`（仅 `sync`）、`tokio-util`、`tracing`；可选依赖 `aelita-sampler`、`aelita-protocol-serialization`、`bytes` 仅在 `feature = "llm-reviewer"` 下启用。

### 1.3 三家机制融合取舍矩阵

| 能力维度 | Claude Code | Grok Build | OpenAI Codex | Aelita 选型 |
| :--- | :--- | :--- | :--- | :--- |
| **决策格与默认行为** | `deny > ask > allow` + 不可绕过特征 | 顺序无关 `Deny > Ask > Allow` + CWE-1188 默认 `Deny` | 四态偏序 `Allow < Prompt < PromptUser < Forbidden` | 四态全序 `Allow < Ask < HumanOnly < Deny` + 默认 `Deny`；复合目标逐条裁决后 `.max()` 木桶折叠 |
| **权限模式与锁定** | 6 模式 + 严格度窄化（`acceptEdits ⊄ auto`） | 外部切模式不碰 `SystemPrompt` + `yolo_pin` | 托管 `ConfigRequirements` 约束 | 6 内置模式（`Default` / `AcceptEdits` / `ReadOnly` / `DontAsk` / `Auto` / `Bypass`）+ 不可降级 `PolicyLock` |
| **规则分层与匹配** | `Tool(pattern)` + 线性匹配 + 整工具 `Deny` 前置裁剪 | 编译期只读快照 + 禁宽规则回落 | 前缀词边界规则 + 指纹校验 | 4 级来源分层（`Managed > Project > User > Session`）+ 精确/边界前缀/通配匹配（零正则 ReDoS）+ `blake3` 策略指纹 + 导出 `ToolFilterPolicy` |
| **工具专属语义** | 散落在工具 `checkPermissions` 内 | `AccessKind` 枚举硬编码 | 各 `ToolRuntime` 各自审批 | **默认 `ToolDescriptor` 兜底 + 可插拔 `ToolAnalyzer` Trait**（零具体工具硬编码） |
| **流式审批机制** | 6 表面原子竞态 | 单循环串行弹窗 | `available_decisions` 白名单 | 沿用 `will` 流式机制：单步 `request_tool_call` 返回纯 `AdmissionDecision`；`Ask` 经 `PermissionRequestSender`（`mpsc` + `oneshot`）立即发出并由调用方 `JoinSet` 收束，`record_answer` 顺序回写 |
| **并发与状态所有权** | 单线程 JS 闭包 | 单线程 Actor | `RwLock` 共享表 | **纯单所有权 `&mut` 状态**（零锁、零 Actor、零后台任务）；Turn 内顺序裁决与回写，Turn 边界切模式/换规则 |
| **AI 自动审批** | Auto Mode 分类器 + 连拒/总拒熔断 | 可信词表 + 上下文脱敏 + 3 连/20 总熔断 | Guardian 隔离上下文 + Fail-Closed | 核心仅含 Trait + 防注入投影 + 3 连/20 总熔断 + Fail-Closed 退回人工；`llm-reviewer` 可选 feature 提供 `aelita-sampler` 默认实现 |
| **子 Agent 权限** | 窄化继承 + 可选冒泡 + 拒绝不杀父 | 派生快照 + 禁止越权 | 恢复时与父策略取交集 | 按预定义 `SubagentPermissionSpec`（工具白/黑名单 + 预期模式 + 交互策略）与父级单调收紧派生独立快照；默认 `DontAsk`，可选 `BubbleAsk` 且局部 `AllowSession` 不回写父会话 |

---

## 二、流式裁决与审批交互机制

沿用 `will` 的流式调度语义，`aelita-permission` 自身不持有 UI 通道也不阻塞等待用户点击，只负责**单步裁决**与**答复结算**；流式收发与 `JoinSet` 等待由外层 `AgentLoop` 编排：

```mermaid
flowchart TD
    STREAM["外层流式接收 ToolUse"] --> HOOK["PreToolUse Hook\n(Block 直接拒 / Rewrite 改写执行副本)"]
    HOOK -- "Proceed / Rewrite" --> CALL["permission.request_tool_call(&mut self, req).await"]

    CALL -- "Allow" --> EXEC_NOW["立即派发执行器\n(并发安全流式预跑 / 非并发入串行队列)"]
    CALL -- "Deny { why, ends_turn }" --> REC_DENY["直接记录拒绝\n不进入执行器; ends_turn=true 则终止本轮剩余调用"]
    CALL -- "Failed { source }" --> ABORT["原样上抛 ToolPermissionError\n中止本轮 (外层抢救已派发工具保 1:1 配对)"]
    CALL -- "Ask { prompt }" --> SEND_ASK["外层立即经 PermissionRequestSender 发送 PermissionRequest\n(携带 oneshot::Sender) 并挂入 JoinSet"]

    SEND_ASK --> DRAIN["流闭合后顺序排空 JoinSet 收束 PermissionAnswer"]
    DRAIN --> SETTLE["permission.record_answer(&mut self, &pending, answer).await"]
    SETTLE -- "AllowOnce / AllowSession / AllowAlways" --> EXEC_LATER["派发执行器执行\n(AllowSession 已写内存; AllowAlways 已落盘再写内存)"]
    SETTLE -- "Deny / Cancel" --> REC_DENY2["记录用户拒绝或取消\n(ends_turn=true 终止剩余未执行工具)"]
    SETTLE -- "Err(ToolPermissionError)" --> ABORT
```

**关键机制约束**：
1. **流式即时响应**：`Allow` 工具在流未结束时即可预跑；`Ask` 请求在流式阶段即可经 `PermissionRequestSender` 推送到 UI 队列，减少流尾空等；
2. **严格单所有权顺序写**：`request_tool_call(&mut self, ...)` 在流式循环中顺序 `.await`，`record_answer(&mut self, ...)` 在流闭合排空 `JoinSet` 时顺序 `.await`，不存在多写并发，无需任何锁或后台 Actor；
3. **故障不伪装（C2）**：`PermissionStore` 或 `ToolAnalyzer` 的技术故障返回 `AdmissionDecision::Failed { source }`，绝不降级成 `Deny` 欺骗模型，也绝不放行。

---

## 三、Crate 模块划分与核心契约

### 3.1 模块布局（`modules/aelita-permission/src/`）

| 模块 | 职责 |
| :--- | :--- |
| `lib.rs` | 公共门面重导出、`ToolPermission` trait、`AdmissionDecision`、`PermissionRequest` / `PermissionRequestSender`、`PermissionPrompt`、`PermissionAnswer` |
| `error.rs` | `ToolPermissionError`、`RuleCompileError`、`StoreError`、`AutoReviewError`（全部 `#[derive(Debug, thiserror::Error)]`） |
| `mode.rs` | `PermissionMode`（6 模式）、`PolicyLock`、模式严格度偏序与 `narrow_mode` 单调收紧函数 |
| `rule.rs` | `RuleLayer`（4 级来源）、`RuleAction`（`Allow` / `Ask` / `HumanOnly` / `Deny`）、`ToolSelector`、`TargetMatcher`、`PermissionRule`、`CompiledPolicy`、`blake3` 策略指纹与 `export_tool_filter` |
| `analyzer.rs` | `ToolAnalyzer` trait、`ToolAnalysis`、`MatchTarget`、`GrantOffer`、`AnalyzerRegistry` 与默认 `ToolDescriptor` 兜底投影 |
| `store.rs` | `PermissionStore` 异步 trait、`PersistedGrant`、落盘红线守卫（禁 `Bypass` 持久化、禁越界通配、尊重 `PolicyLock`） |
| `review.rs` | `AutoReviewer` 异步 trait、`ReviewRequest`、`ApprovalAssessment`、`RiskLevel`、`UserAuthorization`、`ReviewOutcome`、`AutoReviewBreaker` 熔断状态机、防注入上下文投影（`project_review_context`） |
| `llm_reviewer.rs` | （`#[cfg(feature = "llm-reviewer")]`）基于 `aelita-sampler` + `aelita-protocol-serialization` 的内置通用 LLM 审查器实现 |
| `subagent.rs` | `SubagentPermissionSpec`、`SubagentInteraction`、`fork_for_subagent` 单调收紧派生逻辑 |
| `engine.rs` | `PermissionEngine` 单所有权实现（完整裁决管线、`record_answer` 写回与防伪造校验、事实性拒绝文案截断 `MAX_DENIAL_MESSAGE_BYTES`、`Event` 观测发射） |

### 3.2 核心对外契约（`lib.rs`）

延续 [lib.rs](file:///G:/BACK/code/agent/aelita/modules/aelita-permission/src/lib.rs) 既有命名，对齐 [event.rs](file:///G:/BACK/code/agent/aelita/modules/aelita-events/src/event.rs#L184-L207) 事件口径与单所有权 `&mut self` 模型；数据载体采用公开字段，不写冗余 getter/setter。

```rust
use std::future::Future;
use std::sync::Arc;

use aelita_events::{Observation, PermissionActor};
use aelita_tools::{ServiceMap, ToolDescriptor};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::Context;
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// 面向模型的事实性拒绝消息最大字节数（UTF-8 字符边界安全截断，H4）。
pub const MAX_DENIAL_MESSAGE_BYTES: usize = 1_024;

/// 单次工具权限裁决请求（零深拷贝只读借用）。
pub struct PermissionCheckRequest<'a> {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_use: &'a ToolUse,
    /// 注册表中对应的工具元数据；动态/未注册工具可为 None。
    pub descriptor: Option<&'a ToolDescriptor>,
    /// 只读会话上下文（供 AutoReviewer 在隔离投影下核对用户真实意图）。
    pub context: &'a Context,
    /// 只读外圈服务容器（供 ToolAnalyzer 读取工作目录等运行期信息）。
    pub services: &'a ServiceMap,
    /// PreToolUse Hook 透传的强制人工确认理由；Some 时压过 Bypass / Auto / Allow 规则。
    pub hook_ask: Option<&'a str>,
    /// 本轮取消令牌（用于中止进行中的 AutoReviewer 或外部存储查询）。
    pub cancel: &'a CancellationToken,
}

/// 权限裁决结果。
#[derive(Debug)]
pub enum AdmissionDecision {
    Allow {
        actor: PermissionActor,
    },
    Ask {
        /// 服务端签发的审批令牌（用于 record_answer 校验提案防伪造）。
        pending: PendingAsk,
        /// 装箱隔离冷路径大结构体，避免 `Allow` 热路径承担多余栈空间。
        prompt: Box<PermissionPrompt>,
    },
    Deny {
        why: String,
        /// true 表示强制终止当前 Turn，不再继续执行本轮后续工具。
        ends_turn: bool,
    },
    /// 权限存储/策略服务/分析器技术故障；原始错误必须向上传播，禁止退化为 Deny。
    Failed {
        source: ToolPermissionError,
    },
}

/// 服务端签发的待审批凭据（绑定本次调用与合法授权提案列表）。
#[derive(Debug, Clone)]
pub struct PendingAsk {
    pub turn: TurnIndex,
    pub ordinal: u32,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub grant_offers: SmallVec<[GrantOffer; 2]>,
}

/// 审批弹窗结构化载荷（兼容既有 PermissionPrompt 字段布局）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPrompt {
    pub title: String,
    /// 三分区（purpose / reasons / command）的扁平文本投影，供纯文本渲染面与日志直接消费。
    pub detail: String,
    /// ① 调用目的（由工具参数或分析器提取）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// ② 各层判定依据（层标题, 层说明），含可选 AI 审查风险说明。
    #[serde(default)]
    pub reasons: Vec<(String, String)>,
    /// ③ 原始命令 / 补丁预览原文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// ④ 服务端签发的合法可记忆授权选项（客户端只能按下标选用，不可伪造）。
    #[serde(default)]
    pub grant_offers: Vec<GrantOfferView>,
}

/// 面向渲染面的只读授权提案视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantOfferView {
    pub index: usize,
    pub label: String,
    pub scope: GrantScope,
    /// 该提案是否允许持久化（AllowAlways）；受策略锁与安全红线约束。
    pub persistable: bool,
}

/// 独立权限请求通道消息（不可克隆、一对一 oneshot 应答，与 Observation 事件流分离）。
#[derive(Debug)]
pub struct PermissionRequest {
    pub turn: TurnIndex,
    pub tool_call_id: ToolCallId,
    pub tool_name: ToolName,
    pub ordinal: u32,
    pub prompt: PermissionPrompt,
    pub respond_to: oneshot::Sender<PermissionAnswer>,
}

pub type PermissionRequestSender = mpsc::Sender<PermissionRequest>;
pub type PermissionRequestReceiver = mpsc::Receiver<PermissionRequest>;

/// 宿主对人工审批请求的一次性答复（与 `aelita-events::PermissionDecision` 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    /// 仅放行本次调用。
    AllowOnce,
    /// 本会话内记住授权；`offer_index` 为 `PermissionPrompt.grant_offers` 中的合法下标。
    AllowSession {
        offer_index: Option<usize>,
    },
    /// 持久化记住授权（需先经 PermissionStore 落盘成功）；`offer_index` 必须指向 `persistable == true` 的提案。
    AllowAlways {
        offer_index: usize,
    },
    /// 用户拒绝本次调用。
    Deny {
        feedback: Option<String>,
        ends_turn: bool,
    },
    /// 请求被取消或应答通道提前关闭。
    Cancel,
}

/// `record_answer` 结算后的终态结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerResolution {
    Allowed,
    Denied {
        why: String,
        ends_turn: bool,
    },
    Cancelled {
        why: String,
    },
}

/// 权限内核核心 Trait（单所有权 `&mut self`，零锁）。
pub trait ToolPermission {
    fn request_tool_call(
        &mut self,
        req: PermissionCheckRequest<'_>,
    ) -> impl Future<Output = AdmissionDecision> + Send;

    fn record_answer(
        &mut self,
        pending: PendingAsk,
        answer: PermissionAnswer,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<AnswerResolution, ToolPermissionError>> + Send;
}
```

### 3.3 错误体系（`error.rs`，遵守 C2 / C5）

```rust
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolPermissionError {
    #[error("permission store query failed: {0}")]
    StoreQuery(#[source] StoreError),
    #[error("permission store write failed: {0}")]
    StoreWrite(#[source] StoreError),
    #[error("tool analyzer `{tool_name}` failed: {message}")]
    AnalyzerFailed {
        tool_name: String,
        message: String,
    },
    #[error("invalid grant offer index {index} (available: {available})")]
    InvalidGrantOffer {
        index: usize,
        available: usize,
    },
    #[error("grant offer {index} is not persistable under current policy")]
    GrantNotPersistable {
        index: usize,
    },
    #[error("permission policy locked: {reason}")]
    PolicyLocked {
        reason: String,
    },
    #[error("permission rule compilation failed: {0}")]
    RuleCompile(#[from] RuleCompileError),
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store unavailable: {0}")]
    Unavailable(String),
    #[error("store data corrupted: {0}")]
    Corrupted(String),
    #[error("store io failed: {0}")]
    Io(String),
    #[error("store operation cancelled")]
    Cancelled,
}

#[derive(Debug, Error)]
pub enum RuleCompileError {
    #[error("invalid glob pattern `{pattern}`: {detail}")]
    InvalidGlob {
        pattern: Arc<str>,
        detail: Arc<str>,
    },
    #[error("empty matcher in rule")]
    EmptyMatcher,
}

#[derive(Debug, Error)]
pub enum AutoReviewError {
    #[error("auto review timed out")]
    TimedOut,
    #[error("auto review cancelled")]
    Cancelled,
    #[error("auto review transport failed: {0}")]
    Transport(String),
    #[error("auto review output invalid: {0}")]
    InvalidOutput(String),
}
```

---

## 四、权限模式、策略锁与 4 级规则引擎

### 4.1 6 种内置模式与 `PolicyLock`（`mode.rs`）

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 常规模式：只读类（可配置）放行，非只读未命中 Allow 规则时 Ask。
    #[default]
    Default,
    /// 自动放行编辑类（ToolKind::Edit | ToolKind::Write），其余同 Default。
    AcceptEdits,
    /// 只读规划模式：仅允许只读操作，其余全部 Deny。
    ReadOnly,
    /// 无头模式：不弹窗，未命中显式 Allow 的操作一律 Deny。
    DontAsk,
    /// 自动审批模式：未命中显式规则的非只读调用交由 AutoReviewer 判定，失败或熔断退回 Ask。
    Auto,
    /// 跳过人工审批默认放行；仍受 Managed 层 Deny、HumanOnly 与 PolicyLock 约束。
    Bypass,
}

/// 不可降级策略锁（通常来自管理员/宿主启动配置，子 Agent 无条件继承）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLock {
    pub forbid_bypass: bool,
    pub forbid_auto: bool,
    /// 限制允许切换的最宽松模式上界（例如锁定最高只允许 Default 或 ReadOnly）。
    pub max_mode: Option<PermissionMode>,
    /// 禁止通过 AllowAlways 写入持久化存储。
    pub forbid_persistence: bool,
}
```

**模式偏序与单调收紧语义**：
- 严格度从严到宽：`ReadOnly` / `DontAsk` < `Default` < `AcceptEdits` ≈ `Auto` < `Bypass`；
- **关键非包含关系（采纳 Claude Code）**：`AcceptEdits` 与 `Auto` 互不包含（`AcceptEdits` 不经审查直接放行编辑但不自动放行其他高危工具；`Auto` 靠 AI 审查放行非编辑操作但不无条件豁免编辑）。二者取交集收紧为 `Default`；
- `ReadOnly` 与 `DontAsk` 取交集收紧为 `ReadOnly`（既不弹窗又禁写）；
- 任何 `set_mode(&mut self, next)` 若违反 `PolicyLock` 返回 `Err(ToolPermissionError::PolicyLocked { .. })`，保持原模式不变。

### 4.2 四态决策格与 4 级来源规则引擎（`rule.rs`）

```rust
/// 四态全序决策格（默认最严 Deny，防 CWE-1188 默认放行漏洞）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow = 0,
    Ask = 1,
    /// 必须人工确认：压过 AutoReviewer、Bypass 与会话缓存。
    HumanOnly = 2,
    #[default]
    Deny = 3,
}

/// 4 级规则来源层级（数值越小优先级越高）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleLayer {
    /// 强制策略层：其 Deny / HumanOnly 永不可被低层或 Bypass 绕过。
    Managed = 0,
    /// 项目配置层。
    Project = 1,
    /// 用户全局配置层（含 AllowAlways 持久化规则）。
    User = 2,
    /// 当前会话内存临时授权层（AllowSession）。
    Session = 3,
}

/// 工具维度选择器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolSelector {
    Any,
    Exact { name: ToolName },
    /// 如 `mcp__github__*`（预编译为 `u128` 位图 Thompson NFA，零堆分配、零正则回溯）。
    Glob { pattern: Arc<str> },
    Kind { kind: ToolKind },
    McpServer { server: Arc<str> },
    SourceKind { source: ToolSourceKind },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSourceKind {
    Core,
    BuiltinDeferred,
    Mcp,
    Plugin,
    Dynamic,
}

/// 参数目标维度匹配器（作用于 ToolAnalyzer 产出的 MatchTarget，不绑定具体工具）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetMatcher {
    /// 目标类别可选过滤（如 "command" / "path" / "domain"；None 表示不限类别）。
    Exact {
        kind: Option<Arc<str>>,
        value: String,
    },
    /// 边界安全前缀匹配：仅在结尾、空白符、`/` 或 `\` 处断界（防 `git` 误匹配 `gitk`、`/app` 误匹配 `/app2`）。
    BoundaryPrefix {
        kind: Option<Arc<str>>,
        prefix: String,
    },
    /// glob 通配匹配（编译期预编译为 `u128` 位图 Thompson NFA，跨平台 0 堆分配、线性时间无 ReDoS）。
    Glob {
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
    /// None 表示整工具生效；Some 表示仅当提取出的目标命中该匹配器时生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<TargetMatcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
```

**编译期优化与裁决不变量（`CompiledPolicy`）**：
1. **一次性预编译 + `blake3` 策略指纹**：
   - 将所有 `Glob` 规则预编译为 `u128` 寄存器位图 Thompson NFA，跨平台（含 Windows）运行期 0 堆分配、严格 `O(N)` 无回溯 ReDoS；
   - 按 `ToolName` 精确名与通配/按类规则分桶索引，常规热路径 `O(1)` 定位候选桶；
   - 计算全量静态规则（`Managed` + `Project` + `User`）+ `PolicyLock` 的确定性 `blake3::Hash`，便于外圈审计与变更检测。
2. **规则折叠语义（单目标 vs 复合目标）**：
   - 对单条目标，收集全部命中规则，按 **`Deny > HumanOnly > Ask > Allow`** 取最严（即 `RuleAction::max`）；
   - **例外（来源层级压制）**：`Managed` 层的 `Deny` / `HumanOnly` 永不可被覆盖；低层（如 `Session` / `User`）的 `Allow` 永不能覆盖高层的 `Deny` / `Ask` / `HumanOnly`；
   - **复合目标木桶原则**：若 `ToolAnalyzer` 拆出 `N` 条子目标（如复合命令或一次改多个路径），逐条目标独立裁决，最终结果取所有子目标的 `.max()`——任意子目标 `Deny` 则整体 `Deny`，否则任意子目标 `HumanOnly` 则整体 `HumanOnly`，否则任意子目标 `Ask` 则整体 `Ask`，全部 `Allow` 才 `Allow`；
   - **整工具前置裁剪**：`CompiledPolicy::export_tool_filter(&self, subagent_allowlist: Option<&AHashSet<Arc<str>>>, extra_denylist: &AHashSet<Arc<str>>) -> ToolFilterPolicy` 直接导出 `aelita_tools::ToolFilterPolicy`：所有 `target.is_none()` 且 `action == RuleAction::Deny` 且 `ToolSelector::Exact` 的规则自动填入 `denylist`，配合子 Agent 白名单在模型发包前即剔除不可用工具，节省 Schema Token。

---

## 五、工具无关的参数分析扩展（`analyzer.rs`）

`aelita-permission` 不含任何具体工具实现，通过“默认 `ToolDescriptor` 兜底 + 可插拔 `ToolAnalyzer` 注册表”获取参数级语义：

```rust
/// 从工具入参提取出的单条标准化待匹配目标（完全工具无关）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTarget {
    /// 目标类别标识（由工具分析器自定义约定，如 "command" / "path" / "domain" / "mcp_tool"）。
    pub kind: Arc<str>,
    /// 已由工具分析器标准化后的匹配值（如规范路径、拆解后的单条子命令、小写域名）。
    pub value: String,
    /// 可选：该子目标独立具备的只读判定（用于复合命令中逐段判断）。
    pub is_read_only: Option<bool>,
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

/// 工具分析器提出的候选授权项（若触发 Ask，经内核红线校验后签发给客户端）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantOffer {
    pub label: String,
    pub scope: GrantScope,
    /// 采纳该提案后生成的实际规则（由服务端直接持有，客户端无法篡改）。
    pub rule: PermissionRule,
    /// 分析器自身判断是否适合持久化（仍须通过内核 PolicyLock 与安全红线二次校验）。
    pub suggest_persistable: bool,
}

/// 工具分析器对单次调用的结构化分析报告。
#[derive(Debug, Default, Clone)]
pub struct ToolAnalysis {
    /// 参数级只读判定；None 时回退到 ToolDescriptor.kind 静态判定（Read / Search / MetaSearch）。
    pub is_read_only: Option<bool>,
    /// 是否属于破坏性操作（用于提高展示警示与审查权重）。
    pub is_destructive: bool,
    /// 必须人工确认（如语法无法解析、触碰敏感凭据路径、高危标志）；压过 Auto / Bypass。
    pub force_human_only: bool,
    /// 若工具分析器本身判定必须硬拒（例如越权绝对红线），可直接给出硬拒理由。
    pub hard_deny_reason: Option<String>,
    /// 提取出的待匹配目标列表（空列表表示仅按整工具维度匹配）。
    pub targets: SmallVec<[MatchTarget; 2]>,
    /// 面向审批卡片与审查器的结构化展示信息。
    pub purpose: Option<String>,
    pub reasons: Vec<(String, String)>,
    pub command_preview: Option<String>,
    pub grant_offers: SmallVec<[GrantOffer; 2]>,
}

/// 工具专属语义分析扩展接口（外圈按工具名 / ToolSource / ToolKind 注册）。
pub trait ToolAnalyzer: Send + Sync {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        descriptor: Option<&ToolDescriptor>,
        services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError>;
}
```

**注册匹配顺序（`AnalyzerRegistry`）**：
1. 精确 `ToolName` 匹配（最高优先级，例如 `bash` / `edit_file` / `web_fetch`）；
2. 按 `ToolSource` 匹配（例如为某个 MCP Server 挂载统一分析器）；
3. 按 `ToolKind` 匹配（例如所有 `ToolKind::Network` 或 `ToolKind::Mcp` 共用分析器）；
4. **内置默认兜底**：未命中任何外部 `ToolAnalyzer` 时，内核零分配构造默认 `ToolAnalysis`：
   - `is_read_only = descriptor.map(|d| matches!(d.kind, ToolKind::Read | ToolKind::Search | ToolKind::MetaSearch))`；
   - `force_human_only = descriptor.is_some_and(|d| d.requires_user_interaction)`；
   - `grant_offers` 自动提供 1 条工具级 `GrantScope::Tool` 提案（仅在非 `requires_user_interaction` 且非 `PolicyLock.forbid_persistence` 时标记 `persistable`）。

---

## 六、完整单次裁决管线与状态机（`engine.rs`）

### 6.1 单步裁决管线（9 步确定性顺序）

每次 `PermissionEngine::request_tool_call(&mut self, req)` 严格按以下顺序执行：

| 步骤 | 处理内容 | 短路结果 |
| :--- | :--- | :--- |
| **1. 子 Agent 工具白/黑名单闸门** | 若当前实例带子 Agent `allowed_tools` / `disallowed_tools`，先校验 `req.tool_use.name` | 不在白名单或在黑名单 → `Deny { ends_turn: false }`（不可被任何 `Allow` / `Bypass` 覆盖） |
| **2. 运行 `ToolAnalyzer`（或默认兜底）** | 解析参数、拆分子目标、判定 `is_read_only` / `force_human_only` / `hard_deny_reason`、生成预览与候选提案 | 分析器返回 `Err` → `Failed { source }`；`hard_deny_reason = Some` → `Deny` |
| **3. 强制策略层（`Managed`）检查** | 对所有子目标检查 `Managed` 层规则并木桶折叠 | 命中 `Managed` `Deny` → `Deny`；命中 `Managed` `HumanOnly` → 标记 `locked_human_only = true` |
| **4. 全层规则匹配（`Project` / `User` / `Session` + 外部 `PermissionStore` 持久规则）** | 汇总全部命中规则并逐目标木桶折叠出 `rule_action: Option<RuleAction>` | 任意存储查询失败 → `Failed { source }`；命中 `Deny` → `Deny` |
| **5. 不可绕过人工门汇总** | 计算 `must_ask_human = locked_human_only || req.hook_ask.is_some() || analysis.force_human_only || descriptor.requires_user_interaction || rule_action == Some(RuleAction::HumanOnly)` | 若 `must_ask_human == true`：<br>• `ReadOnly` / `DontAsk` → `Deny`（无交互模式下无法完成人工确认）；<br>• 其余模式（**含 `Bypass` 与 `Auto`**）→ 直接跳第 9 步签发 `Ask` |
| **6. 显式 `Ask` / `Allow` 规则落点** | 若第 4 步命中 `Ask` → 记为需询问（若 `DontAsk`/`ReadOnly` 则转 `Deny`，否则跳第 9 步签发 `Ask`）；<br>若全部子目标命中显式 `Allow` → 直接放行 | 全部目标显式 `Allow` → `Allow { actor: PermissionActor::Policy }` |
| **7. 模式默认策略判定** | 未命中显式规则时，按当前 `PermissionMode` 判定：<br>• `Bypass` → `Allow { actor: Policy }`<br>• `ReadOnly` → `is_read_only == true` 则 `Allow`，否则 `Deny`<br>• `DontAsk` → `is_read_only == true && config.auto_allow_read_only` 则 `Allow`，否则 `Deny`<br>• `Default` → `is_read_only == true && config.auto_allow_read_only` 则 `Allow`，否则进入第 9 步 `Ask`<br>• `AcceptEdits` → `is_read_only` 或 `ToolKind::Edit \| Write` 则 `Allow`，否则进入第 9 步 `Ask`<br>• `Auto` → `is_read_only` 则 `Allow`，否则进入第 8 步 AI 自动审查 | 命中放行/拒绝条件即直接返回 |
| **8. `Auto` 模式自动审查 + 熔断** | 检查 `AutoReviewBreaker` 是否已熔断或未配置 `AutoReviewer`（已熔断/未配置 → 退回第 9 步 `Ask`）；否则投影防注入上下文调用 `reviewer.review(...)` | • `ReviewOutcome::Allow` → 重置连拒计数，返回 `Allow { actor: Reviewer }`<br>• `ReviewOutcome::ManualReview` → 递增连拒/总拒计数（达阈值触发熔断），将审查理由追加进 `reasons`，退回第 9 步 `Ask`<br>• `Err(AutoReviewError)` → **Fail-Closed**（不计入模型拒绝次数），将技术故障说明记入观测日志与 `reasons`，退回第 9 步 `Ask` |
| **9. 签发 `PendingAsk` 与 `PermissionPrompt`** | 经落盘红线校验过滤每条 `GrantOffer` 的 `persistable` 标记，构造 `PendingAsk` 与三分区 `PermissionPrompt`（同时生成 `detail` 扁平投影） | 返回 `AdmissionDecision::Ask { pending, prompt }` |

### 6.2 `record_answer` 结算与防伪造 / 写盘顺序

收到宿主回传的 `PermissionAnswer` 后，`PermissionEngine::record_answer(&mut self, pending, answer, cancel)` 按以下严格次序结算：

1. **`AllowOnce`**：发射 `Event::ToolPermissionDecided { actor: User, decision: AllowOnce }` → 返回 `Ok(AnswerResolution::Allowed)`。
2. **`AllowSession { offer_index }`**：
   - 若 `offer_index == Some(idx)`：校验 `idx < pending.grant_offers.len()`（越界返回 `Err(ToolPermissionError::InvalidGrantOffer)`），取服务端签发的 `offer.rule` 覆写 `layer = RuleLayer::Session` 并追加至会话规则表；
   - 发射 `Event::ToolPermissionDecided { actor: User, decision: AllowSession }` → 返回 `Ok(AnswerResolution::Allowed)`。
3. **`AllowAlways { offer_index }`**：
   - 校验 `offer_index` 合法且该提案在内核红线复核后仍满足 `persistable == true`（且 `!policy_lock.forbid_persistence`、`mode != PermissionMode::Bypass`）；不合法返回 `Err(ToolPermissionError::GrantNotPersistable)`；
   - **先写盘、后更新内存**：调用 `store.save_grant(&persisted, cancel).await`；若存储返回 `Err(e)`，**不修改内存规则表**，原样返回 `Err(ToolPermissionError::StoreWrite(e))`；
   - 落盘成功后将规则加入内存 `RuleLayer::User` 规则表，发射 `Event::ToolPermissionDecided { actor: User, decision: AllowAlways }` → 返回 `Ok(AnswerResolution::Allowed)`。
4. **`Deny { feedback, ends_turn }`**：
   - 按 H4 构造事实性拒绝文案（超 `MAX_DENIAL_MESSAGE_BYTES` 按 UTF-8 字符边界截断），发射 `Event::ToolPermissionDecided { actor: User, decision: Deny }` → 返回 `Ok(AnswerResolution::Denied { why, ends_turn })`。
5. **`Cancel`**：
   - 返回 `Ok(AnswerResolution::Cancelled { why: "The permission request did not complete".to_owned() })`。

> 若外层通过规则管理 API 新增持久化 **`Deny`** 规则，写盘顺序与 `AllowAlways` 相反：**先更新内存生效，再写 `PermissionStore`**，确保哪怕写盘异常，当次会话也绝不会漏放行已拒绝操作。

### 6.3 面向模型的事实性拒绝文案规范（H4）

所有经 `AdmissionDecision::Deny` 或 `AnswerResolution::Denied` 返回给模型的文本必须满足：
- 仅陈述事实（拦截来源 + 工具名 + 命中原因或用户反馈），不包含命令式指令；
- 经 UTF-8 字符边界安全截断，硬上限 `MAX_DENIAL_MESSAGE_BYTES = 1_024`。

---

## 七、AI 自动审批与防注入设计（`review.rs` & `llm_reviewer.rs`）

### 7.1 核心契约与熔断器（默认构建，零网络依赖）

```rust
pub const DEFAULT_AUTO_REVIEW_MAX_CONSECUTIVE_DENIALS: u32 = 3;
pub const DEFAULT_AUTO_REVIEW_MAX_TOTAL_DENIALS: u32 = 20;
pub const DEFAULT_REVIEW_CONTEXT_MAX_CHARS: usize = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserAuthorization {
    Explicit,
    Implied,
    Unclear,
    NotAuthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Allow,
    ManualReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalAssessment {
    pub risk_level: RiskLevel,
    pub user_authorization: UserAuthorization,
    pub outcome: ReviewOutcome,
    pub rationale: String,
}

/// 隔离后的审查输入（已剥离不可信工具返回体）。
#[derive(Debug, Clone)]
pub struct ReviewRequest {
    pub turn: TurnIndex,
    pub tool_name: ToolName,
    pub tool_kind: Option<ToolKind>,
    pub is_destructive: bool,
    pub purpose: Option<String>,
    pub command_preview: Option<String>,
    pub analyzer_reasons: Vec<(String, String)>,
    /// 经防注入投影提取的近期用户指令与助手文本摘要（不含 ToolResult 载荷）。
    pub trusted_transcript: Vec<TrustedTranscriptTurn>,
}

pub trait AutoReviewer: Send + Sync {
    fn review<'a>(
        &'a self,
        req: &'a ReviewRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ApprovalAssessment, AutoReviewError>>;
}

/// 单所有权拒绝熔断器（嵌入 PermissionEngine，零锁）。
#[derive(Debug, Clone)]
pub struct AutoReviewBreaker {
    pub max_consecutive_denials: u32,
    pub max_total_denials: u32,
    pub consecutive_denials: u32,
    pub total_denials: u32,
    pub tripped: bool,
}
```

### 7.2 防提示词注入上下文投影（`project_review_context`）

从 `&aelita_types::context::Context` 构造 `ReviewRequest.trusted_transcript` 时严格执行信任隔离（H3）：
1. **彻底剔除所有 `ConversationItem::ToolResult`、`BackendToolCall`、`ResponsesOutput` 与多模态附件**——网页内容、仓库代码、命令 stdout 等不可信数据永不进入审查模型提示词；
2. 仅保留真实用户消息文本（过滤运行时合成提醒 `SyntheticReason`）与助手面向用户的文本意图；
3. 对保留的文本及 `command_preview` 中的边界标记（如 `<`、`>` XML 标签样式）注入零宽字符中和或结构化 JSON 转义，防止伪造系统评估边界；
4. 按 `DEFAULT_REVIEW_CONTEXT_MAX_CHARS` 从新到旧按 UTF-8 字符边界截取，保证审查延迟与成本有界。

### 7.3 可选 Feature `llm-reviewer`（`llm_reviewer.rs`）

启用 `aelita-permission = { features = ["llm-reviewer"] }` 时额外导出 `SamplerAutoReviewer`：
- 复用 `aelita-sampler::SamplerMailAddr` 与 `aelita-protocol-serialization`，请求强制结构化 JSON 输出对应 `ApprovalAssessment`；
- 任何采样超时、网络错误、JSON Schema 失配或被取消均返回 `Err(AutoReviewError::*)`，由 `PermissionEngine` 统一 Fail-Closed 退回人工 `Ask`；
- 审查开始与结束经可选 `Observation` 发射 `Event::ToolPermissionRequested { stage: ApprovalStage::AutomatedReview, .. }` 与 `Event::ToolPermissionDecided { actor: PermissionActor::Reviewer, .. }`。

---

## 八、持久化契约与落盘安全红线（`store.rs`）

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedGrant {
    pub id: Arc<str>,
    pub rule: PermissionRule,
    pub created_at_unix_ms: u64,
}

/// 外部持久化存储契约（由宿主实现 TOML / SQLite / 远端策略服务）。
pub trait PermissionStore: Send + Sync {
    /// 启动或 Turn 边界加载持久化规则集。
    fn load_rules<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<PermissionRule>, StoreError>>;

    /// 持久化保存单条用户确认的授权规则。
    fn save_grant<'a>(
        &'a self,
        grant: &'a PersistedGrant,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;

    /// 撤销已持久化的授权规则。
    fn revoke_grant<'a>(
        &'a self,
        grant_id: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}
```

**内核通用落盘红线校验（`validate_persistable`）**：
在向客户端下发 `GrantOfferView.persistable = true` 以及 `record_answer(AllowAlways)` 落盘前执行双重检查，满足任意以下条件即禁止持久化：
1. `PolicyLock.forbid_persistence == true`；
2. 当前模式为 `PermissionMode::Bypass`；
3. 未注入 `PermissionStore`；
4. 提案规则属于 `RuleAction::Allow` 且目标选择器为过宽通配（`ToolSelector::Any`，或 `TargetMatcher::Glob` 退化为纯 `*` / `**`，或 `BoundaryPrefix` 为空串）；
5. 提案规则内容命中通用高熵/凭据模式检测（例如内嵌常见私钥头 `-----BEGIN` 或明文凭据键值特征，防把临时密钥写死到持久规则文件中，仅允许退化为 `AllowSession`）。

---

## 九、子 Agent 权限派生（`subagent.rs`）

子 Agent 不与父会话共享任何可变权限状态，在创建时调用 `PermissionEngine::fork_for_subagent(&self, spec: &SubagentPermissionSpec) -> PermissionEngine` 构造一份独立、单调收紧的子引擎快照：

```rust
/// 子 Agent 遇 Ask 时的交互策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentInteraction {
    /// 默认（后台/并行子 Agent）：禁止弹窗，自动收紧为 DontAsk（或 ReadOnly），未放行即 Deny。
    #[default]
    NonInteractive,
    /// 前台协作子 Agent：允许产生 AdmissionDecision::Ask，由宿主统一接回 PermissionRequestSender；
    /// 子 Agent 运行中新增的 AllowSession 仅限自身生效，绝不回写父会话。
    BubbleAsk,
}

/// 预定义子 Agent 职责配置中的权限声明。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubagentPermissionSpec {
    /// 允许使用的工具白名单；Some 时未列出的工具一律前置硬拒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<AHashSet<ToolName>>,
    /// 显式禁用的工具黑名单（恒优先于 allowed_tools）。
    #[serde(default)]
    pub disallowed_tools: AHashSet<ToolName>,
    /// 该子 Agent 预定义期望的权限模式（与父级取单调收紧交集，不可升权）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
    /// 该子 Agent 职责专属的附加规则（不能覆盖父级 Managed 层与父级 Deny）。
    #[serde(default)]
    pub extra_rules: Vec<PermissionRule>,
    /// 遇 Ask 时的交互策略（默认 NonInteractive）。
    #[serde(default)]
    pub interaction: SubagentInteraction,
}
```

**单调收紧派生规则（5 条硬约束）**：
1. **强制策略与策略锁无条件继承**：父级的 `PolicyLock`（含 `forbid_persistence` 等）和全部 `Managed` 层规则直接克隆至子引擎；
2. **工具白/黑名单取交集**：若父引擎本身已是子 Agent（多层嵌套），子白名单为 `parent.allowed_tools ∩ spec.allowed_tools`，子黑名单为 `parent.disallowed_tools ∪ spec.disallowed_tools`；
3. **规则继承不可放宽**：父级全部 `Deny` / `HumanOnly` / `Ask` 规则无条件继承；父级静态 `Allow` 与当前 `Session` 临时授权快照同步克隆给子引擎（但仍受子 Agent 工具白/黑名单与 `spec.extra_rules` 中的 `Deny` 约束）；`spec.extra_rules` 中若包含 `RuleLayer::Managed` 自动降级为 `RuleLayer::Project`，禁止子配置伪造强制层；
4. **模式单调收紧**：
   - 先求 `base = narrow_mode(parent.mode, spec.mode.unwrap_or(parent.mode), &parent.policy_lock)`；
   - 若 `spec.interaction == SubagentInteraction::NonInteractive`：`base` 进一步收紧——`ReadOnly` 保持 `ReadOnly`，其余（含 `Default` / `AcceptEdits` / `Auto` / `Bypass`）统一收紧为 `DontAsk`（或当 `base == Bypass` 且父级显式允许子 Agent 继承 `Bypass` 时受 `PolicyLock` 约束，默认收紧为 `DontAsk` 以防后台失控）；
   - 若 `spec.interaction == SubagentInteraction::BubbleAsk`：保持 `base`（不升权），遇 `Ask` 正常返回 `AdmissionDecision::Ask { pending, prompt }`；
5. **状态完全隔离**：子引擎持有独立克隆的会话规则表与 `AutoReviewBreaker`，运行中新增的 `AllowSession`、模式收紧与熔断计数绝不反向污染父会话；调用 `child_engine.export_tool_filter()` 可直接传给子 Agent 的 `ToolRegistry` 投影，在发包前剔除不在 `allowed_tools` 内的工具。

---

## 十、验证矩阵与核心测试场景

落地 `modules/aelita-permission` 时，全部单测无需锁、无需网络、无需磁盘即可全量确定性覆盖：

| 编号 | 验证场景 | 预期结果 |
| :--- | :--- | :--- |
| **T1** | 决策格与 4 级分层：`Managed Deny` vs `User Allow` / `Session Allow` / `Bypass` 模式 | 始终返回 `Deny`，`Bypass` 与低层 `Allow` 无法穿透 |
| **T2** | 复合目标木桶原则：单次调用拆出 `[Allow目标, Ask目标]` 与 `[Allow目标, Deny目标]` | 分别折叠为 `Ask` 与 `Deny`，不因部分命中 `Allow` 漏放行 |
| **T3** | 边界前缀防误匹配：`BoundaryPrefix("git")` 测 `"git status"` vs `"gitk"`；`BoundaryPrefix("/app")` 测 `"/app/a"` vs `"/app2/a"` | 仅前者命中，后者不命中 |
| **T4** | 不可绕过人工门：`hook_ask = Some` / `ToolAnalysis.force_human_only` / `ToolDescriptor.requires_user_interaction` 在 `Bypass` 与 `Auto` 模式下 | 全部强制返回 `Ask`（在 `DontAsk`/`ReadOnly` 下返回 `Deny`） |
| **T5** | 提案防伪造与写盘顺序：`record_answer(AllowAlways)` 传越界下标 / 不可持久化提案 / Mock `PermissionStore` 写盘报错 | 越界与不可持久化返回强类型错；写盘失败时内存 `User` 规则表保持未修改，原样返回 `StoreWrite` |
| **T6** | 持久化服务查询故障与分析器故障：Mock `PermissionStore` 或 `ToolAnalyzer` 返回错误 | 返回 `AdmissionDecision::Failed { source }`，绝不退化为 `Deny` 或 `Allow` |
| **T7** | `Auto` 模式防注入投影与熔断：`Context` 含恶意 `ToolResult`；Mock `AutoReviewer` 连续返回 3 次 `ManualReview`；Mock 返回 `TimedOut` | 投影结果完全不含 `ToolResult`；第 3 次模型拒绝后 `breaker.tripped == true` 第 4 次直接退回 `Ask`；`TimedOut` 立即 Fail-Closed 退回 `Ask` 且不计入连拒 |
| **T8** | 子 Agent 单调收紧与工具白名单：父 `ReadOnly` 派生配置为 `AcceptEdits` 的子 Agent；父 `Default` 派生 `allowed_tools = {read_file}` 且 `NonInteractive` 的子 Agent；`BubbleAsk` 子 Agent 新增 `AllowSession` | 均不可升权；白名单外工具前置 `Deny` 且体现在 `export_tool_filter()`；`BubbleAsk` 子 Agent 的 `AllowSession` 不影响父引擎 |
| **T9** | 零锁与 Lint 合规：全 crate 无 `Mutex` / `RwLock` / `DashMap`、`cargo clippy --workspace` 零告警、默认构建不拉入 `aelita-sampler` | 全部通过 |
