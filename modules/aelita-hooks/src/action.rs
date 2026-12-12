//! Aelita `Hook` 各拦截点的显式控制动作、只追加上下文注入载荷与会话生命周期语义类型。

use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::SyntheticReason;
use aelita_types::id::InjectionTag;
use aelita_types::prompt::PromptContent;

/// Hook 返回的只追加上下文注入载荷。
///
/// 由调用方统一追加至 `Context` 尾部，不改写已有前缀，以维持 KV-Cache 稳定性。
#[derive(Debug, PartialEq, Eq)]
pub struct ContextInjection {
    pub content: Vec<PromptContent>,
    pub reason: SyntheticReason,
    pub tag: Option<InjectionTag>,
    pub dedup_key: Option<String>,
}

/// 会话启动来源（对应 `Session::create` 与 `Session::resume`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionStartSource {
    Create,
    Resume,
}

/// 会话关闭原因（对应 `Session::close`；内存淘汰 `evict` 不触发 `on_session_end`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionCloseReason {
    Completed,
    UserClosed,
    HostShutdown,
    FatalError,
}

/// 运行期配置变更来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigChangeSource {
    User,
    Project,
    Runtime,
    ManagedPolicy,
}

/// 单项配置变更的只读描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigChangeEntry<'a> {
    pub key: &'a str,
    pub previous: Option<&'a str>,
    pub current: Option<&'a str>,
}

/// 配置、模式与工具注册表变更门禁动作（`on_mode_change`、`on_config_change`、`on_tools_update`）。
///
/// 拒绝仅取消本次变更请求，不终止会话或循环本身。
#[derive(Debug, PartialEq, Eq)]
pub enum ChangeDecision {
    /// 允许应用本次变更。
    Allow,
    /// 拒绝本次变更并保留原状态。
    Reject(String),
}

/// 可在已有执行窗口尾部追加上下文的拦截点动作
/// （`on_session_start`、`on_loop_start`、`on_turn_start`、`after_compact`）。
///
/// 仅作用于当前已触发的会话启动、已进入的循环、已调度的回合或刚完成的压缩，不触发额外续跑。
#[derive(Debug, PartialEq, Eq)]
pub enum ContextHookAction {
    /// 不干预，按原流程继续执行当前步骤。
    Proceed,
    /// 将给定注入条目按序追加至 `Context` 尾部后继续执行当前步骤。
    Inject(Vec<ContextInjection>),
    /// 立即中止当前启动、循环或手动压缩流程。
    Abort(String),
}

/// `on_prompt_submit` 返回动作：对用户提交的 `Prompt` 执行准入校验或追加环境上下文。
#[derive(Debug, PartialEq, Eq)]
pub enum PromptSubmitAction {
    /// 正常接收该 `Prompt` 进入上下文。
    Proceed,
    /// 接收该 `Prompt`，并在其后按序追加给定上下文注入条目。
    Inject(Vec<ContextInjection>),
    /// 拒收该 `Prompt`（不写入上下文），会话与循环保持存活。
    Block(String),
    /// 立即中止当前循环。
    Abort(String),
}

/// `before_compact` 返回动作。
#[derive(Debug, PartialEq, Eq)]
pub enum BeforeCompactAction {
    /// 按默认策略执行压缩。
    Proceed,
    /// 携带自定义压缩指令执行压缩。
    WithInstructions(String),
    /// 跳过本次压缩。
    Skip,
    /// 立即中止当前循环或手动压缩流程。
    Abort(String),
}

/// `on_pre_tool_use` 返回动作。
///
/// 位于 `ToolPermission` 之前执行；不提供 `Allow` 变体，无法绕过权限裁决。
#[derive(Debug, PartialEq, Eq)]
pub enum PreToolAction {
    /// 放行，以原始参数进入 `ToolPermission` 裁决与工具执行。
    Proceed,
    /// 替换本次权限裁决与执行使用的输入参数副本，不改写 `Context` 中模型原始 `ToolUse`。
    RewriteInput(ToolInput),
    /// 在权限裁决与执行之前直接拒绝该次工具调用，以给定原因写回配对拒绝结果。
    Deny(String),
}

/// `on_post_tool_use` 返回动作。
///
/// 按单次工具调用独立裁决，类型系统保证无法篡改 `ToolCallId` 或破坏 1:1 配对，也不触发续跑。
#[derive(Debug, PartialEq, Eq)]
pub enum PostToolAction {
    /// 保持工具输出原样写入 `Context`。
    Proceed,
    /// 替换该次工具结果的内容块（保持 `ToolCallId` 与 `is_error` 状态不变）。
    ReplaceOutput(Vec<ToolExecOutput>),
    /// 拦截本次工具输出并替换为 Hook 拒绝结果。
    Deny(String),
    /// 在提交 1:1 配对结果后中止当前循环。
    Abort(String),
}

/// 不可注入、不可控制续跑的二元门禁动作（`on_turn_end`、`on_turn_error`）。
#[derive(Debug, PartialEq, Eq)]
pub enum HookDecision {
    /// 不干预，交由循环自身裁决停止条件或错误恢复。
    Proceed,
    /// 立即中止当前循环。
    Abort(String),
}
