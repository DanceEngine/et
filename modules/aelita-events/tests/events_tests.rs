//! 通过公开观测通道验证真实录制中的回复、引用和工具调用，以及采样器实际产生的错误。

use std::error::Error;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_events::{
    Annotation, CanonicalErrorKind, CompletedMessage, Decision, DeltaEvent, Event, ModelError,
    Sampling, StreamEvent, ToolCall, ToolPermissionDecided, ToolPosition, TurnFailure,
    UnaryResponse, emit_observation, observation_channel,
};
use aelita_permission::{AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionSession};
use aelita_sampler::{
    AttemptNumber, AuthScheme, CredentialSource, Endpoint, EndpointUrl, HttpRequestSpec,
    LatencyTracker, MaxRequestBytes, ModelMetadata, ProtocolDecodeContext, RawBodyEvent,
    RequestOptions, SamplerActor, SamplerActorConfig, SamplerRequest, StreamContentBlock,
    StreamEnded, StreamStarted, TransportError, UrlCitation,
};
use aelita_tools::ToolRegistry;
use aelita_types::basic_types::{ContentBlock, ToolDenialSource, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem};
use aelita_types::id::{
    ChannelCapacity, DurationMs, HttpStatusCode, ModelId, ProviderMessageId, RequestId, ResponseId,
    Timestamp, TurnIndex,
};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, StopReason, Usage};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// 只在读取仓内原始录制时解析 JSON，通道收发的都是原生类型。
fn recording(name: &str) -> TestResult<Value> {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))?;
    records
        .into_iter()
        .find(|record| record.get("name").and_then(Value::as_str) == Some(name))
        .ok_or_else(|| format!("找不到录制 {name}").into())
}

fn field<'a>(value: &'a Value, path: &str) -> TestResult<&'a str> {
    value
        .pointer(path)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("录制缺少文本字段 {path}").into())
}

fn recorded_tool_call() -> TestResult<ToolUse> {
    let line = include_str!("../../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl")
        .lines()
        .next()
        .ok_or("缺少真实工具调用")?;
    Ok(serde_json::from_str(line)?)
}

/// 用录制的非流式响应验证入队顺序和正文。延迟统计测量本地读取录制的过程。
#[tokio::test]
async fn unary_without_deltas_preserves_metadata_reply_and_end() -> TestResult {
    let mut latency = LatencyTracker::new(DurationMs::new(0));
    latency.begin_attempt();
    latency.mark_request_built();
    let record = recording("annotations_unary_non_ascii")?;
    let status = HttpStatusCode::deserialize(record.get("status").ok_or("缺少响应状态")?)?;
    let processing = field(&record, "/openai_processing_ms/0")?;
    let headers_ms = latency.mark_headers_received();
    let response = record.get("response").ok_or("缺少响应")?;
    let text = field(response, "/choices/0/message/content")?;
    let model = ModelId::try_new(Arc::from(field(response, "/model")?))?;
    let created = response
        .get("created")
        .and_then(Value::as_i64)
        .ok_or("缺少时间")?;
    let provider_id = field(response, "/id")?;
    let timestamp = Timestamp::new(created * 1000);
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        timestamp,
        model,
        ReasoningEffort::None,
        vec![ContentBlock::text(text, None)],
    )
    .with_provider_id(ProviderMessageId::try_new(provider_id.to_owned())?);
    let usage = Usage::deserialize(response.get("usage").ok_or("缺少用量")?)?;
    let message = CompletedMessage {
        id: Some(ProviderMessageId::try_new(provider_id.to_owned())?),
        messages: vec![assistant],
        complete: field(response, "/choices/0/finish_reason")? == "stop",
        stop_reason: Some(StopReason::EndTurn),
        stop_sequence: None,
        usage: Some(usage),
    };
    assert!(latency.record_content_frame());
    let metrics = latency.finish(Instant::now());
    let response = UnaryResponse {
        started: StreamStarted {
            status,
            headers: vec![("openai-processing-ms".into(), processing.to_owned())],
            started_at: timestamp,
            queue_wait_ms: metrics.queue_wait_ms,
            response_headers_ms: headers_ms,
            attempt: AttemptNumber::first(),
        },
        metadata: Some(ModelMetadata {
            model_id: Some(ModelId::try_new(Arc::from(field(response, "/model")?))?),
            model_fingerprint: None,
            context_window: None,
            max_completion_tokens: None,
            models_etag: None,
        }),
        message,
        ended: StreamEnded {
            ended_at: Timestamp::new(
                timestamp.into_inner() + i64::try_from(metrics.time_to_last_byte_ms.into_inner())?,
            ),
            metrics: Box::new(metrics),
            doom_loop_signals: Vec::new(),
        },
    };
    let turn = TurnIndex::new(0);
    let request_id = RequestId::now_v7();
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1)?);
    let mut received = Vec::new();
    for sample in Sampling::from_unary(turn, request_id, Ok(response)) {
        let event = Event::Sampler(sample);
        assert!(event.is_persistable());
        emit_observation(&tx, event).await?;
        let Some(Event::Sampler(sample)) = rx.recv().await else {
            return Err("未收到采样事件".into());
        };
        assert_eq!(sample.turn, turn);
        assert_eq!(sample.envelope.request_id, request_id);
        received.push(sample.envelope.outcome.map_err(|failure| failure.error)?);
    }
    drop(tx);
    let Ok(
        [
            StreamEvent::StreamStarted(started),
            StreamEvent::ModelMetadata(metadata),
            StreamEvent::Message(message),
            StreamEvent::StreamEnded(ended),
        ],
    ) = <[_; 4]>::try_from(received)
    else {
        return Err("非流式采样事件数量或顺序错误".into());
    };
    assert_eq!(started.status, status);
    assert_eq!(
        started.headers.first().map(|header| header.1.as_str()),
        Some(processing)
    );
    assert_eq!(
        metadata.model_id.as_ref(),
        message.messages.first().map(|item| &item.model_id)
    );
    assert_eq!(ended.metrics.frame_count, 1);
    assert!(message.complete);
    assert_eq!(message.usage, Some(usage));
    assert_eq!(
        message.id.as_ref().map(ProviderMessageId::as_str),
        Some(provider_id)
    );
    let mut history = message
        .messages
        .into_iter()
        .map(ConversationItem::Assistant);
    assert_eq!(history.next().ok_or("缺少回复")?.text_content(), text);
    assert!(history.next().is_none());
    assert!(rx.recv().await.is_none());
    Ok(())
}

/// 引用是独立的展示增量，事件库不解析 URL、不合并内容，也不额外产生消息。
#[tokio::test]
async fn citation_delta_keeps_recorded_offsets_and_url() -> TestResult {
    let record = recording("annotations_stream")?;
    let citation = record
        .pointer("/chunks/2/choices/0/delta/annotations/0/url_citation")
        .ok_or("录制缺少网页标注")?;
    let start = u32::try_from(
        citation
            .get("start_index")
            .and_then(Value::as_u64)
            .ok_or("缺少起点")?,
    )?;
    let end = u32::try_from(
        citation
            .get("end_index")
            .and_then(Value::as_u64)
            .ok_or("缺少终点")?,
    )?;
    let url = field(citation, "/url")?;
    let title = field(citation, "/title")?;
    let delta = DeltaEvent::AnnotationDelta(Annotation::UrlCitation(UrlCitation {
        url: url.to_owned(),
        title: Some(title.to_owned()),
        start_index: Some(start),
        end_index: Some(end),
        cited_text: None,
    }));
    let sample = Sampling::from_stream(
        TurnIndex::new(0),
        RequestId::now_v7(),
        Ok(StreamEvent::Delta(delta)),
    );
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1)?);
    let event = Event::Sampler(sample);
    assert!(!event.is_persistable());
    emit_observation(&tx, event).await?;
    drop(tx);
    let Some(Event::Sampler(sample)) = rx.recv().await else {
        return Err("未收到采样事件".into());
    };
    let Ok(StreamEvent::Delta(DeltaEvent::AnnotationDelta(Annotation::UrlCitation(received)))) =
        sample.envelope.outcome
    else {
        return Err("网页标注被丢弃或改写".into());
    };
    assert_eq!(received.url, url);
    assert_eq!(received.title.as_deref(), Some(title));
    assert_eq!(
        (received.start_index, received.end_index),
        (Some(start), Some(end))
    );
    assert!(rx.recv().await.is_none());
    Ok(())
}

/// 容量只有一个槽。先收到模型提出的调用，再收到本地准备通知，消费者按请求关联。
#[tokio::test]
async fn full_channel_preserves_the_tool_block_before_admission() -> TestResult {
    let position = ToolPosition {
        turn: TurnIndex::new(0),
        request_id: RequestId::now_v7(),
        order: 0,
    };
    let block = StreamContentBlock {
        index: 0,
        block: ContentBlock::ToolUse(recorded_tool_call()?),
    };
    let event = Event::Sampler(Sampling::from_stream(
        position.turn,
        position.request_id,
        Ok(StreamEvent::ContentBlock(block)),
    ));
    assert!(event.is_persistable());
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1)?);
    emit_observation(&tx, event).await?;
    let prepared = Event::ToolCallPrepared(ToolCall {
        position,
        call: recorded_tool_call()?,
    });
    let send = emit_observation(&tx, prepared);
    tokio::pin!(send);
    let first = tokio::select! {
        biased;
        result = &mut send => return Err(format!("通道已满时发送提前结束 {result:?}").into()),
        first = rx.recv() => first,
    };
    let Some(Event::Sampler(sample)) = first else {
        return Err("未先收到采样块".into());
    };
    let Ok(StreamEvent::ContentBlock(StreamContentBlock {
        block: ContentBlock::ToolUse(proposed),
        ..
    })) = sample.envelope.outcome
    else {
        return Err("采样块缺少工具调用".into());
    };
    send.await?;
    let Some(Event::ToolCallPrepared(prepared)) = rx.recv().await else {
        return Err("未收到调用准备通知".into());
    };
    assert_eq!(prepared.position, position);
    assert_eq!(sample.envelope.request_id, prepared.position.request_id);
    assert_eq!(prepared.call, proposed);
    Ok(())
}

/// 在没有注册该工具的会话中，策略拒绝和用户取消必须能从同一检查入口区分。
#[tokio::test]
async fn permission_decision_preserves_denial_and_cancellation() -> TestResult {
    let call = recorded_tool_call()?;
    let tools = ToolRegistry::build([])?;
    let history = Context::new();
    let mut session = PermissionSession::try_new(
        PermissionConfig::default(),
        [],
        AnalyzerRegistry::default(),
        None,
    )?;
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1)?);
    for source in [
        ToolDenialSource::PermissionCheck,
        ToolDenialSource::Cancelled,
    ] {
        let cancel = CancellationToken::new();
        if source == ToolDenialSource::Cancelled {
            cancel.cancel();
        }
        let mut engine = PermissionEngine {
            session: &mut session,
            tools: &tools,
            history: &history,
            cancel: &cancel,
            approvals: None,
            reviewer: None,
        };
        let position = ToolPosition {
            turn: TurnIndex::new(0),
            request_id: RequestId::now_v7(),
            order: 0,
        };
        let event = Event::ToolPermissionDecided(ToolPermissionDecided {
            position,
            outcome: engine.check(&call).await,
        });
        assert!(event.is_persistable());
        emit_observation(&tx, event).await?;
        let Some(Event::ToolPermissionDecided(received)) = rx.recv().await else {
            return Err("未收到工具裁决".into());
        };
        assert_eq!(received.position, position);
        let Decision::DoNotExecute(denial) = received.outcome? else {
            return Err("工具调用意外获准".into());
        };
        assert_eq!(denial.source, source);
        assert!(!denial.ends_turn);
        assert!(!denial.reason.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn closed_receiver_returns_the_original_raw_body() -> TestResult {
    let record = recording("annotations_unary")?;
    let response = record.get("response").ok_or("缺少响应")?;
    let raw = RawBodyEvent {
        data: serde_json::to_vec(response)?.into(),
    };
    let data = raw.data.as_ptr();
    let event = Event::Sampler(Sampling::from_stream(
        TurnIndex::new(0),
        RequestId::now_v7(),
        Ok(StreamEvent::RawBody(raw)),
    ));
    assert!(event.is_persistable());
    let (tx, rx) = observation_channel(ChannelCapacity::try_new(1)?);
    drop(rx);
    let Err(error) = emit_observation(&tx, event).await else {
        return Err("关闭后仍然报告成功".into());
    };
    let Event::Sampler(sample) = *error.0 else {
        return Err("未返还采样事件".into());
    };
    let Ok(StreamEvent::RawBody(returned)) = sample.envelope.outcome else {
        return Err("未返还原始响应体".into());
    };
    assert_eq!(returned.data.as_ptr(), data);
    assert_eq!(&serde_json::from_slice::<Value>(&returned.data)?, response);
    Ok(())
}

/// 真实 Actor 在发包前拒绝已取消和超限请求，检查两条终态在事件通道中可区分。
#[tokio::test]
async fn actor_preserves_cancellation_and_size_failure() -> TestResult {
    let record = recording("allowed_tools_turn0")?;
    let request = record.get("request").ok_or("缺少录制请求")?;
    let (base, _) = field(&record, "/uri")?
        .rsplit_once("/chat/completions")
        .ok_or("缺少服务地址")?;
    let endpoint = Arc::new(Endpoint::new(
        EndpointUrl::try_new(base.to_owned())?,
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let (actor, task) = SamplerActor::spawn(SamplerActorConfig::default());
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(1)?);
    for cancelled in [true, false] {
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
            ApiProtocol::OpenAiChatCompletions,
            ModelId::try_new(Arc::from(field(request, "/model")?))?,
            ReasoningEffort::None,
        ));
        options.cancel_token = Some(cancel);
        let limit = MaxRequestBytes::try_new(1)?;
        options.max_request_bytes = Some(limit);
        let (responses, mut replies) = mpsc::channel(1);
        let request_id = actor
            .submit(SamplerRequest::with_options(
                RequestId::now_v7(),
                Arc::clone(&endpoint),
                HttpRequestSpec {
                    path: "/chat/completions".into(),
                    headers: Vec::new(),
                    body: serde_json::to_vec(request)?.into(),
                },
                responses,
                options,
            ))
            .await?;
        let envelope = timeout(Duration::from_secs(5), replies.recv())
            .await?
            .ok_or("未收到 Actor 结果")?;
        let event = Event::Sampler(Sampling {
            turn: TurnIndex::new(0),
            envelope,
        });
        assert!(event.is_persistable());
        emit_observation(&tx, event).await?;
        let Some(Event::Sampler(sample)) = rx.recv().await else {
            return Err("未收到采样终态".into());
        };
        assert_eq!(sample.envelope.request_id, request_id);
        let Err(failure) = sample.envelope.outcome else {
            return Err("请求在发包前应该终止".into());
        };
        let summary = ModelError::from(&failure.error);
        if cancelled {
            assert_eq!(summary.kind, CanonicalErrorKind::Cancelled);
            let TransportError::Cancelled = failure.error else {
                return Err("丢失采样取消原因".into());
            };
        } else {
            let TransportError::RequestTooLarge {
                actual_bytes,
                max_bytes,
            } = failure.error
            else {
                return Err("丢失请求体超限详情".into());
            };
            assert!(actual_bytes > max_bytes);
            assert_eq!(max_bytes, limit.into_inner());
            assert_eq!(summary.kind, CanonicalErrorKind::ContextLength);
            let turn_failure = TurnFailure::Model(Box::new(summary));
            assert!(turn_failure.source().is_some());
        }
    }
    actor.shutdown().await?;
    task.await?;
    Ok(())
}
