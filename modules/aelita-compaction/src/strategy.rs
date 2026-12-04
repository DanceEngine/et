//! 可插拔上下文压缩策略核心 Trait。

use aelita_types::context::Context;
use futures::future::BoxFuture;

use crate::error::CompactionError;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, ModelWindowSpec, ProjectedContext,
    WindowStatus,
};
use crate::version::StrategyDescriptor;

/// 可替换的上下文压缩策略契约（`dyn`-compatible）。
///
/// 实现者负责具体版本与算法；会话可变状态由调用方通过 `&mut CompactionState` 独占传入，
/// 策略实例自身保持无锁、可跨会话复用。
pub trait CompactionStrategy: Send + Sync {
    /// 返回策略名称、版本标识与支持的压缩形态。
    fn descriptor(&self) -> StrategyDescriptor;

    /// 评估当前上下文窗口占用与五级水位（纯计算，无网络 I/O）。
    fn evaluate(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus;

    /// 请求发包前的只读投影预处理（配对修复、视觉降级、图片迟滞驱逐、副本软裁剪）。
    /// 不修改 `ctx` 原文，仅返回本次出站视图。
    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a>;

    /// 执行一次上下文压缩，成功后原子替换 `ctx` 并更新 `state`。
    fn compact<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>>;
}
