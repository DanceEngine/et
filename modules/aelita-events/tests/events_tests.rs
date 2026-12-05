use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use aelita_events::{
    ApprovalStage, CancelReason, CompactionKind, CompactionTrigger, ConfigChange, ConfigScope,
    Event, HookFailureKind, HookPoint, ImageStripReason, LoopOutcome, ModelError, ModelErrorKind,
    OutputStream, PermissionActor, PermissionDecision, RetryReason, RetrySource,
    SessionCloseReason, SessionEvictReason, SessionOrigin, ToolInterruptReason, ToolProgress,
    TurnInterruptReason, emit_observation, observation_channel,
};
use aelita_types::basic_types::{ToolDenialSource, ToolExecOutput, ToolInput};
use aelita_types::context::{PriorTurnInterrupt, SyntheticReason};
use aelita_types::id::{
    ChannelCapacity, DurationMs, HookName, HttpStatusCode, InjectionTag, MediaUrl, MessageId,
    ModeName, ModelId, PromptId, ProviderMessageId, RequestId, ResponseId, SessionId, TaskId,
    TokenCount, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, PromptContent};
use aelita_types::protocol::{ApiProtocol, AssistantPhase, ModelStreamDelta, StopReason, Usage};
use bytes::Bytes;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

fn mode(raw: &str) -> Result<ModeName, Box<dyn Error>> {
    Ok(ModeName::try_new(Arc::<str>::from(raw))?)
}

fn model(raw: &str) -> Result<ModelId, Box<dyn Error>> {
    Ok(ModelId::try_new(Arc::<str>::from(raw))?)
}

fn tool_name(raw: &str) -> Result<ToolName, Box<dyn Error>> {
    Ok(ToolName::try_new(Arc::<str>::from(raw))?)
}

fn tool_call_id(raw: &str) -> Result<ToolCallId, Box<dyn Error>> {
    Ok(ToolCallId::try_new(Arc::<str>::from(raw))?)
}

fn sample_usage() -> Usage {
    Usage {
        prompt_tokens: 1_200,
        completion_tokens: 340,
        total_tokens: 1_540,
        reasoning_tokens: 120,
        cached_prompt_tokens: 800,
        cache_creation_prompt_tokens: 200,
        server_tool_calls: 1,
    }
}

fn sample_model_error() -> Result<ModelError, Box<dyn Error>> {
    Ok(ModelError {
        kind: ModelErrorKind::RateLimited,
        http_status: Some(HttpStatusCode::try_new(429)?),
        provider_code: Some("rate_limit_exceeded".to_owned()),
        retry_after_ms: Some(DurationMs::from(2_500)),
        message: "rate limit exceeded".to_owned(),
    })
}

#[test]
fn all_40_event_variants_round_trip_serde() -> TestResult {
    let session_id = SessionId::now_v7();
    let parent_session_id = SessionId::now_v7();
    let sender_session_id = SessionId::now_v7();
    let prompt_id = PromptId::now_v7();
    let message_id = MessageId::now_v7();
    let request_id = RequestId::now_v7();
    let response_id = ResponseId::now_v7();
    let turn = TurnIndex::from(3u32);
    let call_id = tool_call_id("call_01")?;
    let tname = tool_name("bash")?;
    let status_200 = HttpStatusCode::try_new(200)?;
    let status_503 = HttpStatusCode::try_new(503)?;
    let model_err = sample_model_error()?;

    let events = vec![
        // 1..=6 Session
        Event::SessionInitialized {
            session_id,
            origin: SessionOrigin::Forked { parent_session_id },
            mode: mode("default")?,
            model_id: model("claude-sonnet-4-5")?,
            protocol: ApiProtocol::AnthropicMessages,
        },
        Event::SessionResumed {
            session_id,
            mode: mode("goal")?,
            model_id: model("gpt-5.4")?,
        },
        Event::SessionConfigChanged {
            scope: ConfigScope::Persisted,
            changes: vec![ConfigChange {
                key: Arc::<str>::from("model_id"),
                previous: Some(json!("gpt-5.3")),
                current: Some(json!("gpt-5.4")),
            }],
        },
        Event::ModeChanged {
            previous_mode: Some(mode("default")?),
            current_mode: mode("goal")?,
            reason: Some(Arc::<str>::from("user switched mode")),
        },
        Event::SessionEvicted {
            session_id,
            reason: SessionEvictReason::IdleTimeout,
        },
        Event::SessionClosed {
            session_id,
            reason: SessionCloseReason::Completed,
            message: Some(Arc::<str>::from("normal shutdown")),
        },
        // 7..=8 Loop
        Event::AgentLoopStarted {
            trigger_prompt_id: Some(prompt_id),
            start_turn: TurnIndex::from(1u32),
        },
        Event::AgentLoopFinished {
            outcome: LoopOutcome::Completed,
            turn_count: 3,
            total_usage: sample_usage(),
            duration_ms: DurationMs::from(4_200),
            error: None,
            message: Some(Arc::<str>::from("done")),
        },
        // 9..=12 Turn
        Event::TurnStarted { turn },
        Event::TurnFinished {
            turn,
            stop_reason: Some(StopReason::EndTurn),
            usage: Some(sample_usage()),
            duration_ms: DurationMs::from(980),
        },
        Event::TurnInterrupted {
            turn,
            reason: TurnInterruptReason::UserAbort,
            partial_usage: Some(sample_usage()),
            duration_ms: DurationMs::from(310),
        },
        Event::TurnFailed {
            turn,
            error: Box::new(model_err.clone()),
            partial_usage: None,
            duration_ms: DurationMs::from(500),
        },
        // 13..=15 Prompt
        Event::PromptAdded {
            turn: Some(turn),
            prompt_id,
            delivery: Delivery::Steering,
            content: vec![PromptContent::text("run tests")],
        },
        Event::PromptInjected {
            turn: Some(turn),
            prompt_id,
            reason: SyntheticReason::SystemReminder,
            tag: Some(InjectionTag::try_new(Arc::<str>::from("goal_nudge"))?),
            content: vec![PromptContent::text("continue goal")],
        },
        Event::AgentMessageAdded {
            turn,
            message_id,
            sender: sender_session_id,
            starts_task: true,
            prompt_id,
            content: vec![PromptContent::text("subagent report")],
        },
        // 16..=25 Model
        Event::ModelRequestStarted {
            turn,
            request_id,
            model_id: model("gpt-5.4")?,
            protocol: ApiProtocol::OpenAiResponses,
            attempt: 1,
        },
        Event::ModelRequestRetrying {
            turn,
            request_id,
            source: RetrySource::Transport,
            reason: RetryReason::ServerError { status: status_503 },
            attempt: 1,
            max_attempts: 5,
            delay_ms: DurationMs::from(1_500),
            message: Some(Arc::<str>::from("upstream 503")),
        },
        Event::ModelResponseOpened {
            turn,
            request_id,
            status: status_200,
            attempt: 2,
            queue_wait_ms: DurationMs::from(4),
            response_headers_ms: DurationMs::from(85),
            provider_message_id: Some(ProviderMessageId::try_new("resp_abc123".to_owned())?),
            model_id: Some(model("gpt-5.4")?),
        },
        Event::ModelFirstToken {
            turn,
            request_id,
            ttft_ms: DurationMs::from(240),
        },
        Event::AssistantMessageBoundary {
            turn,
            request_id,
            phase: Some(AssistantPhase::Commentary),
        },
        Event::ModelStreamDelta {
            turn,
            request_id,
            chunk_index: 7,
            delta: ModelStreamDelta::Text {
                text: Arc::<str>::from("hello world"),
            },
        },
        Event::ModelRawFrame {
            turn,
            request_id,
            event: Some(Arc::<str>::from("response.output_text.delta")),
            data: Bytes::from_static(br#"{"delta":"hello"}"#),
            frame_index: 7,
        },
        Event::ModelRequestCompleted {
            turn,
            request_id,
            response_id,
            provider_message_id: Some(ProviderMessageId::try_new("resp_abc123".to_owned())?),
            model_id: model("gpt-5.4")?,
            stop_reason: Some(StopReason::ToolUse),
            stop_sequence: None,
            stop_message: None,
            usage: Some(sample_usage()),
            ttft_ms: Some(DurationMs::from(240)),
            duration_ms: DurationMs::from(1_120),
        },
        Event::ModelRequestFailed {
            turn,
            request_id,
            error: Box::new(model_err.clone()),
            partial_usage: Some(sample_usage()),
            duration_ms: DurationMs::from(650),
        },
        Event::ModelRequestCancelled {
            turn,
            request_id,
            reason: CancelReason::UserAbort,
            partial_usage: None,
            duration_ms: DurationMs::from(120),
        },
        // 26..=30 Compaction & Sanitization
        Event::CompactionStarted {
            turn: Some(turn),
            trigger: CompactionTrigger::ThresholdReached,
            strategy: CompactionKind::NativeResponses,
            before_tokens: TokenCount::from(160_000u32),
        },
        Event::CompactionCompleted {
            turn: Some(turn),
            strategy: CompactionKind::NativeResponses,
            before_tokens: TokenCount::from(160_000u32),
            after_tokens: TokenCount::from(28_000u32),
            compacted_items: 44,
            duration_ms: DurationMs::from(890),
        },
        Event::CompactionFailed {
            turn: Some(turn),
            strategy: CompactionKind::Summary,
            message: Arc::<str>::from("summary call failed"),
            model_error: Some(Box::new(model_err)),
            duration_ms: DurationMs::from(410),
        },
        Event::CompactionCancelled {
            turn: Some(turn),
            strategy: CompactionKind::Summary,
            duration_ms: DurationMs::from(95),
        },
        Event::ImageStripped {
            turn,
            stripped_count: 2,
            stripped_urls: vec![MediaUrl::try_new(Arc::<str>::from(
                "https://example.com/a.png",
            ))?],
            reason: ImageStripReason::ServerRejectedImage,
        },
        // 31..=39 Tool & Approval
        Event::ToolPermissionRequested {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            input: ToolInput::new(json!({ "cmd": "cargo test" })),
            stage: ApprovalStage::HumanApproval,
            summary: Some(Arc::<str>::from("Run cargo test")),
        },
        Event::ToolPermissionDecided {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            actor: PermissionActor::User,
            decision: PermissionDecision::AllowOnce,
            reason: None,
        },
        Event::ToolApprovalWithdrawn {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            reason: TurnInterruptReason::UserAbort,
        },
        Event::ToolCallStarted {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            input: ToolInput::new(json!({ "cmd": "cargo test" })),
        },
        Event::ToolCallProgress {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            progress: ToolProgress::OutputChunk {
                stream: OutputStream::Stdout,
                chunk: Arc::<str>::from("running 12 tests...\n"),
            },
        },
        Event::ToolCallCompleted {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            is_error: false,
            output: vec![ToolExecOutput::text("ok", None)],
            duration_ms: DurationMs::from(1_450),
            background_task_id: Some(TaskId::try_new(Arc::<str>::from("bg_task_1"))?),
        },
        Event::ToolCallDenied {
            turn,
            tool_call_id: call_id.clone(),
            tool_name: tname.clone(),
            ordinal: 0,
            input: ToolInput::new(json!({ "cmd": "rm -rf /" })),
            source: ToolDenialSource::PermissionCheck,
            reason: Arc::<str>::from("destructive command blocked"),
        },
        Event::ToolCallInterrupted {
            turn,
            tool_call_id: call_id,
            tool_name: tname,
            ordinal: 0,
            reason: ToolInterruptReason::Timeout,
            output: vec![ToolExecOutput::text("tool interrupted by timeout", None)],
            duration_ms: DurationMs::from(30_000),
        },
        Event::DynamicToolsActivated {
            turn: Some(turn),
            activated: vec![tool_name("web_fetch")?],
            deactivated: vec![tool_name("legacy_search")?],
        },
        // 40 Hook
        Event::HookFailed {
            turn: Some(turn),
            hook_name: HookName::try_new(Arc::<str>::from("audit_hook"))?,
            hook_point: HookPoint::PreToolUse,
            failure: HookFailureKind::Timeout,
            message: Arc::<str>::from("hook exceeded 500ms budget"),
        },
    ];

    assert_eq!(events.len(), 40);

    let mut seen_tags = HashSet::new();
    let mut non_persistable = 0usize;

    for event in events {
        if !event.is_persistable() {
            non_persistable += 1;
        }
        let encoded = serde_json::to_string(&event)?;
        let value: Value = serde_json::from_str(&encoded)?;
        let tag = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or("missing type tag")?;
        assert!(seen_tags.insert(tag.to_owned()), "duplicate tag: {tag}");

        let decoded: Event = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, event);
    }

    assert_eq!(seen_tags.len(), 40);
    assert_eq!(non_persistable, 3);
    Ok(())
}

#[test]
fn stream_delta_and_tool_progress_variants_round_trip() -> TestResult {
    let deltas = [
        ModelStreamDelta::Text {
            text: Arc::<str>::from("hello"),
        },
        ModelStreamDelta::Reasoning {
            text: Arc::<str>::from("step 1"),
        },
        ModelStreamDelta::Narration {
            text: Arc::<str>::from("checking files"),
        },
        ModelStreamDelta::ToolCall {
            index: 0,
            id: Some(tool_call_id("tc_1")?),
            name: Some(tool_name("read_file")?),
            arguments_delta: Arc::<str>::from(r#"{"path":"src/lib.rs"}"#),
        },
        ModelStreamDelta::HostedTool {
            call_id: tool_call_id("ws_1")?,
            name: tool_name("web_search")?,
            payload: Some(Arc::<str>::from(r#"{"hits":3}"#)),
        },
    ];
    for delta in deltas {
        let raw = serde_json::to_string(&delta)?;
        let back: ModelStreamDelta = serde_json::from_str(&raw)?;
        assert_eq!(back, delta);
    }

    let progresses = [
        ToolProgress::OutputChunk {
            stream: OutputStream::Stderr,
            chunk: Arc::<str>::from("warning\n"),
        },
        ToolProgress::Status {
            message: Arc::<str>::from("indexing"),
            percent: Some(55),
        },
        ToolProgress::Backgrounded {
            task_id: TaskId::try_new(Arc::<str>::from("task_42"))?,
        },
    ];
    for progress in progresses {
        let raw = serde_json::to_string(&progress)?;
        let back: ToolProgress = serde_json::from_str(&raw)?;
        assert_eq!(back, progress);
    }
    Ok(())
}

#[test]
fn usage_primitives_and_model_errors() -> TestResult {
    assert_eq!(
        DurationMs::from(Duration::from_millis(250)).into_inner(),
        250
    );
    assert_eq!(
        Duration::from(DurationMs::from(500)),
        Duration::from_millis(500)
    );
    assert_eq!(DurationMs::from(Duration::MAX).into_inner(), u64::MAX);

    assert!(HttpStatusCode::try_new(99).is_err());
    assert!(HttpStatusCode::try_new(600).is_err());
    assert_eq!(HttpStatusCode::try_new(200)?.into_inner(), 200);

    let mut total = Usage::default();
    total += sample_usage();
    total += Usage {
        prompt_tokens: u64::MAX,
        completion_tokens: u64::MAX,
        total_tokens: u64::MAX,
        reasoning_tokens: u64::MAX,
        cached_prompt_tokens: u64::MAX,
        cache_creation_prompt_tokens: u64::MAX,
        server_tool_calls: u64::MAX,
    };
    assert_eq!(total.prompt_tokens, u64::MAX);
    assert_eq!(total.server_tool_calls, u64::MAX);

    let prior: PriorTurnInterrupt = TurnInterruptReason::PermissionRejected.into();
    assert_eq!(prior, PriorTurnInterrupt::PermissionRejected);
    assert_eq!(
        TurnInterruptReason::from(PriorTurnInterrupt::PermissionCancelled),
        TurnInterruptReason::PermissionCancelled
    );

    let all_kinds = [
        (ModelErrorKind::ContextOverflow, false),
        (ModelErrorKind::ImageRejected, false),
        (ModelErrorKind::StreamIncomplete, true),
        (ModelErrorKind::Authentication, false),
        (ModelErrorKind::PermissionDenied, false),
        (ModelErrorKind::BillingOrQuota, false),
        (ModelErrorKind::RateLimited, true),
        (ModelErrorKind::Overloaded, true),
        (ModelErrorKind::ServerError, true),
        (ModelErrorKind::Network, true),
        (ModelErrorKind::Timeout, true),
        (ModelErrorKind::ModelNotFound, false),
        (ModelErrorKind::ContentPolicy, false),
        (ModelErrorKind::BadRequest, false),
        (ModelErrorKind::ProtocolDecode, false),
    ];
    for (kind, transient) in all_kinds {
        assert_eq!(kind.is_transient(), transient);
        let raw = serde_json::to_string(&kind)?;
        let decoded: ModelErrorKind = serde_json::from_str(&raw)?;
        assert_eq!(decoded, kind);
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observation_channel_delivers_and_returns_event_when_closed() -> TestResult {
    let (tx, mut rx) = observation_channel(ChannelCapacity::try_new(16)?);
    let request_id = RequestId::now_v7();

    let mut handles = Vec::new();
    for p in 0..4usize {
        let sender = tx.clone();
        handles.push(tokio::spawn(async move {
            for i in 0..25usize {
                let chunk_index = u64::try_from(p * 25 + i).unwrap_or(0);
                let event = Event::ModelStreamDelta {
                    turn: TurnIndex::from(1u32),
                    request_id,
                    chunk_index,
                    delta: ModelStreamDelta::Text {
                        text: Arc::<str>::from("tok"),
                    },
                };
                emit_observation(&sender, event)
                    .await
                    .map_err(|err| err.to_string())?;
            }
            Ok::<(), String>(())
        }));
    }

    let mut seen = HashSet::new();
    for _ in 0..100 {
        let Some(event) = rx.recv().await else {
            return Err("unexpected channel close".into());
        };
        if let Event::ModelStreamDelta { chunk_index, .. } = event {
            assert!(seen.insert(chunk_index));
        } else {
            return Err("unexpected event variant".into());
        }
    }
    assert_eq!(seen.len(), 100);

    for handle in handles {
        handle.await?.map_err(Box::<dyn Error>::from)?;
    }

    rx.close();
    let undelivered = Event::TurnStarted {
        turn: TurnIndex::from(9u32),
    };
    let err = match emit_observation(&tx, undelivered.clone()).await {
        Ok(()) => return Err("expected closed channel error".into()),
        Err(err) => err,
    };
    assert_eq!(*err.0, undelivered);

    Ok(())
}
