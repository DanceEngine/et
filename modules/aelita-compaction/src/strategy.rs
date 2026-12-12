//! 可插拔上下文压缩策略核心 Trait。

use aelita_types::context::Context;
use aelita_types::protocol::Usage;
use futures::future::BoxFuture;

use crate::error::CompactionError;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, ModelSwitchAction, ModelWindowSpec,
    PrefireRequest, ProjectedContext, WindowStatus,
};
use crate::version::StrategyDescriptor;

/// 可替换的上下文压缩策略契约（`dyn`-compatible，无锁）。
pub trait CompactionStrategy: Send + Sync {
    /// 调用方暂存预压缩任务，安装时移交所有权，丢弃任务会取消采样。
    type Prefire;

    fn descriptor(&self) -> StrategyDescriptor;
    /// 读取当前会话水位，不启动模型请求。
    fn evaluate(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus;
    /// 生成本次请求的可见历史，未发生裁剪或修复时直接借用原文。
    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &mut CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a>;
    /// 每次压缩把实际用量累加到调用方账本，失败时也保留已经收到的用量。
    fn compact<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>>;

    /// 仅对可读历史执行确定性截断，不消耗模型用量。
    fn deterministic_truncate(
        &self,
        ctx: &mut Context,
        state: &mut CompactionState,
        request: &CompactionRequest<'_>,
    ) -> Result<CompactionOutcome, CompactionError>;

    /// 切换端点或缩小窗口前，判断是否应由旧模型先生成便携摘要。
    fn evaluate_model_switch(
        &self,
        ctx: &Context,
        state: &CompactionState,
        prev_model: &ModelWindowSpec,
        next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction;

    fn try_start_prefire(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
    ) -> Result<Option<Self::Prefire>, CompactionError>;

    /// 消费候选并结算已收到的用量。候选过期、未就绪或压缩后仍超窗时返回 None。
    fn try_install_prefire<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        slot: Self::Prefire,
        request: &'a CompactionRequest<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<Option<CompactionOutcome>, CompactionError>>;
}
