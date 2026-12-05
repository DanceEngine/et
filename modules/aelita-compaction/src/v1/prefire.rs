//! 零锁投机后台预压缩（`PrefireSlot`）与跨模型切换预检（`evaluate_model_switch`）。

use std::time::Duration;

use aelita_events::CompactionKind;
use aelita_types::context::{CompactionItem, Context, ConversationItem};
use aelita_types::id::{CompactionSummaryText, EndpointUrl, ModelId};
use aelita_types::protocol::{ApiProtocol, Usage};
use tokio::sync::oneshot::{self, error::TryRecvError};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::CompactionError;
use crate::types::{
    CompactionState, ModelSwitchAction, ModelSwitchReason, ModelWindowSpec, WindowLevel,
};
use crate::util::fingerprint::{PrefixFingerprint, fingerprint_items};
use crate::util::grouping::group_conversations;
use crate::util::token::{estimate_active_tokens, estimate_items_tokens, evaluate_window_status};
use crate::v1::config::V1Config;

#[derive(Debug, PartialEq, Eq)]
pub struct PrefireMeta {
    pub context_version: u64,
    pub prefix_len: usize,
    pub prefix_fingerprint: PrefixFingerprint,
    pub model_id: ModelId,
    pub protocol: ApiProtocol,
    pub endpoint_url: EndpointUrl,
    pub pre_tokens: u64,
}

#[derive(Debug)]
pub(crate) struct PrefireReady {
    pub kind: CompactionKind,
    pub compaction_item: CompactionItem,
    pub summary: Option<CompactionSummaryText>,
    pub usage: Usage,
}

#[derive(Debug)]
struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug)]
pub struct PrefireSlot {
    pub meta: PrefireMeta,
    rx: oneshot::Receiver<Result<PrefireReady, CompactionError>>,
    cancel: CancelOnDrop,
}

impl PrefireSlot {
    pub(crate) fn new(
        meta: PrefireMeta,
        rx: oneshot::Receiver<Result<PrefireReady, CompactionError>>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            meta,
            rx,
            cancel: CancelOnDrop(cancel),
        }
    }

    pub fn cancel(&self) {
        self.cancel.0.cancel();
    }

    #[must_use]
    pub fn matches_current(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> bool {
        self.meta.context_version == state.context_version
            && ctx.len() >= self.meta.prefix_len
            && self.meta.model_id == model.model_id
            && self.meta.protocol == model.protocol
            && self.meta.endpoint_url == model.endpoint_url
            && ctx
                .conversations()
                .get(..self.meta.prefix_len)
                .is_some_and(|p| fingerprint_items(p) == self.meta.prefix_fingerprint)
    }

    pub(crate) async fn take_ready(
        self,
        wait_timeout: Duration,
        external_cancel: &CancellationToken,
    ) -> Option<(PrefireMeta, PrefireReady)> {
        let Self {
            meta,
            mut rx,
            cancel,
        } = self;
        if external_cancel.is_cancelled() {
            drop(cancel);
            return None;
        }
        let outcome = if wait_timeout.is_zero() {
            match rx.try_recv() {
                Ok(res) => Some(res),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Closed) => {
                    tracing::warn!(
                        prefix_len = meta.prefix_len,
                        "background prefire channel closed"
                    );
                    return None;
                }
            }
        } else {
            tokio::select! {
                biased;
                () = external_cancel.cancelled() => {
                    drop(cancel);
                    return None;
                }
                res = timeout(wait_timeout, &mut rx) => match res {
                    Ok(Ok(inner)) => Some(inner),
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, prefix_len = meta.prefix_len, "background prefire sender dropped");
                        return None;
                    }
                    Err(_elapsed) => None,
                }
            }
        };
        match outcome {
            Some(Ok(ready)) => Some((meta, ready)),
            Some(Err(err)) => {
                tracing::warn!(error = %err, prefix_len = meta.prefix_len, "background prefire failed");
                None
            }
            None => {
                tracing::debug!(
                    wait_timeout_ms = wait_timeout.as_millis() as u64,
                    prefix_len = meta.prefix_len,
                    "background prefire timed out"
                );
                drop(cancel);
                None
            }
        }
    }
}

/// 按 `split_fraction` 选择对齐到原子 `TurnGroup` 边界的预压缩前缀长度（单遍计算累计 token）。
#[must_use]
pub fn select_prefire_prefix_len(
    items: &[ConversationItem],
    split_fraction: f64,
    bytes_per_token: u64,
) -> Option<usize> {
    if items.len() < 2 || !split_fraction.is_finite() {
        return None;
    }
    let groups = group_conversations(items);
    if groups.len() < 2 {
        return None;
    }
    let (mut cumulative, mut total) = (Vec::with_capacity(groups.len()), 0_u64);
    for g in &groups {
        if let Some(slice) = items.get(g.range.start..g.range.end) {
            total = total.saturating_add(estimate_items_tokens(slice, bytes_per_token));
        }
        cumulative.push((g.range.end, total));
    }
    if total == 0 {
        return None;
    }
    let target = ((total as f64) * split_fraction.clamp(0.05, 0.95)).round() as u64;
    let mut chosen_end = 0_usize;
    for &(end, acc) in cumulative.iter().take(cumulative.len().saturating_sub(1)) {
        chosen_end = end;
        if acc >= target {
            break;
        }
    }
    (chosen_end > 0 && chosen_end < items.len()).then_some(chosen_end)
}

#[must_use]
pub fn evaluate_model_switch(
    ctx: &Context,
    state: &CompactionState,
    prev_model: &ModelWindowSpec,
    next_model: &ModelWindowSpec,
    config: &V1Config,
) -> ModelSwitchAction {
    if config.require_portable_summary_on_switch
        && find_incompatible_native_protocol(ctx.conversations(), next_model).is_some()
    {
        return ModelSwitchAction::PreCompactPortable {
            reason: ModelSwitchReason::IncompatibleNativeState,
        };
    }
    let prev_hash = prev_model
        .compaction_hash
        .as_deref()
        .or(state.last_compaction_hash.as_deref());
    if let (Some(p), Some(n)) = (prev_hash, next_model.compaction_hash.as_deref())
        && p != n
    {
        return ModelSwitchAction::PreCompactPortable {
            reason: ModelSwitchReason::CompactionHashChanged,
        };
    }
    if next_model.context_window.into_inner() < prev_model.context_window.into_inner() {
        let active = estimate_active_tokens(
            ctx.conversations(),
            &state.tracker,
            next_model.effective_bytes_per_token(),
        );
        let status = evaluate_window_status(
            active,
            state.tracker.prefill_tokens,
            config.threshold_scope,
            next_model,
            config.auto_compact_window,
            config.window_thresholds(),
        );
        if status.level >= WindowLevel::Compact {
            return ModelSwitchAction::PreCompactPortable {
                reason: ModelSwitchReason::WindowDownshift,
            };
        }
    }
    ModelSwitchAction::None
}

#[must_use]
pub(crate) fn find_incompatible_native_protocol(
    items: &[ConversationItem],
    model: &ModelWindowSpec,
) -> Option<ApiProtocol> {
    items.iter().find_map(|item| {
        let ConversationItem::Compaction(c) = item else {
            return None;
        };
        let n = c
            .summary
            .is_none()
            .then_some(c.native.as_deref())
            .flatten()?;
        (!n.origin
            .matches_endpoint(model.protocol, &model.endpoint_url))
        .then_some(n.origin.protocol)
    })
}
