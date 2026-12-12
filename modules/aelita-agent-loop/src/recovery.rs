//! 采样器处理响应开始前的传输重试。这里处理已经结束的一次模型请求。

use std::time::Duration;

use aelita_compaction::{ImageRemoval, strip_images_for_retry};
use aelita_events::{
    Event, ImageStripReason, ImageStripped, ModelError, ModelRequestRetrying, RecoveryReason,
    emit_observation,
};
use aelita_sampler::{
    ApiErrorCode, AttemptNumber, CanonicalErrorKind, MAX_RETRY_AFTER_SECS, RequestFailure,
    ResponseMode, TransportError, retry_backoff_with_jitter,
};
use aelita_types::context::{InputSource, SyntheticReason, UserItem};
use aelita_types::id::{RequestId, TurnIndex};
use aelita_types::prompt::{Delivery, Prompt};

use crate::{AgentLoop, LoopConfig, LoopError, input};

/// 信封移交观测端之前保留恢复所需的区别。鉴权、欠费和显式禁止重试的错误直接交还宿主。
pub(crate) fn reason(failure: &RequestFailure, has_images: bool) -> Option<RecoveryReason> {
    let error = &failure.error;
    let kind = error.canonical_kind();
    if [
        CanonicalErrorKind::AuthError,
        CanonicalErrorKind::PermissionDenied,
        CanonicalErrorKind::QuotaOrBalance,
        CanonicalErrorKind::ContentPolicy,
    ]
    .contains(&kind)
    {
        return None;
    }
    match failure {
        RequestFailure {
            error: TransportError::MaxTokensTruncation,
            ..
        } => Some(RecoveryReason::ToolArgumentsTruncated),
        RequestFailure {
            error: TransportError::InvalidToolArguments(_),
            ..
        } => Some(RecoveryReason::InvalidToolArguments),
        RequestFailure {
            error: TransportError::DoomLoopAborted { .. },
            ..
        } => Some(RecoveryReason::DoomLoop),
        RequestFailure {
            error: TransportError::RequestTooLarge { .. },
            ..
        } if has_images => Some(RecoveryReason::ImageRemoved),
        RequestFailure {
            error: TransportError::HttpStatus {
                status, error_code, ..
            },
            ..
        } if has_images
            && (status.into_inner() == 413 || rejected_image(error_code.as_deref())) =>
        {
            Some(RecoveryReason::ImageRemoved)
        }
        RequestFailure {
            error: TransportError::StreamError { code, .. },
            ..
        } if has_images && rejected_image(code.as_ref()) => Some(RecoveryReason::ImageRemoved),
        RequestFailure { .. } if kind == CanonicalErrorKind::ContextLength => {
            Some(RecoveryReason::ContextCompacted)
        }
        RequestFailure { .. } if !error.is_retryable() => None,
        RequestFailure { .. } if error.is_overloaded() => Some(RecoveryReason::Overloaded),
        RequestFailure { .. } => Some(RecoveryReason::Backoff),
    }
}

fn rejected_image(code: Option<&ApiErrorCode>) -> bool {
    code == Some(&ApiErrorCode::InvalidImage)
        || code.is_some_and(ApiErrorCode::is_byte_size_overflow)
}

/// 同一请求的不同失败原因独立限次。成功后开始下一批，长度续写另按任务累计。
#[derive(Default)]
pub(crate) struct Retries {
    stream: Option<AttemptNumber>,
    overloaded: Option<AttemptNumber>,
    malformed: Option<AttemptNumber>,
    doom: Option<AttemptNumber>,
    overflow: Option<AttemptNumber>,
    images: Option<AttemptNumber>,
    unary: bool,
}

pub(crate) fn plan(
    config: &LoopConfig<'_>,
    retries: &mut Retries,
    error: &ModelError,
    reason: RecoveryReason,
    turn: TurnIndex,
    request_id: RequestId,
) -> Option<ModelRequestRetrying> {
    let limits = &config.limits;
    let (used, max) = match reason {
        RecoveryReason::ContextCompacted => (
            &mut retries.overflow,
            u32::from(limits.max_overflow_compactions),
        ),
        RecoveryReason::ImageRemoved => (&mut retries.images, 1),
        RecoveryReason::Backoff => (&mut retries.stream, limits.max_stream_retries),
        RecoveryReason::Overloaded => (&mut retries.overloaded, limits.max_overload_retries),
        RecoveryReason::InvalidToolArguments => {
            (&mut retries.malformed, limits.max_malformed_tool_retries)
        }
        RecoveryReason::DoomLoop => (&mut retries.doom, limits.max_doom_loop_retries),
        RecoveryReason::ToolArgumentsTruncated
        | RecoveryReason::HookRequested
        | RecoveryReason::UnaryFallback => return None,
    };
    let attempt = match used {
        Some(last) => last.checked_next()?,
        None => AttemptNumber::first(),
    };
    if attempt.into_inner() > max {
        if !limits.unary_fallback
            || retries.unary
            || config.request.options.response_mode != ResponseMode::SseStream
            || reason != RecoveryReason::Backoff
            || error.kind != CanonicalErrorKind::ServerError
            || error.http_status.is_some()
        {
            return None;
        }
        retries.unary = true;
        return Some(ModelRequestRetrying {
            turn,
            request_id,
            reason: RecoveryReason::UnaryFallback,
            attempt: 1,
            max_attempts: 1,
            delay_ms: Duration::ZERO.into(),
        });
    }
    *used = Some(attempt);
    let delay = if [RecoveryReason::Backoff, RecoveryReason::Overloaded].contains(&reason) {
        match error.retry_after_ms {
            Some(ms) => Duration::from(ms).min(Duration::from_secs(MAX_RETRY_AFTER_SECS)),
            None => retry_backoff_with_jitter(attempt),
        }
    } else {
        Duration::ZERO
    };
    Some(ModelRequestRetrying {
        turn,
        request_id,
        reason,
        attempt: attempt.into_inner(),
        max_attempts: max,
        delay_ms: delay.into(),
    })
}

/// 只在确实被拒图或请求体超出字节上限时剥图。普通 token 超窗保留图片。
async fn remove_images(
    agent: &mut AgentLoop<'_, '_>,
    error: &ModelError,
) -> Result<bool, LoopError> {
    let (removal, reason) = if error.provider_code == Some(ApiErrorCode::InvalidImage) {
        (
            ImageRemoval::Rejected(&error.message),
            ImageStripReason::ServerRejectedImage,
        )
    } else {
        (
            ImageRemoval::PayloadTooLarge,
            ImageStripReason::PayloadTooLarge,
        )
    };
    let removed = strip_images_for_retry(
        &mut agent.state.context,
        &mut agent.state.compaction,
        removal,
    );
    if removed.count == 0 {
        return Ok(false);
    }
    let event = ImageStripped {
        turn: agent.state.next_turn,
        reason,
        removed,
    };
    emit_observation(agent.observation, Event::ImageStripped(event)).await?;
    Ok(true)
}

/// 只向模型反馈本次失败的事实，未能解码的工具参数不会作为调用写入历史。
async fn correction(agent: &mut AgentLoop<'_, '_>, text: &'static str) -> Result<(), LoopError> {
    let prompt = Prompt::system_injection_text(
        (agent.next_prompt_id)(),
        (agent.now)(),
        Delivery::Steering,
        text,
    );
    let user = UserItem::synthetic(prompt, SyntheticReason::AutoRecovery, InputSource::Engine);
    input::append(
        &mut agent.state.context,
        agent.observation,
        agent.state.next_turn,
        user,
        None,
    )
    .await
}

/// 重发前仅修正本次失败指出的输入问题。上下文溢出由轮前压缩处理。
pub(crate) async fn prepare(
    agent: &mut AgentLoop<'_, '_>,
    error: &ModelError,
    reason: RecoveryReason,
) -> Result<bool, LoopError> {
    let message = match reason {
        RecoveryReason::ImageRemoved => return remove_images(agent, error).await,
        RecoveryReason::InvalidToolArguments => {
            "The previous tool call had invalid JSON arguments and was not executed. Send valid JSON arguments."
        }
        RecoveryReason::ToolArgumentsTruncated => {
            "The previous tool call was cut off at the output limit and was not executed. Retry with a smaller, complete argument object."
        }
        RecoveryReason::DoomLoop => {
            "The previous response stopped due to repetition. Continue without repeating the same output."
        }
        RecoveryReason::ContextCompacted
        | RecoveryReason::Overloaded
        | RecoveryReason::Backoff
        | RecoveryReason::UnaryFallback
        | RecoveryReason::HookRequested => return Ok(true),
    };
    correction(agent, message).await?;
    Ok(true)
}
