//! 可插拔上下文压缩策略核心 Trait。

use aelita_types::context::Context;
use aelita_types::protocol::Usage;
use futures::future::BoxFuture;

use crate::error::CompactionError;
use crate::types::{
    CompactionOutcome, CompactionRequest, CompactionState, CompactionTransport, ModelSwitchAction,
    ModelWindowSpec, OwnedCompactionTransport, PrefireRequest, ProjectedContext, WindowStatus,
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

    fn compact_with_options<'a>(
        &'a self,
        ctx: &'a mut Context,
        state: &'a mut CompactionState,
        request: CompactionRequest<'a>,
        _transport: &'a CompactionTransport<'a>,
        usage_out: &'a mut Usage,
    ) -> BoxFuture<'a, Result<CompactionOutcome, CompactionError>> {
        Box::pin(async move {
            let o = self.compact(ctx, state, request).await?;
            *usage_out += o.usage;
            Ok(o)
        })
    }

    fn deterministic_truncate(
        &self,
        _ctx: &mut Context,
        _state: &mut CompactionState,
        _request: &CompactionRequest<'_>,
    ) -> Result<CompactionOutcome, CompactionError> {
        Err(CompactionError::NotCompactable {
            reason: "deterministic truncation unsupported",
        })
    }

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

    fn try_start_prefire_with_transport(
        &self,
        ctx: &Context,
        state: &CompactionState,
        request: PrefireRequest<'_>,
        _transport: OwnedCompactionTransport,
    ) -> Result<Option<PrefireSlot>, CompactionError> {
        self.try_start_prefire(ctx, state, request)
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
