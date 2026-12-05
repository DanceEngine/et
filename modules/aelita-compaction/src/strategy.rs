//! 可插拔上下文压缩策略核心 Trait。

use aelita_types::context::Context;
use futures::future::BoxFuture;

use crate::error::CompactionError;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, ModelSwitchAction, ModelWindowSpec,
    PrefireRequest, ProjectedContext, WindowStatus,
};
use crate::v1::PrefireSlot;
use crate::version::StrategyDescriptor;

/// 可替换的上下文压缩策略契约（`dyn`-compatible，无锁）。
pub trait CompactionStrategy: Send + Sync {
    fn descriptor(&self) -> StrategyDescriptor;
    fn evaluate(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> WindowStatus;
    fn project_for_request<'a>(
        &self,
        ctx: &'a Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> ProjectedContext<'a>;
    fn compact<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>>;

    fn evaluate_model_switch(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        _prev_model: &ModelWindowSpec,
        _next_model: &ModelWindowSpec,
    ) -> ModelSwitchAction {
        ModelSwitchAction::None
    }

    fn try_start_prefire(
        &self,
        _ctx: &Context,
        _state: &CompactionState,
        _request: PrefireRequest<'_>,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        Ok(None)
    }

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
