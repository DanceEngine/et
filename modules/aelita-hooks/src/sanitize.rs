//! 配置入口校验、字节上限检查与 `HookHealth::Broken` 单向安全剥离（不变量 I3 / I6 / I7）。

use std::sync::Arc;

use aelita_types::basic_types::{ImageSource, ToolExecOutput};
use smallvec::SmallVec;

use crate::constants::{MAX_HOOK_DENIAL_REASON_BYTES, MAX_HOOK_OUTPUT_REPLACEMENT_BYTES};
use crate::error::HookError;
use crate::lifecycle::{
    SessionStartAction, SessionStartHookOutcome, StopHookAction, StopHookOutcome,
    SubagentStartAction, SubagentStartHookOutcome, TurnEndAction, TurnEndHookOutcome,
    TurnErrorHookAction, TurnStartAction, TurnStartHookOutcome, UserPromptSubmitAction,
    UserPromptSubmitHookOutcome,
};
use crate::model::{
    AfterRequestHookOutcome, BeforeRequestAction, BeforeRequestHookOutcome, PreCompactAction,
    PreCompactHookOutcome,
};
use crate::system::{ConfigChangeAction, ConfigChangeHookOutcome, ConfigSource};
use crate::tool::{
    PermissionRequestDecision, PermissionRequestHookOutcome, PostToolBatchAction,
    PostToolBatchHookOutcome, PostToolUseDecision, PostToolUseHookOutcome, PreToolUseAction,
    PreToolUseHookOutcome, ToolCallDenyHookOutcome, ToolsUpdateAction, ToolsUpdateHookOutcome,
};
use crate::types::{
    ContextHookOutcome, CoreHookPoint, HookEntryConfig, HookFailurePolicy, HookHealth,
    ObserveHookOutcome,
};

/// 按字节上限在 UTF-8 字符边界 O(1) 安全截取前缀（零拷贝切片）。
#[must_use]
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let cut = input.floor_char_boundary(max_bytes);
    match input.split_at_checked(cut) {
        Some((head, _)) => head,
        None => input,
    }
}

/// 将面向模型的拒绝/阻断原因收敛在 `MAX_HOOK_DENIAL_REASON_BYTES`（1 KiB）以内。
#[must_use]
pub fn cap_denial_reason(reason: Arc<str>) -> Arc<str> {
    if reason.len() <= MAX_HOOK_DENIAL_REASON_BYTES {
        return reason;
    }
    Arc::from(truncate_utf8_bytes(&reason, MAX_HOOK_DENIAL_REASON_BYTES))
}

/// 入口校验单条 Hook 注册配置（订阅集合非空且不在禁阻断点配置 `FailurePolicy::Block`）。
pub fn validate_entry_config(config: HookEntryConfig) -> Result<(), HookError> {
    if let Some(points) = config.points {
        if points.is_empty() {
            return Err(HookError::InvalidConfiguration {
                detail: Arc::from("hook point set must not be empty"),
            });
        }
        if config.failure_policy == HookFailurePolicy::Block
            && let Some(forbidden) = points.first_non_blockable()
        {
            return Err(HookError::InvalidConfiguration {
                detail: Arc::from(format!(
                    "HookFailurePolicy::Block is forbidden on hook point {forbidden:?}"
                )),
            });
        }
    }
    Ok(())
}

/// 针对单个扩展点校验注册配置合法性。
pub fn validate_entry_config_for_point(
    point: CoreHookPoint,
    config: HookEntryConfig,
) -> Result<(), HookError> {
    if config.failure_policy == HookFailurePolicy::Block && !point.supports_failure_block() {
        return Err(HookError::InvalidConfiguration {
            detail: Arc::from(format!(
                "HookFailurePolicy::Block is forbidden on hook point {point:?}"
            )),
        });
    }
    Ok(())
}

/// 统计 `PostToolUse` 替换输出的载荷字节数。
#[must_use]
pub fn replacement_output_bytes(outputs: &[ToolExecOutput]) -> usize {
    let mut total: usize = 0;
    for item in outputs {
        let size = match item {
            ToolExecOutput::Text(text) => text.as_str().len(),
            ToolExecOutput::Image(image) => match &image.source {
                ImageSource::Base64(b64) => b64.data.len(),
                ImageSource::Url(url) => url.as_str().len(),
                ImageSource::FileId(file_id) => file_id.as_str().len(),
            },
            ToolExecOutput::File(file) => file
                .file_id
                .as_ref()
                .map_or(0, |id| id.as_str().len())
                .saturating_add(file.filename.as_ref().map_or(0, |s| s.len()))
                .saturating_add(file.file_data.as_ref().map_or(0, |s| s.len()))
                .saturating_add(file.file_url.as_ref().map_or(0, |u| u.as_str().len()))
                .saturating_add(file.detail.as_ref().map_or(0, |s| s.len())),
        };
        total = total.saturating_add(size);
    }
    total
}

/// 校验 `PostToolUse` 替换输出不超过 64 KiB 硬上限。
pub fn validate_post_tool_replacement(outputs: &[ToolExecOutput]) -> Result<(), HookError> {
    let bytes = replacement_output_bytes(outputs);
    if bytes > MAX_HOOK_OUTPUT_REPLACEMENT_BYTES {
        return Err(HookError::InvalidOutput {
            detail: Arc::from(format!(
                "post-tool replacement output ({bytes} bytes) exceeds limit ({MAX_HOOK_OUTPUT_REPLACEMENT_BYTES} bytes)"
            )),
        });
    }
    Ok(())
}

#[must_use]
pub fn sanitize_observe(
    outcome: ObserveHookOutcome,
    health: HookHealth,
) -> ObserveHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => ObserveHookOutcome::default(),
    }
}

#[must_use]
pub fn sanitize_context_outcome(
    outcome: ContextHookOutcome,
    health: HookHealth,
) -> ContextHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => ContextHookOutcome::default(),
    }
}

#[must_use]
pub fn sanitize_session_start(
    outcome: SessionStartHookOutcome,
    health: HookHealth,
) -> SessionStartHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => SessionStartHookOutcome {
            action: match outcome.action {
                SessionStartAction::Abort { reason } => SessionStartAction::Abort {
                    reason: cap_denial_reason(reason),
                },
                SessionStartAction::Proceed => SessionStartAction::Proceed,
            },
            additional_context: SmallVec::new(),
            initial_prompt: None,
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_user_prompt_submit(
    outcome: UserPromptSubmitHookOutcome,
    health: HookHealth,
) -> UserPromptSubmitHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => UserPromptSubmitHookOutcome {
            action: match outcome.action {
                UserPromptSubmitAction::Abort { reason } => UserPromptSubmitAction::Abort {
                    reason: cap_denial_reason(reason),
                },
                UserPromptSubmitAction::Block { reason } => UserPromptSubmitAction::Block {
                    reason: cap_denial_reason(reason),
                },
                UserPromptSubmitAction::Proceed => UserPromptSubmitAction::Proceed,
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_turn_start(
    outcome: TurnStartHookOutcome,
    health: HookHealth,
) -> TurnStartHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => TurnStartHookOutcome {
            action: match outcome.action {
                TurnStartAction::Abort { reason } => TurnStartAction::Abort {
                    reason: cap_denial_reason(reason),
                },
                TurnStartAction::Proceed => TurnStartAction::Proceed,
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_turn_end(
    outcome: TurnEndHookOutcome,
    health: HookHealth,
) -> TurnEndHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => TurnEndHookOutcome {
            action: match outcome.action {
                TurnEndAction::AbortLoop { reason } => TurnEndAction::AbortLoop {
                    reason: cap_denial_reason(reason),
                },
                TurnEndAction::Proceed => TurnEndAction::Proceed,
            },
            followup_injections: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_turn_error(
    action: TurnErrorHookAction,
    health: HookHealth,
) -> TurnErrorHookAction {
    match health {
        HookHealth::Healthy => action,
        HookHealth::Broken => match action {
            TurnErrorHookAction::Abort { reason } => TurnErrorHookAction::Abort {
                reason: cap_denial_reason(reason),
            },
            TurnErrorHookAction::Pass
            | TurnErrorHookAction::Retry { .. }
            | TurnErrorHookAction::CompactAndRetry => TurnErrorHookAction::Pass,
        },
    }
}

#[must_use]
pub fn sanitize_before_compact(
    outcome: PreCompactHookOutcome,
    health: HookHealth,
) -> PreCompactHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => PreCompactHookOutcome {
            action: match outcome.action {
                PreCompactAction::Abort { reason } => PreCompactAction::Abort {
                    reason: cap_denial_reason(reason),
                },
                PreCompactAction::Skip { reason } => PreCompactAction::Skip {
                    reason: cap_denial_reason(reason),
                },
                PreCompactAction::Proceed | PreCompactAction::ProceedWithInstructions { .. } => {
                    PreCompactAction::Proceed
                }
            },
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_before_request(
    outcome: BeforeRequestHookOutcome,
    health: HookHealth,
) -> BeforeRequestHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => BeforeRequestHookOutcome {
            action: match outcome.action {
                BeforeRequestAction::Abort { reason } => BeforeRequestAction::Abort {
                    reason: cap_denial_reason(reason),
                },
                BeforeRequestAction::Proceed => BeforeRequestAction::Proceed,
            },
            ephemeral_injections: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_after_request(
    outcome: AfterRequestHookOutcome,
    health: HookHealth,
) -> AfterRequestHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => AfterRequestHookOutcome::default(),
    }
}

#[must_use]
pub fn sanitize_pre_tool_use(
    outcome: PreToolUseHookOutcome,
    health: HookHealth,
) -> PreToolUseHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => PreToolUseHookOutcome {
            action: match outcome.action {
                PreToolUseAction::Deny { reason, ends_turn } => PreToolUseAction::Deny {
                    reason: cap_denial_reason(reason),
                    ends_turn,
                },
                PreToolUseAction::Defer { reason } => PreToolUseAction::Defer {
                    reason: reason.map(cap_denial_reason),
                },
                PreToolUseAction::Ask { reason, .. } => PreToolUseAction::Ask {
                    reason: cap_denial_reason(reason),
                    rewritten_input: None,
                },
                PreToolUseAction::Rewrite(_) | PreToolUseAction::Proceed => {
                    PreToolUseAction::Proceed
                }
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_permission_request(
    outcome: PermissionRequestHookOutcome,
    health: HookHealth,
    strip_allow: bool,
) -> PermissionRequestHookOutcome {
    let decision = match outcome.decision {
        PermissionRequestDecision::Deny { reason, ends_turn } => PermissionRequestDecision::Deny {
            reason: cap_denial_reason(reason),
            ends_turn,
        },
        PermissionRequestDecision::Allow if strip_allow || health == HookHealth::Broken => {
            PermissionRequestDecision::NoDecision
        }
        other => other,
    };
    PermissionRequestHookOutcome {
        decision,
        system_message: match health {
            HookHealth::Healthy => outcome.system_message,
            HookHealth::Broken => None,
        },
    }
}

#[must_use]
pub fn sanitize_post_tool_use(
    outcome: PostToolUseHookOutcome,
    health: HookHealth,
) -> PostToolUseHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => PostToolUseHookOutcome {
            decision: match outcome.decision {
                PostToolUseDecision::AbortTurn { reason } => PostToolUseDecision::AbortTurn {
                    reason: cap_denial_reason(reason),
                },
                PostToolUseDecision::Block { reason } => PostToolUseDecision::Block {
                    reason: cap_denial_reason(reason),
                },
                PostToolUseDecision::Proceed => PostToolUseDecision::Proceed,
            },
            replacement: None,
            additional_context: SmallVec::new(),
            followup_items: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_tool_call_deny(
    outcome: ToolCallDenyHookOutcome,
    health: HookHealth,
) -> ToolCallDenyHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => ToolCallDenyHookOutcome::default(),
    }
}

#[must_use]
pub fn sanitize_post_tool_batch(
    outcome: PostToolBatchHookOutcome,
    health: HookHealth,
) -> PostToolBatchHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => PostToolBatchHookOutcome {
            action: match outcome.action {
                PostToolBatchAction::AbortTurn { reason } => PostToolBatchAction::AbortTurn {
                    reason: cap_denial_reason(reason),
                },
                PostToolBatchAction::Proceed => PostToolBatchAction::Proceed,
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_stop(outcome: StopHookOutcome, health: HookHealth) -> StopHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => StopHookOutcome {
            action: match outcome.action {
                StopHookAction::ForceStop { reason } => StopHookAction::ForceStop {
                    reason: cap_denial_reason(reason),
                },
                StopHookAction::Allow | StopHookAction::Continue { .. } => StopHookAction::Allow,
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_subagent_start(
    outcome: SubagentStartHookOutcome,
    health: HookHealth,
) -> SubagentStartHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => SubagentStartHookOutcome {
            action: match outcome.action {
                SubagentStartAction::Deny { reason } => SubagentStartAction::Deny {
                    reason: cap_denial_reason(reason),
                },
                SubagentStartAction::Proceed => SubagentStartAction::Proceed,
            },
            additional_context: SmallVec::new(),
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_tools_update(
    outcome: ToolsUpdateHookOutcome,
    health: HookHealth,
) -> ToolsUpdateHookOutcome {
    match health {
        HookHealth::Healthy => outcome,
        HookHealth::Broken => ToolsUpdateHookOutcome {
            action: match outcome.action {
                ToolsUpdateAction::Reject { reason } => ToolsUpdateAction::Reject {
                    reason: cap_denial_reason(reason),
                },
                ToolsUpdateAction::Allow => ToolsUpdateAction::Allow,
            },
            system_message: None,
        },
    }
}

#[must_use]
pub fn sanitize_config_change(
    outcome: ConfigChangeHookOutcome,
    health: HookHealth,
    source: ConfigSource,
) -> ConfigChangeHookOutcome {
    let action = match outcome.action {
        ConfigChangeAction::Block { .. } if source == ConfigSource::ManagedPolicy => {
            ConfigChangeAction::Allow
        }
        ConfigChangeAction::Block { reason } => ConfigChangeAction::Block {
            reason: cap_denial_reason(reason),
        },
        ConfigChangeAction::Allow => ConfigChangeAction::Allow,
    };
    ConfigChangeHookOutcome {
        action,
        system_message: match health {
            HookHealth::Healthy => outcome.system_message,
            HookHealth::Broken => None,
        },
    }
}
