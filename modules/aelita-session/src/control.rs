//! `Session` 运行控制面（`ControlAddr` / `SessionCommand`）数据结构与类型定义。

use std::sync::Arc;

use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopError};
use aelita_events::TurnInterruptReason;
use aelita_hooks::ConfigSource;
use aelita_permission::{PermissionMode, ToolPermissionError};
use aelita_tools::ToolRegistry;
use aelita_types::id::{ModeName, PromptId, ToolName};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::mail::{MailAddr, MailBox};

/// `Session` 运行控制地址，不含会话销毁权。
pub type ControlAddr = MailAddr<SessionCommand>;

/// `SessionLoop` 独占的控制命令接收端。
pub type ControlBox = MailBox<SessionCommand>;

/// 单条 `SessionCommand` 的处理回执发送端。
pub type ControlReply = oneshot::Sender<Result<ControlDisposition, SessionControlError>>;

/// `SessionCommand` 经 `SessionLoop` 受理后的生效方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlDisposition {
    /// 会话空闲时已立即应用（或直接启动对应维护动作）。
    Applied,
    /// 会话繁忙时已转发至活跃 `AgentLoop` 控制通道。
    Forwarded,
    /// 会话繁忙时已暂存，待活跃运行归还后应用。
    Deferred,
    /// 状态未变化或当前无活跃运行可操作。
    NoOp,
}

/// 经 `ControlAddr` 发送至 `SessionLoop` 的运行控制与配置更新命令。
#[derive(Debug)]
pub enum SessionCommand {
    /// 协作中断当前活跃运行。
    Interrupt {
        reason: TurnInterruptReason,
        reply: ControlReply,
    },
    /// 强行抢占：立即中断当前在途 Turn，保留队列并在下一轮优先消费目标 `PromptId`。
    Preempt {
        prompt_id: PromptId,
        reply: ControlReply,
    },
    /// 热更新当前模型的推理参数（变更明细由 `SessionLoop` 按实际前后状态自动计算）。
    UpdateInference {
        source: ConfigSource,
        patch: Box<InferencePatch>,
        reply: ControlReply,
    },
    /// 切换当前活跃模型快照（变更明细由 `SessionLoop` 按实际前后状态自动计算）。
    SwitchModel {
        source: ConfigSource,
        next_model: Box<ActiveModelConfig>,
        reply: ControlReply,
    },
    /// 原子替换工具注册表快照（对应 `LoopControlCommand::SwapToolRegistry`）。
    SwapToolRegistry {
        next_registry: Arc<ToolRegistry>,
        activated: Vec<ToolName>,
        deactivated: Vec<ToolName>,
        reply: ControlReply,
    },
    /// 显式触发上下文压缩（对应 `LoopControlCommand::ForceCompact` / 空闲手动压缩）。
    ForceCompact {
        custom_instructions: Option<Arc<str>>,
        reply: ControlReply,
    },
    /// 更新 `AgentLoop` 静态运行策略配置（空闲立即应用，繁忙下一轮运行生效）。
    UpdateLoopConfig {
        source: ConfigSource,
        config: Box<AgentLoopConfig>,
        reply: ControlReply,
    },
    /// 切换工具权限模式。
    SetPermissionMode {
        mode: PermissionMode,
        reply: ControlReply,
    },
    /// 切换会话模式。
    SwitchMode {
        mode: ModeName,
        reason: Option<Arc<str>>,
        reply: ControlReply,
    },
}

/// `Session` 控制命令投递与受理错误。
#[derive(Debug, Error)]
pub enum SessionControlError {
    /// 目标会话控制通道已关闭。
    #[error("session control channel is closed")]
    Closed,
    /// 有界控制通道已满。
    #[error("session control channel is full")]
    Full,
    /// `AgentLoopConfig` 校验失败。
    #[error("invalid agent loop configuration: {0}")]
    InvalidLoopConfig(#[from] LoopError),
    /// 权限模式变更被策略锁或权限引擎拒绝。
    #[error("permission mode change rejected: {0}")]
    Permission(#[from] ToolPermissionError),
    /// 目标模式不可用或切换被拒绝。
    #[error("invalid session mode `{mode}`: {reason}")]
    InvalidMode { mode: ModeName, reason: Arc<str> },
    /// 活跃运行的内部控制通道不可用。
    #[error("active run control channel is closed")]
    ActiveRunUnavailable,
}
