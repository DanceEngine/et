//! 零锁投机后台预压缩（`PrefireSlot`）与跨模型切换预检（`evaluate_model_switch`）。

use std::time::Duration;

use aelita_types::context::{CompactionItem, Context, ConversationItem};
use aelita_types::protocol::{ApiProtocol, Usage};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::error::CompactionError;
use crate::types::{
    CompactionKind, CompactionState, ModelSwitchAction, ModelSwitchReason, ModelWindowSpec,
    NativeCompactionCapability, WindowLevel,
};
use crate::util::fingerprint::fingerprint_items;
use crate::util::grouping::group_conversations;
use crate::util::token::{
    estimate_active_tokens_cached, estimate_items_tokens, evaluate_window_status,
};
use crate::v1::config::V1Config;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PrefireMeta {
    pub context_version: u64,
    pub prefix_len: usize,
    pub prefix_fingerprint: blake3::Hash,
    pub model: ModelWindowSpec,
}

#[derive(Debug)]
pub(super) struct GeneratedCompaction {
    pub kind: CompactionKind,
    pub item: CompactionItem,
}

#[derive(Debug)]
pub(super) struct PrefireResult {
    pub generated: Result<GeneratedCompaction, CompactionError>,
    pub usage: Usage,
    pub capability: NativeCompactionCapability,
}

#[derive(Debug)]
pub struct PrefireSlot {
    pub(super) meta: PrefireMeta,
    pub(super) rx: oneshot::Receiver<PrefireResult>,
    pub(super) cancel: CancellationToken,
}

impl Drop for PrefireSlot {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl PrefireSlot {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn matches_current(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> Result<bool, CompactionError> {
        let Some(prefix) = ctx.conversations().get(..self.meta.prefix_len) else {
            return Ok(false);
        };
        Ok(!self.cancel.is_cancelled()
            && self.meta.context_version == state.context_version
            && self.meta.model == *model
            && fingerprint_items(prefix)? == self.meta.prefix_fingerprint)
    }

    /// 即使前缀已失效，已完成的后台采样仍需计入主账本。
    pub(super) fn discard_ready(&mut self, usage_out: &mut Usage) {
        match self.rx.try_recv() {
            Ok(result) => *usage_out += result.usage,
            Err(error) => tracing::debug!(%error, "后台压缩尚无可结算结果"),
        }
    }

    pub(super) async fn take_ready(
        &mut self,
        wait: Duration,
        external_cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<PrefireResult>, CompactionError> {
        let outcome = tokio::select! {
            biased;
            () = external_cancel.cancelled() => {
                self.discard_ready(usage_out);
                return Err(CompactionError::Cancelled);
            }
            () = self.cancel.cancelled() => {
                self.discard_ready(usage_out);
                return Ok(None);
            }
            result = timeout(wait, &mut self.rx) => result,
        };
        let result = match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                tracing::warn!(%error, "后台压缩任务提前退出");
                return Ok(None);
            }
            Err(_elapsed) => return Ok(None),
        };
        *usage_out += result.usage;
        Ok(Some(result))
    }
}

/// 按 `split_fraction` 选择对齐到原子 `TurnGroup` 边界的预压缩前缀长度（单遍计算累计 token）。
#[must_use]
pub fn select_prefire_prefix_len(
    items: &[ConversationItem],
    split_fraction: f64,
    bytes_per_token: u64,
) -> Option<usize> {
    if items.len() < 2 || !(0.05..=0.95).contains(&split_fraction) {
        return None;
    }
    let groups = group_conversations(items);
    if groups.len() < 2 {
        return None;
    }
    let (mut cumulative, mut total) = (Vec::with_capacity(groups.len()), 0_u64);
    for g in &groups {
        let slice = items.get(g.range.clone())?;
        total = total.saturating_add(estimate_items_tokens(slice, bytes_per_token));
        cumulative.push((g.range.end, total));
    }
    if total == 0 {
        return None;
    }
    let target = ((total as f64) * split_fraction).round() as u64;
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
        && find_incompatible_native_protocol(ctx, next_model).is_some()
    {
        return ModelSwitchAction::PreCompactPortable(ModelSwitchReason::IncompatibleNativeState);
    }
    let prev_hash = prev_model
        .compaction_hash
        .as_deref()
        .or(state.last_compaction_hash.as_deref());
    if prev_hash
        .zip(next_model.compaction_hash.as_deref())
        .is_some_and(|(prev, next)| prev != next)
    {
        return ModelSwitchAction::PreCompactPortable(ModelSwitchReason::CompactionHashChanged);
    }
    if next_model.context_window.into_inner() < prev_model.context_window.into_inner() {
        let active =
            estimate_active_tokens_cached(ctx, state, next_model.effective_bytes_per_token());
        let status = evaluate_window_status(
            active,
            state.tracker.prefill_tokens,
            config.threshold_scope,
            next_model,
            config.auto_compact_window,
            config.window_thresholds(),
        );
        if status.level >= WindowLevel::Compact {
            return ModelSwitchAction::PreCompactPortable(ModelSwitchReason::WindowDownshift);
        }
    }
    ModelSwitchAction::None
}

#[must_use]
pub(crate) fn find_incompatible_native_protocol(
    ctx: &Context,
    model: &ModelWindowSpec,
) -> Option<ApiProtocol> {
    ctx.find_native_only_compaction(|c| {
        let n = c.native.as_deref()?;
        (!n.origin
            .matches_endpoint(model.protocol, &model.endpoint_url))
        .then_some(n.origin.protocol)
    })
}
