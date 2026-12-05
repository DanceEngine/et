//! 从实际前后运行状态计算 `aelita_events::ConfigChange` 观测差异，避免由控制面调用方手工拼装事件结构。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch};
use aelita_events::ConfigChange;
use serde::Serialize;
use serde_json::{Value, json};

fn to_opt_value<T: Serialize>(value: &T) -> Option<Value> {
    match serde_json::to_value(value) {
        Ok(Value::Null) => None,
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(%err, "failed to serialize config diff value");
            None
        }
    }
}

fn push_diff<T: PartialEq + Serialize>(
    changes: &mut Vec<ConfigChange>,
    key: &'static str,
    prev: &T,
    next: &T,
) {
    if prev != next {
        changes.push(ConfigChange {
            key: Arc::from(key),
            previous: to_opt_value(prev),
            current: to_opt_value(next),
        });
    }
}

fn push_debug_diff<T: Debug>(
    changes: &mut Vec<ConfigChange>,
    key: &'static str,
    prev: &T,
    next: &T,
) {
    let prev_s = format!("{prev:?}");
    let next_s = format!("{next:?}");
    if prev_s != next_s {
        changes.push(ConfigChange {
            key: Arc::from(key),
            previous: Some(json!(prev_s)),
            current: Some(json!(next_s)),
        });
    }
}

pub(super) fn diff_inference_patch(
    current: &ActiveModelConfig,
    patch: &InferencePatch,
) -> Vec<ConfigChange> {
    let mut changes = Vec::new();
    if let Some(next) = patch.max_output_tokens {
        push_diff(
            &mut changes,
            "max_output_tokens",
            &current.window_spec.max_output_tokens.into_inner(),
            &next.into_inner(),
        );
    }
    if let Some(next) = patch.reasoning_effort {
        push_diff(&mut changes, "reasoning_effort", &current.reasoning_effort, &next);
    }
    if let Some(next) = &patch.reasoning_config {
        push_debug_diff(&mut changes, "reasoning_config", &current.reasoning_config, next);
    }
    if let Some(next) = patch.temperature {
        push_diff(&mut changes, "temperature", &current.temperature, &next);
    }
    if let Some(next) = patch.top_p {
        push_diff(&mut changes, "top_p", &current.top_p, &next);
    }
    if let Some(next) = patch.text_verbosity {
        push_debug_diff(&mut changes, "text_verbosity", &current.text_verbosity, &next);
    }
    if let Some(next) = patch.service_tier {
        push_debug_diff(&mut changes, "service_tier", &current.service_tier, &next);
    }
    if let Some(next) = &patch.prompt_cache_key {
        push_diff(&mut changes, "prompt_cache_key", &current.prompt_cache_key, next);
    }
    if let Some(next) = patch.store {
        push_diff(&mut changes, "store", &current.store, &next);
    }
    if let Some(next) = &patch.user_id {
        push_diff(&mut changes, "user_id", &current.user_id, next);
    }
    if let Some(next) = &patch.container_id {
        push_diff(&mut changes, "container_id", &current.container_id, next);
    }
    if let Some(next) = &patch.hosted_tools {
        push_diff(&mut changes, "hosted_tools", &current.hosted_tools, next);
    }
    if let Some(next) = &patch.output_format {
        push_diff(&mut changes, "output_format", &current.output_format, next);
    }
    if let Some(next) = &patch.stop_sequences {
        push_diff(&mut changes, "stop_sequences", &current.stop_sequences, next);
    }
    if let Some(next) = &patch.sampler_options {
        push_debug_diff(&mut changes, "sampler_options", &current.sampler_options, next);
    }
    changes
}

pub(super) fn diff_active_model(
    prev: &ActiveModelConfig,
    next: &ActiveModelConfig,
) -> Vec<ConfigChange> {
    let mut changes = Vec::new();
    push_diff(
        &mut changes,
        "model_id",
        &prev.window_spec.model_id.as_str(),
        &next.window_spec.model_id.as_str(),
    );
    push_diff(
        &mut changes,
        "protocol",
        &prev.window_spec.protocol,
        &next.window_spec.protocol,
    );
    push_diff(
        &mut changes,
        "endpoint_url",
        &prev.window_spec.endpoint_url.as_str(),
        &next.window_spec.endpoint_url.as_str(),
    );
    push_diff(
        &mut changes,
        "context_window",
        &prev.window_spec.context_window.into_inner(),
        &next.window_spec.context_window.into_inner(),
    );
    push_diff(
        &mut changes,
        "max_output_tokens",
        &prev.window_spec.max_output_tokens.into_inner(),
        &next.window_spec.max_output_tokens.into_inner(),
    );
    push_diff(
        &mut changes,
        "request_path",
        &prev.request_path.as_str(),
        &next.request_path.as_str(),
    );
    push_diff(
        &mut changes,
        "reasoning_effort",
        &prev.reasoning_effort,
        &next.reasoning_effort,
    );
    push_diff(&mut changes, "temperature", &prev.temperature, &next.temperature);
    push_diff(&mut changes, "top_p", &prev.top_p, &next.top_p);
    push_diff(&mut changes, "store", &prev.store, &next.store);
    push_diff(&mut changes, "user_id", &prev.user_id, &next.user_id);
    push_diff(
        &mut changes,
        "prompt_cache_key",
        &prev.prompt_cache_key,
        &next.prompt_cache_key,
    );
    push_diff(
        &mut changes,
        "container_id",
        &prev.container_id,
        &next.container_id,
    );
    changes
}

pub(super) fn diff_loop_config(
    prev: &AgentLoopConfig,
    next: &AgentLoopConfig,
) -> Vec<ConfigChange> {
    let mut changes = Vec::new();
    push_diff(&mut changes, "max_turns", &prev.max_turns, &next.max_turns);
    push_diff(
        &mut changes,
        "stream_max_retries",
        &prev.stream_max_retries,
        &next.stream_max_retries,
    );
    push_diff(
        &mut changes,
        "overloaded_max_retries",
        &prev.overloaded_max_retries,
        &next.overloaded_max_retries,
    );
    push_diff(
        &mut changes,
        "retry_base_delay_ms",
        &prev.retry_base_delay_ms,
        &next.retry_base_delay_ms,
    );
    push_diff(
        &mut changes,
        "enable_non_streaming_fallback",
        &prev.enable_non_streaming_fallback,
        &next.enable_non_streaming_fallback,
    );
    push_diff(
        &mut changes,
        "doom_loop_max_retries",
        &prev.doom_loop_max_retries,
        &next.doom_loop_max_retries,
    );
    push_diff(
        &mut changes,
        "max_tokens_continuations",
        &prev.max_tokens_continuations,
        &next.max_tokens_continuations,
    );
    push_diff(
        &mut changes,
        "pause_turn_continuations",
        &prev.pause_turn_continuations,
        &next.pause_turn_continuations,
    );
    push_diff(
        &mut changes,
        "malformed_tool_retries",
        &prev.malformed_tool_retries,
        &next.malformed_tool_retries,
    );
    push_diff(
        &mut changes,
        "max_overflow_compact_passes",
        &prev.max_overflow_compact_passes,
        &next.max_overflow_compact_passes,
    );
    push_diff(
        &mut changes,
        "max_stop_continuations",
        &prev.max_stop_continuations,
        &next.max_stop_continuations,
    );
    push_diff(
        &mut changes,
        "emit_raw_frames",
        &prev.emit_raw_frames,
        &next.emit_raw_frames,
    );
    push_diff(
        &mut changes,
        "enable_streaming_tool_dispatch",
        &prev.enable_streaming_tool_dispatch,
        &next.enable_streaming_tool_dispatch,
    );
    push_diff(
        &mut changes,
        "sampler_event_channel_capacity",
        &prev.sampler_event_channel_capacity,
        &next.sampler_event_channel_capacity,
    );
    changes
}
