//! 配置入口校验、字节上限检查与 `HookHealth::Broken` 单向安全剥离。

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
use aelita_types::basic_types::{ImageSource, ToolExecOutput};
use std::sync::Arc;

#[must_use]
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    match input.split_at_checked(input.floor_char_boundary(max_bytes)) {
        Some((h, _)) => h,
        None => input,
    }
}
#[must_use]
pub fn cap_denial_reason(reason: Arc<str>) -> Arc<str> {
    if reason.len() <= MAX_HOOK_DENIAL_REASON_BYTES {
        return reason;
    }
    Arc::from(truncate_utf8_bytes(&reason, MAX_HOOK_DENIAL_REASON_BYTES))
}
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

#[must_use]
pub fn replacement_output_bytes(outputs: &[ToolExecOutput]) -> usize {
    outputs.iter().fold(0usize, |total, item| {
        let size = match item {
            ToolExecOutput::Text(t) => t.as_str().len(),
            ToolExecOutput::Image(img) => match &img.source {
                ImageSource::Base64(b) => b.data.len(),
                ImageSource::Url(u) => u.as_str().len(),
                ImageSource::FileId(f) => f.as_str().len(),
            },
            ToolExecOutput::File(f) => f
                .file_id
                .as_ref()
                .map_or(0, |id| id.as_str().len())
                .saturating_add(f.filename.as_ref().map_or(0, |s| s.len()))
                .saturating_add(f.file_data.as_ref().map_or(0, |s| s.len()))
                .saturating_add(f.file_url.as_ref().map_or(0, |u| u.as_str().len()))
                .saturating_add(f.detail.as_ref().map_or(0, |s| s.len())),
        };
        total.saturating_add(size)
    })
}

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

macro_rules! sanitize_to_default {
    ($( $f:ident => $ty:ty ),* $(,)?) => {
        $( #[must_use] pub fn $f(o: $ty, h: HookHealth) -> $ty { match h { HookHealth::Healthy => o, HookHealth::Broken => <$ty>::default() } } )*
    };
}

macro_rules! sanitize_outcomes {
    ($( $f:ident ($out:ident . $fld:ident : $act:ident) keep $( $v:ident ),+ ; else $fb:ident );* $(;)?) => {
        $(
            #[must_use]
            pub fn $f(o: $out, h: HookHealth) -> $out {
                match h {
                    HookHealth::Healthy => o,
                    HookHealth::Broken => $out {
                        $fld: match o.$fld { $( $act::$v { reason } => $act::$v { reason: cap_denial_reason(reason) }, )+ _ => $act::$fb },
                        ..$out::default()
                    },
                }
            }
        )*
    };
}

sanitize_to_default! {
    sanitize_observe => ObserveHookOutcome, sanitize_context_outcome => ContextHookOutcome,
    sanitize_after_request => AfterRequestHookOutcome, sanitize_tool_call_deny => ToolCallDenyHookOutcome,
}

sanitize_outcomes! {
    sanitize_session_start(SessionStartHookOutcome.action: SessionStartAction) keep Abort; else Proceed;
    sanitize_user_prompt_submit(UserPromptSubmitHookOutcome.action: UserPromptSubmitAction) keep Abort, Block; else Proceed;
    sanitize_turn_start(TurnStartHookOutcome.action: TurnStartAction) keep Abort; else Proceed;
    sanitize_turn_end(TurnEndHookOutcome.action: TurnEndAction) keep AbortLoop; else Proceed;
    sanitize_before_compact(PreCompactHookOutcome.action: PreCompactAction) keep Abort, Skip; else Proceed;
    sanitize_before_request(BeforeRequestHookOutcome.action: BeforeRequestAction) keep Abort; else Proceed;
    sanitize_post_tool_use(PostToolUseHookOutcome.decision: PostToolUseDecision) keep AbortTurn, Block; else Proceed;
    sanitize_post_tool_batch(PostToolBatchHookOutcome.action: PostToolBatchAction) keep AbortTurn; else Proceed;
    sanitize_stop(StopHookOutcome.action: StopHookAction) keep ForceStop; else Allow;
    sanitize_subagent_start(SubagentStartHookOutcome.action: SubagentStartAction) keep Deny; else Proceed;
    sanitize_tools_update(ToolsUpdateHookOutcome.action: ToolsUpdateAction) keep Reject; else Allow;
}

#[must_use]
pub fn sanitize_pre_tool_use(o: PreToolUseHookOutcome, h: HookHealth) -> PreToolUseHookOutcome {
    match h {
        HookHealth::Healthy => o,
        HookHealth::Broken => PreToolUseHookOutcome {
            action: match o.action {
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
            ..PreToolUseHookOutcome::default()
        },
    }
}

#[must_use]
pub fn sanitize_turn_error(action: TurnErrorHookAction, h: HookHealth) -> TurnErrorHookAction {
    match h {
        HookHealth::Healthy => action,
        HookHealth::Broken => match action {
            TurnErrorHookAction::Abort { reason } => TurnErrorHookAction::Abort {
                reason: cap_denial_reason(reason),
            },
            _ => TurnErrorHookAction::Pass,
        },
    }
}

#[must_use]
pub fn sanitize_permission_request(
    o: PermissionRequestHookOutcome,
    h: HookHealth,
    strip_allow: bool,
) -> PermissionRequestHookOutcome {
    let decision = match o.decision {
        PermissionRequestDecision::Deny { reason, ends_turn } => PermissionRequestDecision::Deny {
            reason: cap_denial_reason(reason),
            ends_turn,
        },
        PermissionRequestDecision::Allow if strip_allow || h == HookHealth::Broken => {
            PermissionRequestDecision::NoDecision
        }
        other => other,
    };
    PermissionRequestHookOutcome {
        decision,
        system_message: match h {
            HookHealth::Healthy => o.system_message,
            HookHealth::Broken => None,
        },
    }
}

#[must_use]
pub fn sanitize_config_change(
    o: ConfigChangeHookOutcome,
    h: HookHealth,
    source: ConfigSource,
) -> ConfigChangeHookOutcome {
    let action = match o.action {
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
        system_message: match h {
            HookHealth::Healthy => o.system_message,
            HookHealth::Broken => None,
        },
    }
}
