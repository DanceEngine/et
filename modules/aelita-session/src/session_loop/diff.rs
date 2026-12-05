//! 从实际前后运行状态计算 `aelita_events::ConfigChange` 观测差异，穷举解构编译期防漏字段且脱敏凭据。

use std::fmt::Debug;
use std::sync::Arc;

use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch};
use aelita_compaction::ModelWindowSpec;
use aelita_events::ConfigChange;
use aelita_sampler::{CredentialSource, Endpoint, RequestOptions};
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
    let RequestOptions {
        response_mode,
        decode,
        compression,
        max_request_bytes,
        retry_policy,
        timeouts,
        doom_loop,
        cancel_token,
        raw_frame_classifier,
        emit_raw_frames,
    } = a;
    *response_mode == b.response_mode
        && *decode == b.decode
        && *compression == b.compression
        && *max_request_bytes == b.max_request_bytes
        && *retry_policy == b.retry_policy
        && *timeouts == b.timeouts
        && *doom_loop == b.doom_loop
        && cancel_token.is_some() == b.cancel_token.is_some()
        && raw_frame_classifier.is_some() == b.raw_frame_classifier.is_some()
        && *emit_raw_frames == b.emit_raw_frames
}

fn credential_eq(a: &CredentialSource, b: &CredentialSource) -> bool {
    match (a, b) {
        (CredentialSource::None, CredentialSource::None) => true,
        (CredentialSource::Static(x), CredentialSource::Static(y)) => x == y,
        (CredentialSource::Dynamic(x), CredentialSource::Dynamic(y)) => x.same_channel(y),
        _ => false,
    }
}

fn endpoint_eq(a: &Arc<Endpoint>, b: &Arc<Endpoint>) -> bool {
    if Arc::ptr_eq(a, b) {
        return true;
    }
    let Endpoint {
        base_url,
        query_params,
        auth_scheme,
        credential,
        mtls,
        force_http1,
        default_headers,
    } = a.as_ref();
    *base_url == b.base_url
        && *query_params == b.query_params
        && *auth_scheme == b.auth_scheme
        && credential_eq(credential, &b.credential)
        && match (mtls, &b.mtls) {
            (None, None) => true,
            (Some(x), Some(y)) => Arc::ptr_eq(x, y),
            _ => false,
        }
        && *force_http1 == b.force_http1
        && *default_headers == b.default_headers
}

fn push_endpoint_diff(out: &mut Vec<ConfigChange>, prev: &Arc<Endpoint>, next: &Arc<Endpoint>) {
    if !endpoint_eq(prev, next) {
        let redact = |e: &Endpoint| Value::String(format!("{} ({:?})", e.base_url.as_str(), e.auth_scheme));
        out.push(ConfigChange {
            key: Arc::from("endpoint"),
            previous: Some(redact(prev)),
            current: Some(redact(next)),
        });
    }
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

macro_rules! diff_vars {
    ($out:expr, $( ($key:expr, $p:expr, $n:expr) ),+ $(,)?) => {
        $( push_diff($out, $key, $p, $n); )+
    };
}

macro_rules! diff_opt_vars {
    ($out:expr, $( ($key:expr, $cur:expr, $opt:expr) ),+ $(,)?) => {
        $( if let Some(next) = $opt { push_diff($out, $key, $cur, next); } )+
    };
}

pub(super) fn diff_inference_patch(
    cur: &ActiveModelConfig,
    patch: &InferencePatch,
) -> Vec<ConfigChange> {
    let InferencePatch {
        max_output_tokens,
        reasoning_effort,
        reasoning_config,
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
        sampler_options,
    } = patch;
    let mut out = Vec::new();
    if let Some(next) = max_output_tokens {
        push_diff(
            &mut out,
            "max_output_tokens",
            &cur.window_spec.max_output_tokens.into_inner(),
            &next.into_inner(),
        );
    }
    if let Some(next) = reasoning_config {
        push_eq_debug_diff(&mut out, "reasoning_config", &cur.reasoning_config, next);
    }
    if let Some(next) = sampler_options {
        push_request_options_diff(&mut out, &cur.sampler_options, next);
    }
    diff_opt_vars!(
        &mut out,
        ("reasoning_effort", &cur.reasoning_effort, reasoning_effort),
        ("temperature", &cur.temperature, temperature),
        ("top_p", &cur.top_p, top_p),
        ("text_verbosity", &cur.text_verbosity, text_verbosity),
        ("service_tier", &cur.service_tier, service_tier),
        ("prompt_cache_key", &cur.prompt_cache_key, prompt_cache_key),
        ("store", &cur.store, store),
        ("user_id", &cur.user_id, user_id),
        ("container_id", &cur.container_id, container_id),
        ("hosted_tools", &cur.hosted_tools, hosted_tools),
        ("output_format", &cur.output_format, output_format),
        ("stop_sequences", &cur.stop_sequences, stop_sequences),
    );
    out
}

pub(super) fn diff_active_model(
    prev: &ActiveModelConfig,
    next: &ActiveModelConfig,
) -> Vec<ConfigChange> {
    let ActiveModelConfig {
        window_spec:
            ModelWindowSpec {
                model_id,
                protocol,
                endpoint_url,
                context_window,
                max_output_tokens,
                bytes_per_token,
                native_compaction,
                supports_vision,
                max_request_bytes,
                compaction_hash,
            },
        tool_profile,
        endpoint,
        request_path,
        extra_headers,
        sampler_options,
        reasoning_effort,
        reasoning_config,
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
    } = prev;
    let nw = &next.window_spec;
    let mut out = Vec::new();
    diff_vars!(
        &mut out,
        ("model_id", &model_id.as_str(), &nw.model_id.as_str()),
        ("protocol", protocol, &nw.protocol),
        ("endpoint_url", &endpoint_url.as_str(), &nw.endpoint_url.as_str()),
        ("context_window", &context_window.into_inner(), &nw.context_window.into_inner()),
        ("max_output_tokens", &max_output_tokens.into_inner(), &nw.max_output_tokens.into_inner()),
        ("bytes_per_token", bytes_per_token, &nw.bytes_per_token),
        ("native_compaction", native_compaction, &nw.native_compaction),
        ("supports_vision", supports_vision, &nw.supports_vision),
        ("max_request_bytes", max_request_bytes, &nw.max_request_bytes),
        ("compaction_hash", compaction_hash, &nw.compaction_hash),
        ("request_path", &request_path.as_str(), &next.request_path.as_str()),
        ("extra_headers", extra_headers, &next.extra_headers),
        ("reasoning_effort", reasoning_effort, &next.reasoning_effort),
        ("temperature", temperature, &next.temperature),
        ("top_p", top_p, &next.top_p),
        ("text_verbosity", text_verbosity, &next.text_verbosity),
        ("service_tier", service_tier, &next.service_tier),
        ("prompt_cache_key", prompt_cache_key, &next.prompt_cache_key),
        ("store", store, &next.store),
        ("user_id", user_id, &next.user_id),
        ("container_id", container_id, &next.container_id),
        ("hosted_tools", hosted_tools, &next.hosted_tools),
        ("output_format", output_format, &next.output_format),
        ("stop_sequences", stop_sequences, &next.stop_sequences),
    );
    push_eq_debug_diff(&mut out, "tool_profile", tool_profile, &next.tool_profile);
    push_endpoint_diff(&mut out, endpoint, &next.endpoint);
    push_request_options_diff(&mut out, sampler_options, &next.sampler_options);
    push_eq_debug_diff(&mut out, "reasoning_config", reasoning_config, &next.reasoning_config);
    out
}

pub(super) fn diff_loop_config(
    prev: &AgentLoopConfig,
    next: &AgentLoopConfig,
) -> Vec<ConfigChange> {
    let AgentLoopConfig {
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
    } = prev;
    let mut out = Vec::new();
    diff_vars!(
        &mut out,
        ("max_turns", max_turns, &next.max_turns),
        ("stream_max_retries", stream_max_retries, &next.stream_max_retries),
        ("overloaded_max_retries", overloaded_max_retries, &next.overloaded_max_retries),
        ("retry_base_delay_ms", retry_base_delay_ms, &next.retry_base_delay_ms),
        ("enable_non_streaming_fallback", enable_non_streaming_fallback, &next.enable_non_streaming_fallback),
        ("doom_loop_max_retries", doom_loop_max_retries, &next.doom_loop_max_retries),
        ("max_tokens_continuations", max_tokens_continuations, &next.max_tokens_continuations),
        ("pause_turn_continuations", pause_turn_continuations, &next.pause_turn_continuations),
        ("malformed_tool_retries", malformed_tool_retries, &next.malformed_tool_retries),
        ("max_overflow_compact_passes", max_overflow_compact_passes, &next.max_overflow_compact_passes),
        ("max_stop_continuations", max_stop_continuations, &next.max_stop_continuations),
        ("emit_raw_frames", emit_raw_frames, &next.emit_raw_frames),
        ("enable_streaming_tool_dispatch", enable_streaming_tool_dispatch, &next.enable_streaming_tool_dispatch),
        ("sampler_event_channel_capacity", sampler_event_channel_capacity, &next.sampler_event_channel_capacity),
    );
    out
}
