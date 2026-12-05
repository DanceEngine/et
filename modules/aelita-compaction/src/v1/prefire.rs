//! 零锁投机后台预压缩（`PrefireSlot`）与跨模型切换预检（`evaluate_model_switch`）。

use std::time::Duration;

use aelita_events::CompactionKind;
use aelita_types::context::{CompactionItem, Context, ConversationItem};
use aelita_types::id::{CompactionSummaryText, EndpointUrl, ModelId};
use aelita_types::protocol::{ApiProtocol, Usage};
use tokio::sync::oneshot;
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

/// 投机后台预压缩前缀快照校验元信息（按 C4 故意不派生 `Clone`，随 [`PrefireSlot`] 解构移交所有权）。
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

/// 后台预压缩任务完成后通过 `oneshot` 回传的纯结果载体。
#[derive(Debug)]
pub(crate) struct PrefireReady {
    pub kind: CompactionKind,
    pub compaction_item: CompactionItem,
    pub summary: Option<CompactionSummaryText>,
    pub usage: Usage,
}

/// 独立 RAII 取消守卫：脱离 [`PrefireSlot`] 顶层 `Drop` 约束，使 `meta` 可零拷贝按值解构移交。
#[derive(Debug)]
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// 单所有权零锁后台预压缩槽位（`Drop` 时自动取消在飞网络请求，无锁、无泄漏）。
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

    /// 主动取消在飞后台预压缩（历史回滚、模型切换或会话关闭时调用）。
    pub fn cancel(&self) {
        self.cancel.0.cancel();
    }

    /// 校验槽位四元组是否与当前 `Context`、`CompactionState`、`ModelWindowSpec` 严格一致。
    #[must_use]
    pub fn matches_current(
        &self,
        ctx: &Context,
        state: &CompactionState,
        model: &ModelWindowSpec,
    ) -> bool {
        if self.meta.context_version != state.context_version
            || ctx.len() < self.meta.prefix_len
            || self.meta.model_id != model.model_id
            || self.meta.protocol != model.protocol
            || self.meta.endpoint_url != model.endpoint_url
        {
            return false;
        }
        let Some(prefix) = ctx.conversations().get(..self.meta.prefix_len) else {
            return false;
        };
        fingerprint_items(prefix) == self.meta.prefix_fingerprint
    }

    /// 按值移交 `meta` 并尝试在 `wait_timeout` 内收回就绪的预压缩产物；
    /// 失败/超时记录可追踪诊断并返回 `None` 交由前台回退，退出时 RAII 自动取消在飞任务。
    pub(crate) async fn take_ready(
        self,
        wait_timeout: Duration,
    ) -> Option<(PrefireMeta, PrefireReady)> {
        let Self {
            meta,
            mut rx,
            cancel,
        } = self;
        match rx.try_recv() {
            Ok(Ok(ready)) => return Some((meta, ready)),
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    prefix_len = meta.prefix_len,
                    "background prefire compaction failed, falling back to foreground"
                );
                return None;
            }
            Err(oneshot::error::TryRecvError::Closed) => {
                tracing::warn!(
                    prefix_len = meta.prefix_len,
                    "background prefire channel closed without result, falling back to foreground"
                );
                return None;
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        if wait_timeout.is_zero() {
            drop(cancel);
            return None;
        }
        match timeout(wait_timeout, &mut rx).await {
            Ok(Ok(Ok(ready))) => Some((meta, ready)),
            Ok(Ok(Err(err))) => {
                tracing::warn!(
                    error = %err,
                    prefix_len = meta.prefix_len,
                    "background prefire compaction failed while waiting, falling back to foreground"
                );
                None
            }
            Ok(Err(recv_err)) => {
                tracing::warn!(
                    error = %recv_err,
                    prefix_len = meta.prefix_len,
                    "background prefire task dropped sender, falling back to foreground"
                );
                None
            }
            Err(_elapsed) => {
                tracing::debug!(
                    wait_timeout_ms = wait_timeout.as_millis() as u64,
                    prefix_len = meta.prefix_len,
                    "background prefire wait timed out, cancelling and falling back to foreground"
                );
                drop(cancel);
                None
            }
        }
    }
}

/// 按 `split_fraction` 选择对齐到原子 `TurnGroup` 边界的预压缩前缀长度（至少留出末尾 1 组）。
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
    let total_tokens = estimate_items_tokens(items, bytes_per_token);
    if total_tokens == 0 {
        return None;
    }
    let clamped = split_fraction.clamp(0.05, 0.95);
    let target_tokens = ((total_tokens as f64) * clamped).round() as u64;

    let mut acc = 0_u64;
    let mut chosen_end = 0_usize;
    let max_group_idx = groups.len().saturating_sub(1);
    for group in groups.iter().take(max_group_idx) {
        let Some(slice) = items.get(group.range.start..group.range.end) else {
            continue;
        };
        acc = acc.saturating_add(estimate_items_tokens(slice, bytes_per_token));
        chosen_end = group.range.end;
        if acc >= target_tokens {
            break;
        }
    }
    (chosen_end > 0 && chosen_end < items.len()).then_some(chosen_end)
}

/// 跨模型 / 跨厂商切换预检：判定是否应先以原模型生成便携摘要再切换。
#[must_use]
pub fn evaluate_model_switch(
    ctx: &Context,
    state: &CompactionState,
    prev_model: &ModelWindowSpec,
    next_model: &ModelWindowSpec,
    config: &V1Config,
) -> ModelSwitchAction {
    // 1. 原生压缩状态跨端点/跨协议不兼容且缺乏便携摘要
    if config.require_portable_summary_on_switch
        && find_incompatible_native_protocol(ctx.conversations(), next_model).is_some()
    {
        return ModelSwitchAction::PreCompactPortable {
            reason: ModelSwitchReason::IncompatibleNativeState,
        };
    }

    // 2. 模型压缩格式指纹变更（二者均非空且不等）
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

    // 3. 缩窗且当前活跃占用达到新模型 Compact / Blocked 水位
    let prev_cw = u64::from(prev_model.context_window.into_inner());
    let next_cw = u64::from(next_model.context_window.into_inner());
    if next_cw < prev_cw {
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

/// 检查条目切片中是否存在与目标 `model` 不兼容且缺失便携 `summary` 的 `NativeCompaction`。
#[must_use]
pub(crate) fn find_incompatible_native_protocol(
    items: &[ConversationItem],
    model: &ModelWindowSpec,
) -> Option<ApiProtocol> {
    for item in items {
        if let ConversationItem::Compaction(comp) = item
            && comp.summary.is_none()
            && let Some(native) = comp.native.as_deref()
            && !native
                .origin
                .matches_endpoint(model.protocol, &model.endpoint_url)
        {
            return Some(native.origin.protocol);
        }
    }
    None
}
