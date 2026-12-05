//! 请求零拷贝序列化、`SamplerRequest` 组装、响应空包精确二分与元数据回写。

use std::borrow::Cow;
use std::sync::Arc;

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
use aelita_types::anthropic::MessagesContentBlock;
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{ContextWindow, DurationMs, MaxOutputTokens, RequestId, ToolName};
use aelita_types::prompt::SystemPrompt;
use aelita_types::protocol::{ReasoningEffort, StopReason, Usage};
use bytes::Bytes;
use smallvec::SmallVec;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::classifier::ClassifiedModelError;
use crate::config::{ActiveModelConfig, AgentLoopConfig, OwnedHostedTool};
use crate::error::LoopError;

/// 本次采样请求的响应读取模式。
#[derive(Debug)]
pub(crate) enum SamplingMode {
    /// 常规 SSE 流式采样。
    Stream,
    /// 流式重试耗尽后的非流式整包回退（`ResponseMode::UnaryBytes`），按值携带末次流式错误以便双侧归因。
    UnaryFallback { last_stream_error: Box<ModelError> },
}

impl SamplingMode {
    #[must_use]
    pub(crate) const fn is_stream(&self) -> bool {
        matches!(self, Self::Stream)
    }
}

/// 单次采样尝试的可恢复语义失败载荷（交由外层 `recovery.rs` 决策）。
#[derive(Debug)]
pub(crate) struct TurnAttemptFailure {
    pub(crate) request_id: RequestId,
    pub(crate) classified: ClassifiedModelError,
    pub(crate) sampling_usage: Option<Usage>,
    pub(crate) mode: SamplingMode,
    pub(crate) duration_ms: DurationMs,
}

/// 将只读投影视图、工具规划与当前模型配置直写至容量预估缓冲区并零拷贝转为 `Bytes`。
pub(crate) fn serialize_turn_request<D: ToolDefSource>(
    context: &Context,
    projected: ProjectedContext<'_>,
    active_model: &ActiveModelConfig,
    system_prompt: Option<&SystemPrompt>,
    plan: &TurnToolPlan<'_, D>,
    stream: bool,
    body_capacity_hint: &mut usize,
) -> Result<Bytes, LoopError> {
    let owned_projected_ctx: Option<Context> = match projected.items {
        Cow::Borrowed(_) => None,
        Cow::Owned(items) => Some(Context::from_conversations(items)),
    };
    let effective_ctx: &Context = match owned_projected_ctx.as_ref() {
        Some(ctx) => ctx,
        None => context,
    };

    let mut merged_hosted: SmallVec<[HostedTool<'_>; 4]> =
        SmallVec::with_capacity(plan.hosted_tools.len() + active_model.hosted_tools.len());
    merged_hosted.extend_from_slice(plan.hosted_tools);
    merged_hosted.extend(
        active_model
            .hosted_tools
            .iter()
            .map(OwnedHostedTool::as_borrowed),
    );

    let custom: Option<&dyn ToolDefSource> = plan
        .custom_tools
        .as_ref()
        .map(|defs| defs as &dyn ToolDefSource);
    let has_any_tools = custom.is_some_and(|c| c.tool_len() > 0) || !merged_hosted.is_empty();
    let tools_cfg = if has_any_tools || plan.choice.is_some() {
        Some(
            ToolsConfig::try_new(
                custom,
                &merged_hosted,
                plan.choice.as_ref(),
                plan.parallel_tool_calls,
            )
            .map_err(|err| LoopError::InvalidConfig {
                detail: format!("invalid turn tools config: {err}"),
            })?,
        )
    } else {
        None
    };

    let stop_sequences = match active_model.stop_sequences.as_ref() {
        Some(stops) => Some(stops.try_as_borrowed().map_err(|err| {
            LoopError::InvalidConfig {
                detail: format!("invalid stop_sequences: {err}"),
            }
        })?),
        None => None,
    };

    let output_format = match active_model.output_format.as_ref() {
        Some(fmt) => Some(
            fmt.try_as_borrowed()
                .map_err(|err| LoopError::InvalidConfig {
                    detail: format!("invalid output_format: {err}"),
                })?,
        ),
        None => None,
    };

    let reasoning = active_model.reasoning_config.or_else(|| {
        (active_model.reasoning_effort != ReasoningEffort::None)
            .then(|| ReasoningConfig::from_effort(active_model.reasoning_effort, None))
    });

    let mut inference = InferenceConfig::new(
        &active_model.window_spec.model_id,
        active_model.window_spec.max_output_tokens,
    )
    .with_stream(stream)
    .with_endpoint_url(&active_model.window_spec.endpoint_url);

    if let Some(sp) = system_prompt {
        inference = inference.with_system(sp);
    }
    if let Some(tools) = tools_cfg {
        inference = inference.with_tools(tools);
    }
    if let Some(temp) = active_model.temperature {
        inference = inference.with_temperature(temp);
    }
    if let Some(top_p) = active_model.top_p {
        inference = inference.with_top_p(top_p);
    }
    if let Some(stops) = stop_sequences {
        inference = inference.with_stop_sequences(stops);
    }
    if let Some(rc) = reasoning {
        inference = inference.with_reasoning(rc);
    }
    if let Some(ref fmt) = output_format {
        inference = inference.with_output_format(fmt);
    }
    if let Some(verbosity) = active_model.text_verbosity {
        inference = inference.with_text_verbosity(verbosity);
    }
    if let Some(tier) = active_model.service_tier {
        inference = inference.with_service_tier(tier);
    }
    if let Some(key) = active_model.prompt_cache_key.as_deref() {
        inference = inference.with_prompt_cache_key(key);
    }
    if let Some(store) = active_model.store {
        inference = inference.with_store(store);
    }
    if let Some(uid) = active_model.user_id.as_deref() {
        inference = inference.with_user_id(uid);
    }
    if let Some(ref cid) = active_model.container_id {
        inference = inference.with_container_id(cid);
    }

    let ser_req = SerializationRequest::new(effective_ctx, &inference);
    let mut buf = Vec::with_capacity(*body_capacity_hint);
    serialize_request_into(active_model.window_spec.protocol, &ser_req, &mut buf)
        .map_err(|source| LoopError::Serialization { source })?;
    *body_capacity_hint = buf.len().max(4096);

    Ok(Bytes::from(buf))
}

/// 组装发往 `SamplerMailAddr` 的完整 [`SamplerRequest`] 与单请求有界事件通道。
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

    let headers = active_model
        .extra_headers
        .iter()
        .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
        .collect();

    let payload = HttpRequestSpec {
        path: active_model.request_path.as_str().to_owned(),
        headers,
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
    if disable_doom_loop_abort {
        options.doom_loop = None;
    }

    let request = SamplerRequest::with_options(
        request_id,
        Arc::clone(&active_model.endpoint),
        payload,
        tx,
        options,
    );
    (request, rx)
}

/// 将上游响应头回报的真实窗口容量与最大输出上限实时回写至当轮激活配置。
pub(crate) fn apply_model_metadata(
    spec: &mut ModelWindowSpec,
    profile: &mut ToolModelProfile,
    metadata: &ResponseModelMetadata,
) {
    if let Some(cw) = metadata.context_window
        && let Ok(cw32) = u32::try_from(cw)
        && let Ok(valid_cw) = ContextWindow::try_new(cw32)
    {
        spec.context_window = valid_cw;
        profile.context_window = cw;
    }
    if let Some(max_out) = metadata.max_completion_tokens
        && let Ok(valid_max) = MaxOutputTokens::try_new(max_out)
    {
        spec.max_output_tokens = valid_max;
    }
}

/// 精确二分「彻底空包」与「纯思考/有实质块回复」：
///
/// 仅当响应内无任何畸形/截断工具调用记录、无任何非空可见正文、无思考/推理块（含脱敏/加密思考）、
/// 无工具调用、无拒答块、无后端托管工具块、且无 `MessagesPause` / `Compaction` 条目时返回 `true`。
/// **纯思考回复必须返回 `false`**（如实写入 `Context`，保留已付费思考链）；
/// **仅含截断/畸形工具调用的响应也必须返回 `false`**（交由 `inspect_malformed_tool_use` 分类为 `MaxTokensToolCut` / `MalformedToolArguments`）。
#[must_use]
pub(crate) fn is_completely_empty_response(resp: &CompletedResponse) -> bool {
    resp.malformed_tool_calls.is_empty() && !resp.items.iter().any(item_has_meaningful_content)
}

fn item_has_meaningful_content(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Assistant(assistant) => {
            for block in &assistant.content {
                match block {
                    ContentBlock::Text(text) if !text.as_str().trim().is_empty() => return true,
                    ContentBlock::Text(_) => {}
                    ContentBlock::Image(_)
                    | ContentBlock::Audio(_)
                    | ContentBlock::Video(_)
                    | ContentBlock::File(_)
                    | ContentBlock::Thinking(_)
                    | ContentBlock::RedactedThinking(_)
                    | ContentBlock::ToolUse(_)
                    | ContentBlock::ToolResult(_)
                    | ContentBlock::Refusal(_)
                    | ContentBlock::Compaction(_) => return true,
                }
            }
            if let Some(native) = assistant.messages_content.as_ref() {
                for block in native.iter() {
                    match block {
                        MessagesContentBlock::Text(t) if !t.text.trim().is_empty() => return true,
                        MessagesContentBlock::Text(_) => {}
                        _ => return true,
                    }
                }
            }
            false
        }
        ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::MessagesPause(_)
        | ConversationItem::Compaction(_) => true,
        ConversationItem::ResponsesOutput(history) => {
            history.items.iter().any(item_has_meaningful_content) || !history.output.is_empty()
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_) => false,
    }
}

/// 零分配判断完整响应是否包含任何思考/推理块（供 `CompactionState::on_model_response_ok` 使用）。
#[must_use]
pub(crate) fn response_has_reasoning(resp: &CompletedResponse) -> bool {
    resp.items.iter().any(item_has_reasoning)
}

fn item_has_reasoning(item: &ConversationItem) -> bool {
    match item {
        ConversationItem::Reasoning(_) => true,
        ConversationItem::Assistant(assistant) => {
            assistant.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking(_) | ContentBlock::RedactedThinking(_)
                )
            }) || assistant.messages_content.as_ref().is_some_and(|native| {
                native.iter().any(|block| {
                    matches!(
                        block,
                        MessagesContentBlock::Thinking(_)
                            | MessagesContentBlock::RedactedThinking(_)
                    )
                })
            })
        }
        ConversationItem::ResponsesOutput(history) => {
            history.items.iter().any(item_has_reasoning)
        }
        ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::MessagesPause(_)
        | ConversationItem::Compaction(_) => false,
    }
}

/// 响应内工具参数 JSON 完整性检查结果（零二次解析、零字符串退化）。
pub(crate) enum MalformedToolCheck<'a> {
    /// `MaxTokens` 截断导致工具参数 JSON 残缺（走 `MaxTokensToolCut`，绝不写入残缺 `ToolUse`）。
    MaxTokensTruncated,
    /// 非截断场景下的工具参数 JSON 畸形（走 `MalformedToolArguments` 反馈模型自纠，保留强类型 `ToolName`）。
    MalformedArguments {
        tool_name: &'a ToolName,
        detail: &'a str,
    },
}

/// O(1) 读取协议解码器单遍解析产出的 `malformed_tool_calls`，零 `serde_json::from_str` 重解析。
#[must_use]
pub(crate) fn inspect_malformed_tool_use(
    resp: &CompletedResponse,
) -> Option<MalformedToolCheck<'_>> {
    let malformed = resp.malformed_tool_calls.first()?;
    if resp.stop_reason == Some(StopReason::MaxTokens) {
        return Some(MalformedToolCheck::MaxTokensTruncated);
    }
    Some(MalformedToolCheck::MalformedArguments {
        tool_name: &malformed.tool_name,
        detail: malformed.detail.as_ref(),
    })
}
