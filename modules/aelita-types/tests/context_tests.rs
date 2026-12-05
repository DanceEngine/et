#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::sync::Arc;
use std::time::Duration;

use aelita_types::anthropic::{
    CacheControl, CacheScope, CacheTtl, CompactionBlock as AnthropicCompactionBlock, ImageBlock,
    ImageSource as AnthropicImageSource, MessagesContentBlock, RedactedThinkingBlock, TextBlock,
    ThinkingBlock,
};
use aelita_types::basic_types::{
    Audio, Base64Image, ContentBlock, File, Image, ImageDetail, ImageMediaType, ImageSource, Text,
    Thinking, ToolCallResult, ToolDenialSource, ToolExecOutput, ToolInput, ToolUse, Video,
    sanitize_tool_arguments,
};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, CompactionItem, CompactionOrigin, Context,
    ConversationItem, ConversationRole, IMAGE_STRIP_PLACEHOLDER, InputSource, MessagesPauseHistory,
    NativeCompaction, PriorTurnInterrupt, ReasoningItem, ResponsesOutputHistory, SyntheticReason,
    SystemItem, ToolResultItem, UserItem,
};
use aelita_types::id::{
    CompactionSummaryText, ContainerId, ContextWindow, DurationMs, EndpointUrl, FileId,
    HttpStatusCode, MediaUrl, MessageId, ModelFingerprint, ModelId, PromptId, PromptSegmentSource,
    ProviderMessageId, ResponseId, SessionId, Timestamp, TokenCount, ToolCallId, ToolName,
};
use aelita_types::openai::completions::{AudioReference, RefusalContent};
use aelita_types::openai::responses::{
    CodeInterpreterToolCall, CompactItem, CompactMessageContent, CustomToolCall, OutputItem,
    OutputMessageItem, ReasoningItem as ResponsesReasoningItem, ReasoningTextContent,
    SummaryTextContent, WebSearchAction, WebSearchToolCall,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::{ApiProtocol, AssistantPhase, ReasoningEffort};
use aelita_types::truncate_bytes;
use serde_json::json;

#[test]
fn strong_ids_validate_invariants() {
    assert!(ToolName::try_new(Arc::<str>::from("   ")).is_err());
    assert!(ToolCallId::try_new(Arc::<str>::from("")).is_err());
    assert!(ModelId::try_new(Arc::<str>::from("\t\n")).is_err());
    assert!(ContextWindow::try_new(0).is_err());

    let model = ModelId::try_new(Arc::<str>::from("gpt-5.4")).unwrap();
    assert_eq!(model.as_str(), "gpt-5.4");

    let provider_id = ProviderMessageId::try_new("  msg_01  ".to_owned()).unwrap();
    assert_eq!(provider_id.as_str(), "msg_01");

    let endpoint = EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap();
    assert_eq!(endpoint.parse_url().unwrap().scheme(), "https");

    assert_eq!(DurationMs::default().into_inner(), 0);
    assert_eq!(
        DurationMs::from(Duration::from_millis(250)).into_inner(),
        250
    );
    assert_eq!(
        Duration::from(DurationMs::new(250)),
        Duration::from_millis(250)
    );
    assert_eq!(DurationMs::from(Duration::MAX).into_inner(), u64::MAX);

    assert!(HttpStatusCode::try_new(99).is_err());
    assert!(HttpStatusCode::try_new(600).is_err());
    assert_eq!(HttpStatusCode::try_new(200).unwrap().into_inner(), 200);
    assert_eq!(HttpStatusCode::try_new(599).unwrap().into_inner(), 599);
}

#[test]
fn reasoning_effort_parsing_and_error() {
    assert_eq!(
        "XHigh".parse::<ReasoningEffort>().unwrap(),
        ReasoningEffort::Xhigh
    );
    assert_eq!(ReasoningEffort::None.to_anthropic_effort(), None);
    assert_eq!(ReasoningEffort::Minimal.to_anthropic_effort(), None);
    assert_eq!(ReasoningEffort::High.to_anthropic_effort(), Some("high"));

    let err = "ultra".parse::<ReasoningEffort>().unwrap_err();
    assert!(err.to_string().contains("invalid reasoning effort"));
    assert_eq!(err.raw, "ultra");
}

#[test]
fn thinking_deserializes_legacy_and_responses_native_state() {
    let raw = r#"{
        "responses": {
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "step 1"}],
            "content": [{"type": "reasoning_text", "text": "step 2"}],
            "encrypted_content": "enc_blob"
        }
    }"#;
    let parsed: Thinking = serde_json::from_str(raw).unwrap();
    assert_eq!(parsed.as_str(), "step 1\nstep 2");
    let native = parsed.responses.as_ref().unwrap();
    assert_eq!(native.id, "rs_1");
    assert_eq!(native.encrypted_content.as_deref(), Some("enc_blob"));

    // 既无 thinking 也无 responses 时报错
    let missing: Result<Thinking, _> = serde_json::from_str(r#"{"signature": "sig"}"#);
    assert!(missing.is_err());
}

#[test]
fn tool_use_preserves_valid_raw_arguments_and_sanitizes_invalid() {
    let id = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
    let name = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();

    let raw_valid = r#"{"b": 2, "a": 1}"#;
    let tool = ToolUse::new(
        id.clone(),
        name.clone(),
        ToolInput::from_json_str_or_empty(raw_valid),
    )
    .with_raw_arguments(raw_valid);
    assert_eq!(tool.wire_arguments(), raw_valid);

    let tool_broken = ToolUse::new(id, name, ToolInput::new(json!({"path": "a.rs"})))
        .with_raw_arguments("{broken");
    assert_eq!(tool_broken.wire_arguments(), r#"{"path":"a.rs"}"#);
    assert_eq!(sanitize_tool_arguments("{broken"), "{}");
}

#[test]
fn tool_denial_produces_standardized_error_result() {
    let call_id = ToolCallId::try_new(Arc::<str>::from("call_deny")).unwrap();
    let item = ToolResultItem::deny(call_id.clone(), ToolDenialSource::Hook, "blocked by rule");
    assert!(item.is_error);
    assert_eq!(
        item.text_content(),
        "Tool execution was blocked by an agent hook: blocked by rule"
    );

    let as_result: ToolCallResult = item.into();
    assert_eq!(as_result.tool_use_id, call_id);
    assert_eq!(as_result.is_error, Some(true));
}

#[test]
fn synthetic_reason_defaults_and_turn_boundaries() {
    assert!(SyntheticReason::Human.starts_prompt_turn());
    assert!(SyntheticReason::TaskCompleted.starts_prompt_turn());
    assert!(SyntheticReason::Unknown.starts_prompt_turn());
    assert!(!SyntheticReason::SystemReminder.starts_prompt_turn());
    assert!(!SyntheticReason::Interjection.starts_prompt_turn());
    assert!(!SyntheticReason::WorkingDirectorySwitch.starts_prompt_turn());

    let parsed: SyntheticReason = serde_json::from_str(r#""future_synthetic_tag""#).unwrap();
    assert_eq!(parsed, SyntheticReason::Unknown);

    let aliased: SyntheticReason = serde_json::from_str(r#""parent_agent_message""#).unwrap();
    assert_eq!(aliased, SyntheticReason::AgentMessage);
}

#[test]
fn conversation_item_all_nine_variants_roundtrip() {
    let now = Timestamp::new(1_765_000_000_000);
    let model = ModelId::try_new(Arc::<str>::from("claude-sonnet-4-5")).unwrap();
    let call_id = ToolCallId::try_new(Arc::<str>::from("call_42")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("bash")).unwrap();
    let img_url = MediaUrl::try_new(Arc::<str>::from("https://example.com/a.png")).unwrap();
    let video_url = MediaUrl::try_new(Arc::<str>::from("https://example.com/v.mp4")).unwrap();
    let file_id = FileId::try_new(Arc::<str>::from("file_01")).unwrap();

    // 1. System
    let system_item =
        ConversationItem::System(SystemItem::primary("You are Aelita.").with_cache_control(
            CacheControl::ephemeral_with_ttl(CacheTtl::OneHour).with_scope(CacheScope::Global),
        ));

    // 2. User (multimodal + provenance + interrupt)
    let prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: now,
        trust: TrustLevel::Human,
        content: vec![
            PromptContent::text("Inspect these"),
            PromptContent::Image(
                Image::from_url(img_url.clone(), None).with_detail(ImageDetail::High),
            ),
            PromptContent::Audio(Audio::new("AAAA", "wav")),
            PromptContent::Video(Video::new(video_url)),
            PromptContent::File(File::new().with_file_id(file_id).with_detail("high")),
        ],
    };
    let user_item = ConversationItem::User(
        UserItem::from_prompt(prompt)
            .with_input_source(InputSource::Agent {
                message_id: MessageId::now_v7(),
                sender: SessionId::now_v7(),
                starts_task: true,
            })
            .with_prior_turn_interrupt(PriorTurnInterrupt::MidTurnAbort)
            .with_prompt_index(3),
    );

    // 3. Assistant
    let assistant_item = ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::High,
            vec![
                ContentBlock::text("Running tool", None),
                ContentBlock::ToolUse(ToolUse::new(
                    call_id.clone(),
                    tool_name,
                    ToolInput::new(json!({"cmd": "ls"})),
                )),
                ContentBlock::Refusal(RefusalContent::new("cannot comply")),
            ],
        )
        .with_provider_id(ProviderMessageId::try_new("msg_123".to_owned()).unwrap())
        .with_model_fingerprint(ModelFingerprint::try_new("fp_abc".to_owned()).unwrap())
        .with_phase(AssistantPhase::Commentary)
        .with_final_output(false)
        .with_messages_content(vec![MessagesContentBlock::Text(TextBlock {
            text: "Running tool".to_owned(),
            citations: None,
            cache_control: None,
        })])
        .with_audio(AudioReference {
            id: Arc::<str>::from("audio_01"),
            expires_at: Some(9_999_999),
            transcript: Some(Arc::<str>::from("hi")),
        }),
    );

    // 4. ToolResult
    let tool_result_item = ConversationItem::ToolResult(
        ToolResultItem::with_outputs(
            call_id,
            vec![
                ToolExecOutput::text("ok", None),
                ToolExecOutput::base64_image("BBBB", ImageMediaType::Png, None),
            ],
            false,
        )
        .with_cache_control(CacheControl::ephemeral()),
    );

    // 5. BackendToolCall
    let backend_web = ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::WebSearch(WebSearchToolCall {
            id: "ws_1".to_owned(),
            status: Some("completed".to_owned()),
            action: Some(WebSearchAction::Search {
                query: Some("rust serde".to_owned()),
                queries: Vec::new(),
                sources: Vec::new(),
            }),
        }),
    ));
    let backend_x = ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::from_custom_tool_call(CustomToolCall {
            id: Some("ct_1".to_owned()),
            call_id: "call_ct_1".to_owned(),
            input: "q=aelita".to_owned(),
            name: "x_keyword_search".to_owned(),
            is_async: None,
            caller: None,
            namespace: None,
        }),
    ));
    let backend_code = ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::CodeInterpreter(CodeInterpreterToolCall {
            id: "ci_1".to_owned(),
            code: Some("print('hello')".to_owned()),
            container_id: None,
            outputs: None,
            status: Some("completed".to_owned()),
        }),
    ));

    // 6. Reasoning (all 4 protocol variants)
    let reasoning_responses =
        ConversationItem::Reasoning(ReasoningItem::from_responses(ResponsesReasoningItem {
            id: "rs_99".to_owned(),
            summary: vec![SummaryTextContent::new("plan")],
            content: vec![ReasoningTextContent::new("details")],
            encrypted_content: Some("enc_99".to_owned()),
            status: Some("completed".to_owned()),
        }));
    let reasoning_anthropic = ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock::new("deep thought", Some("sig_1".to_owned())),
    ));
    let reasoning_redacted = ConversationItem::Reasoning(ReasoningItem::from_anthropic_redacted(
        RedactedThinkingBlock::new("opaque_blob"),
    ));
    let reasoning_text = ConversationItem::Reasoning(ReasoningItem::from_text("plain cot"));

    // 7. ResponsesOutput
    let responses_output = ConversationItem::ResponsesOutput(ResponsesOutputHistory::new(
        vec![OutputItem::Message(OutputMessageItem {
            id: "msg_rs_1".to_owned(),
            phase: Some(AssistantPhase::FinalAnswer),
            role: Some("assistant".to_owned()),
            content: Vec::new(),
            status: Some("completed".to_owned()),
        })],
        vec![ConversationItem::System(SystemItem::synthetic(
            "projected",
            SyntheticReason::CompactionMeta,
        ))],
    ));

    // 8. MessagesPause
    let messages_pause = ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![MessagesContentBlock::Text(TextBlock {
            text: "paused progress".to_owned(),
            citations: None,
            cache_control: None,
        })],
        Some(ContainerId::try_new("cntr_01".to_owned()).unwrap()),
    ));

    // 9. Compaction (native + fallback summary)
    let origin = CompactionOrigin::new(
        ApiProtocol::OpenAiResponses,
        EndpointUrl::try_new(Arc::<str>::from("https://api.openai.com/v1")).unwrap(),
        model,
    );
    let native_compact = NativeCompaction::responses(
        origin,
        vec![
            CompactItem::Compaction {
                id: Some("cmp_1".to_owned()),
                encrypted_content: "enc_cmp".to_owned(),
            },
            CompactItem::Message {
                id: None,
                role: "user".to_owned(),
                content: CompactMessageContent::Text("retained".to_owned()),
                status: None,
                phase: None,
            },
        ],
    );
    let compaction_item = ConversationItem::Compaction(CompactionItem::native_with_summary(
        native_compact,
        CompactionSummaryText::try_new(Arc::<str>::from("Summary of prior turns.")).unwrap(),
        Some(now),
        Some(TokenCount::new(42_000)),
    ));

    let anthropic_compact = ConversationItem::Compaction(CompactionItem::native(
        NativeCompaction::anthropic(
            CompactionOrigin::new(
                ApiProtocol::AnthropicMessages,
                EndpointUrl::try_new(Arc::<str>::from("https://api.anthropic.com")).unwrap(),
                ModelId::try_new(Arc::<str>::from("claude-opus-4-6")).unwrap(),
            ),
            AnthropicCompactionBlock::signed("compact text", "compact_sig"),
        ),
        Some(now),
        None,
    ));

    let mut ctx = Context::new();
    ctx.extend([
        system_item,
        user_item,
        assistant_item,
        tool_result_item,
        backend_web,
        backend_x,
        backend_code,
        reasoning_responses,
        reasoning_anthropic,
        reasoning_redacted,
        reasoning_text,
        responses_output,
        messages_pause,
        compaction_item,
        anthropic_compact,
    ]);

    assert_eq!(ctx.len(), 15);
    assert_eq!(ctx.conversations()[0].role(), ConversationRole::System);
    assert_eq!(ctx.conversations()[1].role(), ConversationRole::User);
    assert_eq!(ctx.conversations()[2].role(), ConversationRole::Assistant);
    assert_eq!(ctx.conversations()[3].role(), ConversationRole::Tool);

    let json_text = serde_json::to_string(&ctx).unwrap();
    let decoded: Context = serde_json::from_str(&json_text).unwrap();
    assert_eq!(decoded, ctx);

    // 验证 fork 生成独立副本，修改互不影响
    let mut forked = ctx.fork();
    let stripped = forked.strip_images_by_url(&[img_url]);
    assert_eq!(stripped, 1);
    assert_eq!(
        forked.conversations()[1].text_content(),
        format!("Inspect these\n{IMAGE_STRIP_PLACEHOLDER}")
    );
    // 原始上下文未受影响
    assert_eq!(ctx.conversations()[1].text_content(), "Inspect these");
}

#[test]
fn system_prompt_and_utf8_safe_truncation() {
    let segment = SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "rules",
    )
    .with_cache_control(CacheControl::ephemeral());
    let sp = Arc::new(SystemPrompt::new(vec![segment]));
    assert!(!sp.is_empty());

    let text = "你好世界rust";
    assert_eq!(truncate_bytes(text, 7), "你好");
    assert_eq!(truncate_bytes(text, 6), "你好");
    assert_eq!(truncate_bytes(text, 2), "");
    assert_eq!(truncate_bytes(text, 100), text);

    let plain = Text::with_ephemeral_cache("cached");
    assert_eq!(plain.cache_control, Some(CacheControl::ephemeral()));
    assert_eq!(
        ImageSource::base64("QUFB", ImageMediaType::Png),
        ImageSource::Base64(Base64Image::new("QUFB", ImageMediaType::Png))
    );
}

#[test]
fn protocol_capabilities_and_reasoning_effort_serde() {
    assert!(ApiProtocol::OpenAiChatCompletions.supports_prompt_cache_key());
    assert!(ApiProtocol::OpenAiResponses.supports_prompt_cache_key());
    assert!(!ApiProtocol::AnthropicMessages.supports_prompt_cache_key());

    let parsed: ReasoningEffort = serde_json::from_str(r#""  HiGh  ""#).unwrap();
    assert_eq!(parsed, ReasoningEffort::High);
    assert_eq!(
        "  mAx ".parse::<ReasoningEffort>().unwrap(),
        ReasoningEffort::Max
    );
    assert!(serde_json::from_str::<ReasoningEffort>(r#""turbo""#).is_err());
}

#[test]
fn thinking_roundtrip_preserves_explicit_text_with_encrypted_responses() {
    let original = Thinking {
        thinking: Arc::<str>::from("visible fallback note"),
        signature: None,
        responses: Some(ResponsesReasoningItem {
            id: "rs_enc".to_owned(),
            summary: Vec::new(),
            content: Vec::new(),
            encrypted_content: Some("opaque_enc".to_owned()),
            status: None,
        }),
    };
    let wire = serde_json::to_string(&original).unwrap();
    let decoded: Thinking = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded, original);
    assert_eq!(decoded.as_str(), "visible fallback note");

    // Empty thinking falls back to responses plain_text
    let fallback: Thinking = serde_json::from_str(
        r#"{"thinking":"","responses":{"id":"rs_2","summary":[{"type":"summary_text","text":"derived"}]}}"#,
    )
    .unwrap();
    assert_eq!(fallback.as_str(), "derived");
}

#[test]
fn assistant_has_visible_content_matches_text_tool_refusal_semantics() {
    let model = ModelId::try_new(Arc::<str>::from("gpt-5.4")).unwrap();
    let now = Timestamp::new(1);
    let call_id = ToolCallId::try_new(Arc::<str>::from("call_vis")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("read")).unwrap();

    let cases = [
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::text("", None)],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Thinking(Thinking::from_text("hidden"))],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::text("hi", None)],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Refusal(RefusalContent::new(""))],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Refusal(RefusalContent::new("denied"))],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::ToolUse(ToolUse::new(
                call_id,
                tool_name,
                ToolInput::new(json!({})),
            ))],
        ),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model.clone(),
            ReasoningEffort::None,
            vec![],
        )
        .with_messages_content(vec![MessagesContentBlock::Text(TextBlock {
            text: String::new(),
            citations: None,
            cache_control: None,
        })]),
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model,
            ReasoningEffort::None,
            vec![],
        )
        .with_messages_content(vec![MessagesContentBlock::Text(TextBlock {
            text: "from messages_content".to_owned(),
            citations: None,
            cache_control: None,
        })]),
    ];

    let expected = [false, false, false, true, false, true, true, false, true];
    for (item, want) in cases.iter().zip(expected) {
        let reference = !item.text_content().is_empty()
            || item.has_tool_uses()
            || item.refusals().any(|r| !r.is_empty());
        assert_eq!(item.has_visible_content(), want);
        assert_eq!(item.has_visible_content(), reference);
    }
}

#[test]
fn strip_images_covers_assistant_messages_pause_hashset_and_depth_guard() {
    let model = ModelId::try_new(Arc::<str>::from("claude-sonnet-4-5")).unwrap();
    let now = Timestamp::new(1);
    let target_url = MediaUrl::try_new(Arc::<str>::from("https://example.com/bad.png")).unwrap();
    let keep_url = MediaUrl::try_new(Arc::<str>::from("https://example.com/ok.png")).unwrap();

    let mut ctx = Context::new();
    ctx.push(ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            now,
            model,
            ReasoningEffort::Medium,
            vec![
                ContentBlock::text("answer", None),
                ContentBlock::Image(Image::from_url(target_url.clone(), None)),
                ContentBlock::Image(Image::from_url(keep_url.clone(), None)),
            ],
        )
        .with_messages_content(vec![
            MessagesContentBlock::Text(TextBlock {
                text: "answer".to_owned(),
                citations: None,
                cache_control: None,
            }),
            MessagesContentBlock::Image(ImageBlock {
                source: AnthropicImageSource::Url {
                    url: target_url.as_str().to_owned(),
                },
                cache_control: None,
            }),
        ]),
    ));
    ctx.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![
            MessagesContentBlock::Image(ImageBlock {
                source: AnthropicImageSource::Url {
                    url: target_url.as_str().to_owned(),
                },
                cache_control: None,
            }),
            MessagesContentBlock::Image(ImageBlock {
                source: AnthropicImageSource::Base64 {
                    media_type: "image/png".to_owned(),
                    data: "QUFB".to_owned(),
                },
                cache_control: None,
            }),
        ],
        None,
    )));

    // Empty target slice is a no-op
    assert_eq!(ctx.strip_images_by_url(&[]), 0);

    // >8 URLs exercises HashSet matcher path and strips Assistant + MessagesPause URL images
    let mut url_batch: Vec<MediaUrl> = (0..10)
        .map(|i| {
            MediaUrl::try_new(Arc::<str>::from(format!("https://example.com/u{i}.png"))).unwrap()
        })
        .collect();
    url_batch.push(target_url);
    assert_eq!(ctx.strip_images_by_url(&url_batch), 3);

    // Remaining images (keep_url in Assistant + base64 in MessagesPause) are removed by strip_images
    let remaining_urls = ctx.strip_images();
    assert_eq!(remaining_urls, vec![keep_url]);

    // Recursion depth guard (> 16 nested ResponsesOutput) must not overflow stack
    let leaf_url = MediaUrl::try_new(Arc::<str>::from("https://example.com/deep.png")).unwrap();
    let mut nested = ConversationItem::User(UserItem::from_prompt(Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: now,
        trust: TrustLevel::Human,
        content: vec![PromptContent::Image(Image::from_url(
            leaf_url.clone(),
            None,
        ))],
    }));
    for _ in 0..20 {
        nested = ConversationItem::ResponsesOutput(ResponsesOutputHistory::new(
            Vec::new(),
            vec![nested],
        ));
    }
    let mut deep_ctx = Context::from_conversations(vec![nested]);
    assert_eq!(deep_ctx.strip_images_by_url(&[leaf_url]), 0);
}
