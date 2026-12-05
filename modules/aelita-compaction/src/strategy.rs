//! 可插拔上下文压缩策略核心 Trait。

use std::sync::Arc;

use aelita_sampler::Endpoint;
use aelita_types::basic_types::ToolSpec;
use aelita_types::context::Context;
use aelita_types::id::Timestamp;
use aelita_types::prompt::SystemPrompt;
use futures::future::BoxFuture;

use crate::error::CompactionError;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, ModelSwitchAction, ModelWindowSpec,
    ProjectedContext, WindowStatus,
};
use crate::v1::PrefireSlot;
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

    /// 跨模型/跨厂商切换前预检：判断是否需先以原模型生成便携摘要压缩。
    fn evaluate_model_switch(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        _prev_model: &ModelWindowSpec,
        _next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        ModelSwitchAction::None
    }

    /// 投机后台预压缩起飞（默认不启用，返回 `Ok(None)`）。
    #[allow(clippy::too_many_arguments)]
    fn try_start_prefire(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        _model: &ModelWindowSpec,
        _endpoint: Arc<Endpoint>,
        _system_prompt: Option<Arc<SystemPrompt>>,
        _tools: Arc<[ToolSpec]>,
        _now: Timestamp,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        Ok(None)
    }

    /// 验收并安装后台预压缩产物；未命中或不支持返回 `None` 交由前台 [`Self::compact`] 回退。
    fn try_install_prefire<'a>(
        &'a self,
        _ctx: &'a mut Context,
        _state: &'a mut CompactionState,
        _slot: PrefireSlot,
        _request: &'a CompactionRequest<'a>,
    ) -> BoxFuture<'a, Option<CompactionOutcome>> {
        Box::pin(async { None })
    }
}
