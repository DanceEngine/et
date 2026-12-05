//! `run_agent_loop` 零锁单所有权借用包（`LoopDeps` / `LoopIo`）。

use std::sync::Arc;

use aelita_compaction::{CompactionState, CompactionStrategy, ReconstructionSnapshot};
use aelita_events::Observation;
use aelita_hooks::{AgentLoopHook, StopGuard};
use aelita_permission::{PermissionRequestSender, ToolPermission};
use aelita_sampler::SamplerMailAddr;
use aelita_tools::{ServiceMap, ToolRuntime, ToolSessionState};
use aelita_types::context::Context;
use aelita_types::id::SessionId;
use aelita_types::prompt::SystemPrompt;
use tokio_util::sync::CancellationToken;

use crate::config::{ActiveModelConfig, AgentLoopConfig};
use crate::control::LoopControlReceiver;
use crate::prompt_queue::{PromptPendingQueue, PromptQueueReceiver};
use crate::state::LoopState;

/// 单次 `run_agent_loop` 复用的外部依赖与单所有权扩展引擎借用包。
pub struct LoopDeps<'a, R, C, H, P>
where
    R: ToolRuntime,
    C: CompactionStrategy + ?Sized,
    H: AgentLoopHook + ?Sized,
    P: ToolPermission + Send + ?Sized,
{
    pub session_id: SessionId,
    /// 创建期冻结的系统提示词（零拷贝共享）。
    pub system_prompt: Option<&'a SystemPrompt>,
    /// 指向后台 `SamplerActor` 的零锁邮寄地址。
    pub sampler: &'a SamplerMailAddr,
    /// 工具运行时（GAT 静态分发 `plan_turn` / `begin_turn` / `on_compacted`）。
    pub tool_runtime: &'a R,
    /// 可插拔上下文压缩策略（无锁 `Send + Sync`）。
    pub compaction: &'a C,
    /// 单所有权全生命周期 Hook 链（`&mut self` 零锁驱动）。
    pub hooks: &'a mut H,
    /// 单所有权工具权限裁决引擎（`&mut self` 零锁驱动）。
    pub permission: &'a mut P,
    /// 独立于 `Observation` 的人工审批请求通道；无头不可交互模式为 `None`（命中 `Ask` 强转拒绝）。
    pub permission_tx: Option<&'a PermissionRequestSender>,
    /// 全链路有界观测通道；为 `None` 时跳过事件发射。
    pub observation: Option<&'a Observation>,
    /// 只读外圈服务容器（透传给工具、Hook 与权限分析器）。
    pub services: Arc<ServiceMap>,
    /// 外层运行取消令牌（父取消级联子 Turn 与子工具）。
    pub cancel: &'a CancellationToken,
    /// 入口收敛后的只读循环配置。
    pub config: &'a AgentLoopConfig,
    /// 可选的压缩后业务重建快照提供函数（仅在压缩触发时惰性构建，零平时开销）。
    pub reconstruction_provider:
        Option<&'a (dyn Fn(&Context) -> ReconstructionSnapshot + Send + Sync)>,
}

/// 单次 `run_agent_loop` 独占借用的可变会话运行态（全链路单所有权，零锁）。
pub struct LoopIo<'a> {
    pub context: &'a mut Context,
    pub prompt_rx: &'a mut PromptQueueReceiver,
    pub pending_queue: &'a mut PromptPendingQueue,
    pub control_rx: &'a mut LoopControlReceiver,
    pub active_model: &'a mut ActiveModelConfig,
    pub tool_state: &'a mut ToolSessionState,
    pub compaction_state: &'a mut CompactionState,
    pub stop_guard: &'a mut StopGuard,
    pub loop_state: &'a mut LoopState,
}
