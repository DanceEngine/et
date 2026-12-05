//! 从实际前后运行状态计算 `aelita_events::ConfigChange` 观测差异，零无谓分配且不吞序列化错误。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch};
use aelita_events::ConfigChange;
use aelita_sampler::RequestOptions;
use serde::Serialize;
use serde_json::Value;

fn to_opt_value<T: Serialize>(key: &'static str, value: &T) -> Option<Value> {
    match serde_json::to_value(value) {
        Ok(Value::Null) => None,
        Ok(v) => Some(v),
        Err(err) => {
            tracing::error!(key, %err, "failed to serialize config diff value");
            Some(Value::String(format!("<unserializable:{key}:{err}>")))
        }
    }
}

fn push_diff<T: PartialEq + Serialize>(
    out: &mut Vec<ConfigChange>,
    key: &'static str,
    prev: &T,
    next: &T,
) {
    if prev != next {
        out.push(ConfigChange {
            key: Arc::from(key),
            previous: to_opt_value(key, prev),
            current: to_opt_value(key, next),
        });
    }
}

fn push_eq_debug_diff<T: PartialEq + Debug>(
    out: &mut Vec<ConfigChange>,
    key: &'static str,
    prev: &T,
    next: &T,
) {
    if prev != next {
        out.push(ConfigChange {
            key: Arc::from(key),
            previous: Some(Value::String(format!("{prev:?}"))),
            current: Some(Value::String(format!("{next:?}"))),
        });
    }
}

fn request_options_eq(a: &RequestOptions, b: &RequestOptions) -> bool {
    a.response_mode == b.response_mode
        && a.decode == b.decode
        && a.compression == b.compression
        && a.max_request_bytes == b.max_request_bytes
        && a.retry_policy == b.retry_policy
        && a.timeouts == b.timeouts
        && a.doom_loop == b.doom_loop
        && a.cancel_token.is_some() == b.cancel_token.is_some()
        && a.raw_frame_classifier.is_some() == b.raw_frame_classifier.is_some()
        && a.emit_raw_frames == b.emit_raw_frames
}

fn push_request_options_diff(
    out: &mut Vec<ConfigChange>,
    prev: &RequestOptions,
    next: &RequestOptions,
) {
    if !request_options_eq(prev, next) {
        out.push(ConfigChange {
            key: Arc::from("sampler_options"),
            previous: Some(Value::String(format!("{prev:?}"))),
            current: Some(Value::String(format!("{next:?}"))),
        });
    }
}

macro_rules! diff_fields {
    ($out:expr, $prev:expr, $next:expr, $( $field:ident ),+ $(,)?) => {
        $( push_diff($out, stringify!($field), &$prev.$field, &$next.$field); )+
    };
}

macro_rules! diff_patch_fields {
    ($out:expr, $cur:expr, $patch:expr, $( $field:ident ),+ $(,)?) => {
        $(
            if let Some(next) = &$patch.$field {
                push_diff($out, stringify!($field), &$cur.$field, next);
            }
        )+
    };
}

pub(super) fn diff_inference_patch(
    cur: &ActiveModelConfig,
    patch: &InferencePatch,
) -> Vec<ConfigChange> {
    let mut out = Vec::new();
    if let Some(next) = patch.max_output_tokens {
        push_diff(
            &mut out,
            "max_output_tokens",
            &cur.window_spec.max_output_tokens.into_inner(),
            &next.into_inner(),
        );
    }
    if let Some(next) = &patch.reasoning_config {
        push_eq_debug_diff(&mut out, "reasoning_config", &cur.reasoning_config, next);
    }
    if let Some(next) = &patch.sampler_options {
        push_request_options_diff(&mut out, &cur.sampler_options, next);
    }
    diff_patch_fields!(
        &mut out,
        cur,
        patch,
        reasoning_effort,
        temperature,
        top_p,
        text_verbosity,
        service_tier,
        prompt_cache_key,
        store,
        user_id,
        container_id,
        hosted_tools,
        output_format,
        stop_sequences,
    );
    out
}

pub(super) fn diff_active_model(
    prev: &ActiveModelConfig,
    next: &ActiveModelConfig,
) -> Vec<ConfigChange> {
    let mut out = Vec::new();
    push_diff(
        &mut out,
        "model_id",
        &prev.window_spec.model_id.as_str(),
        &next.window_spec.model_id.as_str(),
    );
    push_diff(
        &mut out,
        "protocol",
        &prev.window_spec.protocol,
        &next.window_spec.protocol,
    );
    push_diff(
        &mut out,
        "endpoint_url",
        &prev.window_spec.endpoint_url.as_str(),
        &next.window_spec.endpoint_url.as_str(),
    );
    push_diff(
        &mut out,
        "context_window",
        &prev.window_spec.context_window.into_inner(),
        &next.window_spec.context_window.into_inner(),
    );
    push_diff(
        &mut out,
        "max_output_tokens",
        &prev.window_spec.max_output_tokens.into_inner(),
        &next.window_spec.max_output_tokens.into_inner(),
    );
    push_diff(
        &mut out,
        "request_path",
        &prev.request_path.as_str(),
        &next.request_path.as_str(),
    );
    push_request_options_diff(&mut out, &prev.sampler_options, &next.sampler_options);
    push_eq_debug_diff(
        &mut out,
        "reasoning_config",
        &prev.reasoning_config,
        &next.reasoning_config,
    );
    diff_fields!(
        &mut out,
        prev,
        next,
        extra_headers,
        reasoning_effort,
        temperature,
        top_p,
        text_verbosity,
        service_tier,
        prompt_cache_key,
        store,
        user_id,
        container_id,
        hosted_tools,
        output_format,
        stop_sequences,
    );
    out
}

pub(super) fn diff_loop_config(
    prev: &AgentLoopConfig,
    next: &AgentLoopConfig,
) -> Vec<ConfigChange> {
    let mut out = Vec::new();
    diff_fields!(
        &mut out,
        prev,
        next,
        max_turns,
        stream_max_retries,
        overloaded_max_retries,
        retry_base_delay_ms,
        enable_non_streaming_fallback,
        doom_loop_max_retries,
        max_tokens_continuations,
        pause_turn_continuations,
        malformed_tool_retries,
        max_overflow_compact_passes,
        max_stop_continuations,
        emit_raw_frames,
        enable_streaming_tool_dispatch,
        sampler_event_channel_capacity,
    );
    out
}
