//! 压缩请求与采样器的唯一交界。请求体、解码模式和路由取自同一组参数。

use std::future::pending;
use std::sync::Arc;
use std::time::Instant;
use tokio::time::sleep_until;

use aelita_protocol_serialization::{
    InferenceConfig, RequestMode, SerializationRequest, serialize_request_bytes,
};
use aelita_sampler::{
    CompletedMessage, DEFAULT_ANTHROPIC_VERSION, DeltaEvent, HttpRequestSpec,
    ProtocolDecodeContext, RequestId, ResponseDecode, ResponseMode, SamplerMailAddr,
    SamplerRequest, StreamEvent, TransportError,
};
use aelita_types::context::ConversationItem;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage};
use bytes::Bytes;
use tokio::sync::mpsc;

use crate::{CompactionError, CompactionRequest};

pub(super) struct Sampling<'a> {
    pub sampler: &'a SamplerMailAddr,
    pub request: &'a CompactionRequest<'a>,
    pub deadline: Option<Instant>,
    pub usage: &'a mut Usage,
}

impl<'a> Sampling<'a> {
    pub fn serialize(
        &self,
        items: &[ConversationItem],
        mut config: InferenceConfig<'a>,
        mode: RequestMode<'_>,
    ) -> Result<Bytes, CompactionError> {
        let request = self.request;
        config.stream = response_mode(request, mode) == ResponseMode::SseStream;
        config.system = request.system_prompt;
        config.endpoint_url = Some(&request.model.endpoint_url);
        config.prompt_cache_key = request.transport.prompt_cache_key.as_deref();
        let input = SerializationRequest::from_items(items, &config).with_mode(mode);
        Ok(serialize_request_bytes(request.model.protocol, &input)?)
    }

    /// 同一截止时间覆盖入队、收包和退避。丢弃 future 也会取消该次采样。
    pub async fn send(
        &mut self,
        body: Bytes,
        mode: RequestMode<'_>,
    ) -> Result<CompletedMessage, CompactionError> {
        let request = self.request;
        let transport = request.transport;
        let limit = request.model.effective_max_request_bytes();
        if body.len() as u64 > limit {
            return Err(TransportError::RequestTooLarge {
                actual_bytes: body.len() as u64,
                max_bytes: limit,
            }
            .into());
        }
        let mut options = transport.sampler_options.clone();
        options.response_mode = response_mode(request, mode);
        options.decode = ResponseDecode::Protocol(ProtocolDecodeContext::new(
            request.model.protocol,
            request.model.model_id.clone(),
            ReasoningEffort::None,
        ));
        let child = request.cancel.child_token();
        let _cancel_on_drop = child.clone().drop_guard();
        options.cancel_token = Some(child);
        options.emit_raw_frames = false;
        let mut headers = transport.extra_headers.clone();
        if request.model.protocol == ApiProtocol::AnthropicMessages
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("anthropic-version"))
        {
            headers.push(("anthropic-version".into(), DEFAULT_ANTHROPIC_VERSION.into()));
        }
        let (tx, mut rx) = mpsc::channel(64);
        let sampler_request = SamplerRequest::with_options(
            RequestId::now_v7(),
            Arc::clone(request.endpoint),
            HttpRequestSpec {
                path: request_path(request, mode),
                headers,
                body,
            },
            tx,
            options,
        );
        let mut received = None;
        let mut completed = None;
        let receive = async {
            self.sampler.submit(sampler_request).await?;
            while let Some(envelope) = rx.recv().await {
                match envelope.outcome {
                    Err(failure) => {
                        received = failure
                            .received_usage
                            .or(failure.error.received_usage())
                            .or(received);
                        return Err(failure.error.into());
                    }
                    Ok(StreamEvent::Message(message)) => {
                        received = message.usage.or(received);
                        completed = Some(message);
                    }
                    Ok(StreamEvent::Delta(DeltaEvent::Usage(usage))) => received = Some(usage),
                    Ok(StreamEvent::StreamEnded(_)) => {
                        let message = completed.ok_or(CompactionError::IncompleteResponse)?;
                        if message.stop_reason == Some(StopReason::MaxTokens) {
                            return Err(CompactionError::OutputLimit);
                        }
                        if !message.complete || message.stop_reason.is_none() {
                            return Err(CompactionError::IncompleteResponse);
                        }
                        return Ok(message);
                    }
                    // 中间内容、指标和重试通知都不代表摘要已完成。
                    Ok(
                        StreamEvent::StreamStarted(_)
                        | StreamEvent::ModelMetadata(_)
                        | StreamEvent::FirstToken(_)
                        | StreamEvent::ContentBlock(_)
                        | StreamEvent::Delta(_)
                        | StreamEvent::Retrying(_)
                        | StreamEvent::DoomLoopSignals(_)
                        | StreamEvent::RawSse(_)
                        | StreamEvent::RawBody(_),
                    ) => continue,
                }
            }
            Err(CompactionError::IncompleteResponse)
        };
        let result = tokio::select! {
            biased;
            () = request.cancel.cancelled() => Err(CompactionError::Cancelled),
            () = wait_deadline(self.deadline) => Err(CompactionError::Timeout),
            result = receive => result,
        };
        match received {
            Some(usage) => *self.usage += usage,
            None => {
                // 该次采样没有返回计费信息。
            }
        }
        result
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(end) => sleep_until(end.into()).await,
        None => pending().await,
    }
}

fn response_mode(request: &CompactionRequest<'_>, mode: RequestMode<'_>) -> ResponseMode {
    match mode {
        RequestMode::Compact if request.model.protocol == ApiProtocol::OpenAiResponses => {
            ResponseMode::UnaryBytes
        }
        RequestMode::Standard
        | RequestMode::Compact
        | RequestMode::CompactTrigger
        | RequestMode::WebSocket(_) => request.transport.sampler_options.response_mode,
    }
}

fn request_path(request: &CompactionRequest<'_>, mode: RequestMode<'_>) -> String {
    let default_path = match request.model.protocol {
        ApiProtocol::OpenAiChatCompletions => "/v1/chat/completions",
        ApiProtocol::OpenAiResponses => "/v1/responses",
        ApiProtocol::AnthropicMessages => "/v1/messages",
    };
    let path = request
        .transport
        .request_path
        .as_deref()
        .unwrap_or(default_path);
    let RequestMode::Compact = mode else {
        return path.to_owned();
    };
    if request.model.protocol != ApiProtocol::OpenAiResponses {
        return path.to_owned();
    }
    let (route, query) = path.split_at(path.find('?').unwrap_or(path.len()));
    let route = route.trim_end_matches('/');
    if route.ends_with("/compact") {
        format!("{route}{query}")
    } else {
        format!("{route}/compact{query}")
    }
}
