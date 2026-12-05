//! 请求零拷贝序列化、`SamplerRequest` 组装、响应空包精确二分与元数据回写。

use crate::{
    classifier::ClassifiedModelError,
    config::{ActiveModelConfig, AgentLoopConfig, OwnedHostedTool},
    error::LoopError,
};
use aelita_compaction::{ModelWindowSpec, ProjectedContext};
use aelita_events::ModelError;
use aelita_protocol_serialization::{
    HostedTool, InferenceConfig, ReasoningConfig, SerializationRequest, ToolDefSource, ToolsConfig,
    serialize_request_into,
};
use aelita_sampler::{
    CompletedResponse, HttpRequestSpec, ProtocolDecodeContext, RequestOptions, ResponseDecode,
    ResponseMode, ResponseModelMetadata, SamplerEvent, SamplerRequest,
};
use aelita_tools::{ToolModelProfile, TurnToolPlan};
use aelita_types::{
    anthropic::MessagesContentBlock,
    basic_types::ContentBlock,
    context::{Context, ConversationItem},
    id::{ContextWindow, DurationMs, MaxOutputTokens, RequestId, ToolName},
    prompt::SystemPrompt,
    protocol::{ReasoningEffort, StopReason, Usage},
};
use bytes::Bytes;
use smallvec::SmallVec;
use std::{borrow::Cow, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) enum SamplingMode {
    Stream,
    UnaryFallback { last_stream_error: Box<ModelError> },
}
impl SamplingMode {
    #[must_use]
    pub(crate) const fn is_stream(&self) -> bool {
        matches!(self, Self::Stream)
    }
}

#[derive(Debug)]
pub(crate) struct TurnAttemptFailure {
    pub(crate) request_id: RequestId,
    pub(crate) classified: ClassifiedModelError,
    pub(crate) sampling_usage: Option<Usage>,
    pub(crate) mode: SamplingMode,
    pub(crate) disable_doom_loop_abort: bool,
    pub(crate) force_disable_reasoning: bool,
    pub(crate) dispatched_tools_during_stream: usize,
    pub(crate) duration_ms: DurationMs,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn serialize_turn_request<D: ToolDefSource>(
    context: &Context,
    projected: ProjectedContext<'_>,
    active_model: &ActiveModelConfig,
    system_prompt: Option<&SystemPrompt>,
    plan: &TurnToolPlan<'_, D>,
    stream: bool,
    force_disable_reasoning: bool,
    body_capacity_hint: &mut usize,
) -> Result<Bytes, LoopError> {
    let owned_projected = match projected.items {
        Cow::Borrowed(_) => None,
        Cow::Owned(items) => Some(Context::from_conversations(items)),
    };
    let effective_ctx = owned_projected.as_ref().unwrap_or(context);

    let mut merged_hosted: SmallVec<[HostedTool<'_>; 4]> =
        SmallVec::with_capacity(plan.hosted_tools.len() + active_model.hosted_tools.len());
    merged_hosted.extend_from_slice(plan.hosted_tools);
    merged_hosted.extend(
        active_model
            .hosted_tools
            .iter()
            .map(OwnedHostedTool::as_borrowed),
    );

    let custom = plan.custom_tools.as_ref().map(|d| d as &dyn ToolDefSource);
    let has_tools = custom.is_some_and(|c| c.tool_len() > 0) || !merged_hosted.is_empty();
    let tools_cfg = (has_tools || plan.choice.is_some())
        .then(|| {
            ToolsConfig::try_new(
                custom,
                &merged_hosted,
                plan.choice.as_ref(),
                plan.parallel_tool_calls,
            )
            .map_err(|err| LoopError::InvalidConfig {
                detail: format!("invalid turn tools config: {err}"),
            })
        })
        .transpose()?;
    let stop_sequences = active_model
        .stop_sequences
        .as_ref()
        .map(|s| {
            s.try_as_borrowed().map_err(|err| LoopError::InvalidConfig {
                detail: format!("invalid stop_sequences: {err}"),
            })
        })
        .transpose()?;
    let output_format = active_model
        .output_format
        .as_ref()
        .map(|f| {
            f.try_as_borrowed().map_err(|err| LoopError::InvalidConfig {
                detail: format!("invalid output_format: {err}"),
            })
        })
        .transpose()?;
    let reasoning = if force_disable_reasoning {
        Some(ReasoningConfig::Disabled)
    } else {
        active_model.reasoning_config.or_else(|| {
            (active_model.reasoning_effort != ReasoningEffort::None)
                .then(|| ReasoningConfig::from_effort(active_model.reasoning_effort, None))
        })
    };

    let mut inference = InferenceConfig::new(
        &active_model.window_spec.model_id,
        active_model.window_spec.max_output_tokens,
    )
    .with_stream(stream)
    .with_endpoint_url(&active_model.window_spec.endpoint_url);
    macro_rules! set_opt { ($($val:expr => $m:ident),+ $(,)?) => { $(if let Some(v) = $val { inference = inference.$m(v); })+ }; }
    set_opt!(
        system_prompt => with_system, tools_cfg => with_tools, active_model.temperature => with_temperature,
        active_model.top_p => with_top_p, stop_sequences => with_stop_sequences, reasoning => with_reasoning,
        output_format.as_ref() => with_output_format, active_model.text_verbosity => with_text_verbosity,
        active_model.service_tier => with_service_tier, active_model.prompt_cache_key.as_deref() => with_prompt_cache_key,
        active_model.store => with_store, active_model.user_id.as_deref() => with_user_id,
        active_model.container_id.as_ref() => with_container_id,
    );

    let ser_req = SerializationRequest::new(effective_ctx, &inference);
    let mut buf = Vec::with_capacity(*body_capacity_hint);
    serialize_request_into(active_model.window_spec.protocol, &ser_req, &mut buf)
        .map_err(|source| LoopError::Serialization { source })?;
    *body_capacity_hint = buf.len().max(4096);
    Ok(Bytes::from(buf))
}

pub(crate) fn build_sampler_request(
    request_id: RequestId,
    active_model: &ActiveModelConfig,
    config: &AgentLoopConfig,
    body: Bytes,
    mode: &SamplingMode,
    disable_doom_loop_abort: bool,
    request_token: CancellationToken,
) -> (SamplerRequest, mpsc::Receiver<SamplerEvent>) {
    let (tx, rx) = mpsc::channel(config.sampler_event_channel_capacity);
    let payload = HttpRequestSpec {
        path: active_model.request_path.as_str().to_owned(),
        headers: active_model
            .extra_headers
            .iter()
            .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
            .collect(),
        body,
    };
    let mut options: RequestOptions = active_model.sampler_options.clone();
    options.response_mode = match mode {
        SamplingMode::Stream => ResponseMode::SseStream,
        SamplingMode::UnaryFallback { .. } => ResponseMode::UnaryBytes,
    };
    options.decode = ResponseDecode::Protocol(ProtocolDecodeContext {
        protocol: active_model.window_spec.protocol,
        model_id: active_model.window_spec.model_id.clone(),
        reasoning_effort: active_model.reasoning_effort,
    });
    options.cancel_token = Some(request_token);
    options.emit_raw_frames = config.emit_raw_frames;
    if disable_doom_loop_abort {
        options.doom_loop = None;
    }
    (
        SamplerRequest::with_options(
            request_id,
            Arc::clone(&active_model.endpoint),
            payload,
            tx,
            options,
        ),
        rx,
    )
}

pub(crate) fn apply_model_metadata(
    spec: &mut ModelWindowSpec,
    profile: &mut ToolModelProfile,
    metadata: &ResponseModelMetadata,
) {
    if let Some(cw) = metadata.context_window
        && let Ok(cw32) = u32::try_from(cw)
        && let Ok(valid) = ContextWindow::try_new(cw32)
    {
        (spec.context_window, profile.context_window) = (valid, cw);
        if spec.max_output_tokens.into_inner() > cw32
            && let Ok(c) = MaxOutputTokens::try_new(cw32)
        {
            spec.max_output_tokens = c;
        }
    }
    if let Some(max_out) = metadata.max_completion_tokens {
        let cw32 = spec.context_window.into_inner();
        if max_out <= cw32
            && let Ok(valid) = MaxOutputTokens::try_new(max_out)
        {
            spec.max_output_tokens = valid;
        } else if max_out > cw32 {
            tracing::warn!(
                max_completion_tokens = max_out,
                context_window = cw32,
                "ignoring model metadata max_completion_tokens exceeding context_window"
            );
        }
    }
}

#[must_use]
pub(crate) fn response_has_visible_output(resp: &CompletedResponse) -> bool {
    fn has_vis(item: &ConversationItem) -> bool {
        match item {
            ConversationItem::Assistant(a) => {
                a.content.iter().any(|b| match b {
                    ContentBlock::Text(t) => !t.as_str().trim().is_empty(),
                    ContentBlock::Thinking(_) | ContentBlock::RedactedThinking(_) => false,
                    _ => true,
                }) || a.messages_content.as_deref().is_some_and(|n| {
                    n.iter().any(|b| match b {
                        MessagesContentBlock::Text(t) => !t.text.trim().is_empty(),
                        MessagesContentBlock::Thinking(_)
                        | MessagesContentBlock::RedactedThinking(_) => false,
                        _ => true,
                    })
                })
            }
            ConversationItem::BackendToolCall(_)
            | ConversationItem::MessagesPause(_)
            | ConversationItem::Compaction(_) => true,
            ConversationItem::ResponsesOutput(h) => h.items.iter().any(has_vis),
            _ => false,
        }
    }
    resp.items.iter().any(has_vis)
}

#[must_use]
pub(crate) fn is_completely_empty_response(resp: &CompletedResponse) -> bool {
    resp.malformed_tool_calls.is_empty() && !resp.items.iter().any(item_has_meaningful_content)
}

fn item_has_meaningful_content(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Assistant(a) => {
            a.content.iter().any(|b| match b {
                ContentBlock::Text(t) => !t.as_str().trim().is_empty(),
                _ => true,
            }) || a.messages_content.as_ref().is_some_and(|n| {
                n.iter().any(|b| match b {
                    MessagesContentBlock::Text(t) => !t.text.trim().is_empty(),
                    _ => true,
                })
            })
        }
        ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::MessagesPause(_)
        | ConversationItem::Compaction(_) => true,
        ConversationItem::ResponsesOutput(h) => {
            h.items.iter().any(item_has_meaningful_content) || !h.output.is_empty()
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_) => false,
    }
}

#[must_use]
pub(crate) fn response_has_reasoning(resp: &CompletedResponse) -> bool {
    resp.items.iter().any(item_has_reasoning)
}

fn item_has_reasoning(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Reasoning(_) => true,
        ConversationItem::Assistant(a) => {
            a.content.iter().any(|b| {
                matches!(
                    b,
                    ContentBlock::Thinking(_) | ContentBlock::RedactedThinking(_)
                )
            }) || a.messages_content.as_ref().is_some_and(|n| {
                n.iter().any(|b| {
                    matches!(
                        b,
                        MessagesContentBlock::Thinking(_)
                            | MessagesContentBlock::RedactedThinking(_)
                    )
                })
            })
        }
        ConversationItem::ResponsesOutput(h) => h.items.iter().any(item_has_reasoning),
        _ => false,
    }
}

pub(crate) enum MalformedToolCheck<'a> {
    MaxTokensTruncated,
    MalformedArguments {
        tool_name: &'a ToolName,
        detail: &'a str,
    },
}

#[must_use]
pub(crate) fn inspect_malformed_tool_use(
    resp: &CompletedResponse,
) -> Option<MalformedToolCheck<'_>> {
    let m = resp.malformed_tool_calls.first()?;
    if resp.stop_reason == Some(StopReason::MaxTokens) {
        return Some(MalformedToolCheck::MaxTokensTruncated);
    }
    Some(MalformedToolCheck::MalformedArguments {
        tool_name: &m.tool_name,
        detail: m.detail.as_ref(),
    })
}
