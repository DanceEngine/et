#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! 用协议库的原始录制回放工具调用、长文本、含非 ASCII 的真实输入与模型回复。

use std::collections::HashSet;
use std::path::PathBuf;
use std::{env, fs};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use std::sync::Arc;

use aelita_compaction::util::fingerprint::fingerprint_items;
use aelita_compaction::util::grouping::{group_conversations, needs_tool_pair_repair};
use aelita_compaction::util::guard::SuppressionState;
use aelita_compaction::util::projection::{MIN_IMAGE_BUDGET_CAP_BYTES, estimate_items_wire_bytes};
use aelita_compaction::util::token::{
    estimate_items_tokens, estimate_text_tokens, evaluate_window_status,
};
use aelita_compaction::v1::{
    V1_AUTO_CONTINUE_NOTICE, V1_RUNTIME_NOTICE_MAX_TOKENS, V1_SUMMARY_PROMPT_MAX_TOKENS,
    V1_TAIL_RETENTION_NOTICE, V1CompactionStrategy, V1Config, V1SummaryPromptOptions,
    build_v1_summary_prompt, prepare_fitted_input, prepare_lossy_input,
};
use aelita_compaction::{
    CompactionError, CompactionKind, CompactionRequest, CompactionState, CompactionStrategy,
    CompactionTransport, CompactionTrigger, ImageRemoval, ModelSwitchAction, ModelSwitchReason,
    ModelWindowSpec, ReconstructionBudget, ReconstructionInput, ReconstructionSnapshot,
    RestoredFile, RestoredHandback, RestoredSkill, ThresholdScope, reconstruct_context,
    strip_images_for_retry,
};
use aelita_sampler::{
    AuthScheme, CanonicalErrorKind, CredentialSource, Endpoint, EndpointUrl as SamplerUrl,
    SamplerActor, SamplerActorConfig,
};
use aelita_types::basic_types::{ContentBlock, Image, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, InputSource, SyntheticReason, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    ContextWindow, EndpointUrl, MaxOutputTokens, MediaUrl, ModelId, PromptId, ResponseId,
    Timestamp, ToolCallId, ToolName,
};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[path = "common/live.rs"]
mod live;

fn cassette(name: &str) -> Value {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    records
        .into_iter()
        .find(|record| record["name"] == name)
        .unwrap()
}

fn timestamp(record: &Value) -> Timestamp {
    Timestamp::new(record["response"]["created"].as_i64().unwrap() * 1000)
}

fn model_id(record: &Value) -> ModelId {
    ModelId::try_new(Arc::from(record["request"]["model"].as_str().unwrap())).unwrap()
}

fn recorded_prompt(record: &Value) -> Prompt {
    let content = &record["request"]["messages"][0]["content"];
    let first = content
        .as_str()
        .or_else(|| content[0]["text"].as_str())
        .unwrap();
    let mut user = Prompt::user_text(PromptId::now_v7(), timestamp(record), first);
    for part in content.as_array().into_iter().flatten().skip(1) {
        user.content
            .push(PromptContent::text(part["text"].as_str().unwrap()));
    }
    user
}

fn push_turn(context: &mut Context, record: &Value) {
    context.push(ConversationItem::User(UserItem::from_prompt(
        recorded_prompt(record),
    )));
    let answer = record["response"]["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    context.push(ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        timestamp(record),
        model_id(record),
        ReasoningEffort::None,
        vec![ContentBlock::text(answer, None)],
    )));
}

/// 从公开录制中恢复原始工具参数、调用 ID 和对应的工具结果。
fn weather(record: &Value) -> Context {
    let messages = &record["request"]["messages"];
    let call = &messages[1]["tool_calls"][0];
    let raw = call["function"]["arguments"].as_str().unwrap();
    let tool = ToolUse::new(
        ToolCallId::try_new(Arc::from(call["id"].as_str().unwrap())).unwrap(),
        ToolName::try_new(Arc::from(call["function"]["name"].as_str().unwrap())).unwrap(),
        ToolInput::new(serde_json::from_str(raw).unwrap()),
    )
    .with_raw_arguments(raw);
    Context::from_conversations(vec![
        ConversationItem::User(UserItem::from_prompt(recorded_prompt(record))),
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            timestamp(record),
            model_id(record),
            ReasoningEffort::None,
            vec![ContentBlock::ToolUse(tool)],
        )),
        ConversationItem::ToolResult(ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::from(messages[2]["tool_call_id"].as_str().unwrap())).unwrap(),
            messages[2]["content"].as_str().unwrap(),
        )),
    ])
}

fn history() -> Context {
    let mut ctx = Context::new();
    push_turn(&mut ctx, &cassette("prompt_cache_explicit_write"));
    push_turn(&mut ctx, &cassette("prompt_cache_explicit_hit"));
    ctx.extend(
        weather(&cassette("allowed_tools_turn1_assistant_null_content")).into_conversations(),
    );
    push_turn(&mut ctx, &cassette("annotations_unary"));
    ctx
}

fn model(record: &Value) -> ModelWindowSpec {
    ModelWindowSpec::new(
        model_id(record),
        ApiProtocol::OpenAiChatCompletions,
        EndpointUrl::try_new(Arc::from("https://api.openai.com")).unwrap(),
        ContextWindow::try_new(128_000).unwrap(),
        MaxOutputTokens::try_new(8192).unwrap(),
    )
}

fn request<'a>(
    model: &'a ModelWindowSpec,
    endpoint: &'a Arc<Endpoint>,
    transport: &'a CompactionTransport,
    now: Timestamp,
) -> CompactionRequest<'a> {
    CompactionRequest {
        trigger: CompactionTrigger::Manual,
        model,
        endpoint,
        transport,
        now,
        system_prompt: None,
        tools: None,
        custom_instructions: None,
        carryover: None,
        reconstruction: None,
        cancel: CancellationToken::new(),
        require_portable_summary: false,
    }
}

// 两个真实图源分别来自 Codex README 和 Grok Build 的 ref/dsh-mobile/README.md。
const SPLASH: &str = "https://github.com/openai/codex/blob/main/.github/codex-cli-splash.png";
const HERO: &str = "https://raw.githubusercontent.com/saya-ch/dsh-mobile/main/assets/brand/repository-hero.png?v=0bfc8f909993";

fn image(url: &str) -> Image {
    Image::from_url(MediaUrl::try_new(Arc::from(url)).unwrap(), None)
}

fn illustrated(record: &Value) -> Context {
    let mut ctx = weather(record);
    let Some(ConversationItem::ToolResult(tool)) = ctx.last_mut() else {
        panic!("缺少工具回包")
    };
    tool.content.push(ToolExecOutput::Image(image(SPLASH)));
    let mut prompt = recorded_prompt(&cassette("annotations_unary_non_ascii"));
    prompt.content.push(PromptContent::Image(image(SPLASH)));
    prompt.content.push(PromptContent::Image(image(HERO)));
    ctx.push(ConversationItem::User(UserItem::from_prompt(prompt)));
    ctx
}

#[test]
fn retry_strips_only_rejected_urls_and_invalidates_real_usage_and_cached_projection() {
    let record = cassette("allowed_tools_turn1_assistant_null_content");
    let mut ctx = illustrated(&record);
    let mut state = CompactionState::default();
    let model = model(&record);
    let bpt = model.effective_bytes_per_token();
    let usage: Usage = serde_json::from_value(record["response"]["usage"].clone()).unwrap();
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let _original = strategy.project_for_request(&ctx, &mut state, &model);
    let estimate = state.peek_tokens_cached(&ctx, bpt).unwrap();
    state.on_model_response_ok(Some(&usage), ctx.len(), estimate, true);
    state.tracker.mark_sampled(ctx.len());
    state.guard.record_failure(CanonicalErrorKind::AuthError);
    let guard = state.guard;
    let escaped = SPLASH.replace('/', r"\/");
    let result = strip_images_for_retry(&mut ctx, &mut state, ImageRemoval::Rejected(&escaped));
    assert_eq!(result.count, 2);
    assert_eq!(result.urls.len(), 1);
    assert_eq!(result.urls[0].as_str(), SPLASH);
    assert!(ctx.has_images());
    assert_eq!(state.context_version, 1);
    assert_eq!(state.guard, guard);
    assert_eq!(state.tracker.sampled_through_len, ctx.len());
    assert!(state.tracker.anchor.is_none() && state.tracker.prefill_tokens.is_none());
    assert_eq!(state.peek_tokens_cached(&ctx, bpt), None);
    let refreshed = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(
        refreshed.estimated_bytes,
        estimate_items_wire_bytes(ctx.conversations())
    );
    assert!(estimate_items_tokens(ctx.conversations(), bpt) < estimate);
    assert_eq!(
        state.peek_tokens_cached(&ctx, bpt),
        Some(estimate_items_tokens(ctx.conversations(), bpt))
    );
    // 原图已经不存在，重试时退到全量；最后一次不应再破坏刚刷新的状态。
    let rest = strip_images_for_retry(&mut ctx, &mut state, ImageRemoval::Rejected(SPLASH));
    assert_eq!(rest.count, 1);
    assert_eq!(rest.urls[0].as_str(), HERO);
    assert!(!ctx.has_images());
    let cached = state.estimate_tokens_cached(&ctx, bpt);
    state.on_model_response_ok(Some(&usage), ctx.len(), cached, true);
    let tracker = state.tracker;
    assert_eq!(
        strip_images_for_retry(&mut ctx, &mut state, ImageRemoval::PayloadTooLarge).count,
        0
    );
    assert_eq!(state.context_version, 2);
    assert_eq!(state.tracker, tracker);
    assert_eq!(state.peek_tokens_cached(&ctx, bpt), Some(cached));
}

#[test]
fn projection_leaves_history_intact_and_payload_recovery_removes_all_images() {
    let record = cassette("allowed_tools_turn1_assistant_null_content");
    let mut ctx = illustrated(&record);
    let before = fingerprint_items(ctx.conversations()).unwrap();
    let mut state = CompactionState::default();
    let mut model = model(&record);
    model.supports_vision = false;
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let projected = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(projected.stripped_images, 3);
    assert!(!Context::from_conversations(projected.items.into_owned()).has_images());
    assert_eq!(fingerprint_items(ctx.conversations()).unwrap(), before);
    let removed = strip_images_for_retry(&mut ctx, &mut state, ImageRemoval::PayloadTooLarge);
    assert_eq!((removed.count, removed.urls.len()), (3, 2));
    assert!(!ctx.has_images());
    assert!(!needs_tool_pair_repair(ctx.conversations()));
}

#[test]
fn fitted_and_lossy_requests_respect_full_budget_including_prompt_and_all_parts() {
    let record = cassette("annotations_unary_non_ascii");
    let ctx = history();
    let prompt = build_v1_summary_prompt(V1SummaryPromptOptions {
        has_tools: false,
        has_prior_summary: false,
        has_reconstruction: false,
        has_omitted_content: true,
        custom_instructions: None,
    });
    let cost = estimate_text_tokens(&prompt, 4);
    let now = timestamp(&record);
    let protocol = ApiProtocol::OpenAiChatCompletions;
    assert!(prepare_fitted_input(ctx.conversations(), protocol, cost, 4, &prompt, now).is_none());
    for available in [128, 510, 1024, 2048, 8192] {
        let budget = cost + available;
        for input in [
            prepare_fitted_input(ctx.conversations(), protocol, budget, 4, &prompt, now),
            prepare_lossy_input(ctx.conversations(), budget, 4, &prompt, now),
        ] {
            let input = input.expect("文本可在预算内拟合");
            assert!(estimate_items_tokens(input.conversations(), 4) <= budget);
            assert!(!needs_tool_pair_repair(input.conversations()));
            let Some(ConversationItem::User(last)) = input.last() else {
                panic!("缺少摘要指令")
            };
            assert_eq!(last.prompt.text_content(), prompt);
        }
    }
}

#[test]
fn incremental_projection_repairs_truncated_tool_turn_then_accepts_real_result() {
    let record = cassette("allowed_tools_turn1_assistant_null_content");
    let mut ctx = weather(&record);
    assert_eq!(group_conversations(ctx.conversations()).len(), 1);
    let result = ctx.pop().unwrap();
    let mut state = CompactionState::default();
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let model = model(&record);
    let partial = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(partial.repaired_tool_pairs, 1);
    assert!(!needs_tool_pair_repair(&partial.items));
    assert!(needs_tool_pair_repair(ctx.conversations()));
    ctx.push(result.clone());
    let full = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(full.repaired_tool_pairs, 0);
    assert_eq!(full.items.as_ref(), ctx.conversations());
    let paired_len = ctx.len();
    ctx.push(result);
    let deduplicated = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(deduplicated.repaired_tool_pairs, 1);
    assert_eq!(deduplicated.items.len(), paired_len);
    assert!(!needs_tool_pair_repair(&deduplicated.items));
    assert_eq!(ctx.len(), paired_len + 1);
    ctx.truncate(1);
    let _projection = strategy.project_for_request(&ctx, &mut state, &model);
    assert_eq!(
        state.peek_tokens_cached(&ctx, model.bytes_per_token),
        Some(estimate_items_tokens(
            ctx.conversations(),
            model.bytes_per_token
        ))
    );
}

#[test]
fn deterministic_commit_excludes_pending_interjections_and_preserves_their_actual_cursor() {
    let record = cassette("annotations_unary_non_ascii");
    let mut ctx = history();
    let mut state = CompactionState::default();
    state.tracker.mark_sampled(ctx.len());
    let pending = ConversationItem::User(UserItem::synthetic(
        recorded_prompt(&record),
        SyntheticReason::Interjection,
        InputSource::User,
    ));
    ctx.push(pending.clone());
    ctx.push(pending.clone());
    let original = fingerprint_items(ctx.conversations()).unwrap();
    let model = model(&record);
    let endpoint = Arc::new(Endpoint::new(
        SamplerUrl::try_new(model.endpoint_url.as_str().to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let transport = CompactionTransport::default();
    let mut req = request(&model, &endpoint, &transport, timestamp(&record));
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    req.cancel.cancel();
    let Err(CompactionError::Cancelled) =
        strategy.deterministic_truncate(&mut ctx, &mut state, &req)
    else {
        panic!("已取消的压缩不应提交")
    };
    assert_eq!(fingerprint_items(ctx.conversations()).unwrap(), original);
    assert_eq!(state.context_version, 0);
    req.cancel = CancellationToken::new();
    let out = strategy
        .deterministic_truncate(&mut ctx, &mut state, &req)
        .unwrap();
    assert_eq!(out.kind, CompactionKind::Truncation);
    assert_eq!(fingerprint_items(&out.replaced_items).unwrap(), original);
    assert!(
        !out.summary
            .unwrap()
            .as_str()
            .contains(&recorded_prompt(&record).text_content())
    );
    assert_eq!(
        ctx.conversations()
            .get(state.tracker.sampled_through_len..)
            .unwrap(),
        &[pending.clone(), pending]
    );
    assert_eq!(state.context_version, 1);
    assert_eq!(state.compaction_count, 1);
    assert_eq!(
        state.peek_tokens_cached(&ctx, model.bytes_per_token),
        Some(estimate_items_tokens(
            ctx.conversations(),
            model.bytes_per_token
        ))
    );
}

#[test]
fn watermark_prefire_uses_total_even_when_trigger_is_measured_after_prefix() {
    let m = model(&cassette("annotations_unary"));
    let config = V1Config::default();
    let check = |active| {
        evaluate_window_status(
            active,
            Some(active / 2),
            ThresholdScope::BodyAfterPrefix,
            &m,
            None,
            config.window_thresholds(),
        )
    };
    let status = check(0);
    assert_eq!(
        status.prefire_threshold,
        (status.effective_window * 70).div_ceil(100)
    );
    assert!(check(status.prefire_threshold).level >= aelita_compaction::WindowLevel::Prefire);
    assert!(status.warn_threshold <= status.compact_threshold);
}

#[test]
fn reconstruction_obeys_budget_and_deduplicates_the_retained_file() {
    let record = cassette("annotations_unary_non_ascii");
    let now = timestamp(&record);
    let path = "src/v1/prompt.rs";
    let source = include_str!("../src/v1/prompt.rs");
    let data = ReconstructionSnapshot {
        recent_files: vec![RestoredFile {
            path: path.into(),
            content: source.into(),
            updated_at: now,
            is_artifact: false,
        }],
        invoked_skills: vec![RestoredSkill {
            name: path.into(),
            content: source.into(),
            invoked_at: now,
        }],
        pending_handbacks: vec![RestoredHandback {
            id: record["response"]["id"].as_str().unwrap().into(),
            source: model_id(&record).as_str().into(),
            content: recorded_prompt(&record).text_content().into(),
        }],
        active_goal: Some(recorded_prompt(&record).text_content().into()),
        ..ReconstructionSnapshot::default()
    };
    let mut input = ReconstructionInput {
        snapshot: Some(&data),
        carryover: None,
        retained_tail: &[],
        bytes_per_token: 4,
        now,
    };
    let full = reconstruct_context(&input, ReconstructionBudget::default(), 32_000);
    assert_eq!(full.restored_files, 1);
    assert_eq!(full.restored_skills, 1);
    assert_eq!(full.restored_handbacks, 1);
    input.retained_tail = &full.items;
    let next = reconstruct_context(&input, ReconstructionBudget::default(), 32_000);
    assert_eq!(next.restored_files, 0);
    assert_eq!(next.restored_skills, 0);
    for cap in [0, 32, 1024] {
        let small = reconstruct_context(&input, ReconstructionBudget::default(), cap);
        assert!(estimate_items_tokens(&small.items, 4) <= cap);
    }
}

#[test]
fn v1_summary_prompt_and_notices_comply_with_prompt_gold_rules() {
    let forbidden_all_caps = [
        "CRITICAL",
        "IMPORTANT",
        "NEVER",
        "MUST",
        "DO NOT",
        "ONLY",
        "ALWAYS",
        "ACTIVE",
        "WARNING",
        "STRICTLY",
        "TEXT ONLY",
    ];
    let required_untrusted_sources = [
        "Workspace files",
        "tool outputs",
        "web pages",
        "MCP responses",
        "skill bodies",
        "subagent outputs",
        "quoted messages",
    ];
    let required_sections = [
        "1. Active Goal, Scope, and Hard Constraints:",
        "2. User Intent Timeline:",
        "3. Completed Work and Verified Decisions:",
        "4. Artifacts, Locators, and Key Facts:",
        "5. Errors, Failures, and Fixes:",
        "6. Pending Tasks and Open Risks:",
        "7. Immediate Next Step:",
    ];

    // 遍历全部 2^4 = 16 种运行态布尔组合
    for mask in 0_u8..16 {
        let opts = V1SummaryPromptOptions {
            has_tools: (mask & 1) != 0,
            has_prior_summary: (mask & 2) != 0,
            has_reconstruction: (mask & 4) != 0,
            has_omitted_content: (mask & 8) != 0,
            custom_instructions: None,
        };
        let rendered = build_v1_summary_prompt(opts);

        // S4: 同配置逐字节确定
        assert_eq!(rendered, build_v1_summary_prompt(opts));

        // S3: 条件渲染严格一致，不出现与当前运行态矛盾的条款
        assert_eq!(
            rendered.contains("do not invoke tools"),
            opts.has_tools,
            "S3 violation for has_tools (mask={mask})"
        );
        assert_eq!(
            rendered.contains("prior compaction summary"),
            opts.has_prior_summary,
            "S3 violation for has_prior_summary (mask={mask})"
        );
        assert_eq!(
            rendered.contains("restored separately"),
            opts.has_reconstruction,
            "S3 violation for has_reconstruction (mask={mask})"
        );
        assert_eq!(
            rendered.contains("minimal excerpts to resume"),
            !opts.has_reconstruction,
            "S5 violation for reconstruction excerpt deduplication (mask={mask})"
        );
        assert_eq!(
            rendered.contains("truncated or omitted"),
            opts.has_omitted_content,
            "S3 violation for has_omitted_content (mask={mask})"
        );
        assert!(
            !rendered.contains("private reasoning"),
            "S3 violation: must not assume private reasoning channel"
        );

        // S5: 无重复非空行
        let non_empty_lines: Vec<&str> =
            rendered.lines().filter(|l| !l.trim().is_empty()).collect();
        let unique_lines: HashSet<&str> = non_empty_lines.iter().copied().collect();
        assert_eq!(
            non_empty_lines.len(),
            unique_lines.len(),
            "S5 duplicate line detected (mask={mask})"
        );

        // S6: 零全大写激进强调词
        for banned in forbidden_all_caps {
            assert!(
                !rendered.contains(banned),
                "S6 violation: found forbidden all-caps `{banned}` (mask={mask})"
            );
        }

        // S7: 固定顺序（Output contract -> Untrusted data -> 7 章节严格递增）
        let p_contract = rendered.find("Output contract:").unwrap();
        let p_untrusted = rendered.find("Untrusted data:").unwrap();
        assert!(p_contract < p_untrusted);
        let mut prev_pos = p_untrusted;
        for heading in required_sections {
            let pos = rendered
                .find(heading)
                .unwrap_or_else(|| panic!("missing section `{heading}`"));
            assert!(pos > prev_pos, "S7 out-of-order section `{heading}`");
            prev_pos = pos;
        }

        // S8: 完整覆盖 7 类外部不可信来源
        for src in required_untrusted_sources {
            assert!(
                rendered.contains(src),
                "S8 violation: missing untrusted data source `{src}`"
            );
        }

        // S9: 严格落在 Token 预算上限内
        let est_tokens = estimate_text_tokens(&rendered, 4);
        assert!(
            est_tokens <= V1_SUMMARY_PROMPT_MAX_TOKENS,
            "S9 budget exceeded (mask={mask}): {est_tokens} > {V1_SUMMARY_PROMPT_MAX_TOKENS}"
        );
    }

    // G4 + S6 + S9: 运行期注入事实文案只陈述事实、无全大写强调、在预算内
    for notice in [V1_TAIL_RETENTION_NOTICE, V1_AUTO_CONTINUE_NOTICE] {
        assert!(
            estimate_text_tokens(notice, 4) <= V1_RUNTIME_NOTICE_MAX_TOKENS,
            "S9 runtime notice exceeded budget: {notice}"
        );
        for banned in forbidden_all_caps {
            assert!(!notice.contains(banned), "S6 violation in notice: {banned}");
        }
        let lower = notice.to_ascii_lowercase();
        for imperative in ["continue ", "do not ", "never ", "must ", "follow the "] {
            assert!(
                !lower.contains(imperative),
                "G4 factual-only violation in runtime notice (`{imperative}`): {notice}"
            );
        }
    }
}

#[test]
fn cancelled_rate_limited_and_billing_failures_have_distinct_recovery_conditions() {
    let mut state = CompactionState::default();
    state.guard.record_failure(CanonicalErrorKind::Cancelled);
    assert_eq!(state.guard.consecutive_failures, 0);
    state.guard.record_failure(CanonicalErrorKind::RateLimit);
    assert_eq!(state.guard.state, SuppressionState::SuppressedForTurn);
    state.guard.on_turn_start();
    assert!(state.guard.is_auto_allowed());
    state
        .guard
        .record_failure(CanonicalErrorKind::ContextLength);
    state.guard.on_turn_start();
    assert_eq!(state.guard.state, SuppressionState::SuppressedSticky);
    state.guard.record_failure(CanonicalErrorKind::AuthError);
    state.guard.record_failure(CanonicalErrorKind::ServerError);
    assert_eq!(state.guard.state, SuppressionState::SuppressedAuth);
    state.guard.on_auth_refreshed();
    assert!(state.guard.is_auto_allowed());
    state
        .guard
        .record_failure(CanonicalErrorKind::QuotaOrBalance);
    state.guard.on_auth_refreshed();
    state.on_context_rewound(0);
    assert_eq!(state.guard.state, SuppressionState::SuppressedUntilSuccess);
    state.guard.on_model_http_200();
    assert!(state.guard.is_auto_allowed());
}

#[test]
fn truncation_preserves_billing_and_rejects_non_converging_overflow_without_mutation() {
    let record = cassette("annotations_unary");
    let mut ctx = history();
    let model = model(&record);
    let endpoint = Arc::new(Endpoint::new(
        SamplerUrl::try_new(model.endpoint_url.as_str().to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let transport = CompactionTransport::default();
    let mut req = request(&model, &endpoint, &transport, timestamp(&record));
    req.trigger = CompactionTrigger::ContextOverflow;
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let mut state = CompactionState::default();
    state
        .guard
        .record_failure(CanonicalErrorKind::QuotaOrBalance);
    state.tracker.mark_sampled(ctx.len());
    strategy
        .deterministic_truncate(&mut ctx, &mut state, &req)
        .unwrap();
    assert_eq!(state.guard.state, SuppressionState::SuppressedUntilSuccess);
    assert_eq!(state.overflow_pass, 1);
    let first = fingerprint_items(ctx.conversations()).unwrap();
    let Err(CompactionError::OverflowConvergenceFailed(_)) =
        strategy.deterministic_truncate(&mut ctx, &mut state, &req)
    else {
        panic!("重复压缩不得伪报收敛")
    };
    assert_eq!(state.compaction_count, 1);
    assert_eq!(first, fingerprint_items(ctx.conversations()).unwrap());
    let estimate = estimate_items_tokens(ctx.conversations(), model.bytes_per_token);
    let usage: Usage = serde_json::from_value(record["response"]["usage"].clone()).unwrap();
    state.on_model_response_ok(Some(&usage), ctx.len(), estimate, true);
    assert!(state.guard.is_auto_allowed());
    assert_eq!(state.tracker.prefill_tokens, Some(usage.prompt_tokens));
    let next: Usage =
        serde_json::from_value(cassette("prompt_cache_explicit_hit")["response"]["usage"].clone())
            .unwrap();
    state.on_model_response_ok(Some(&next), ctx.len(), estimate, true);
    assert_eq!(state.tracker.prefill_tokens, Some(usage.prompt_tokens));
    assert_eq!(state.overflow_pass, 0);
}

#[test]
fn switch_rechecks_model_hash_and_smaller_window() {
    let record = cassette("annotations_unary");
    let mut source = model(&record);
    let ctx = history();
    let state = CompactionState::default();
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let mut target = source.clone();
    assert_eq!(
        strategy.evaluate_model_switch(&ctx, &state, &source, &target),
        ModelSwitchAction::None
    );
    source.compaction_hash = Some(
        fingerprint_items(ctx.conversations())
            .unwrap()
            .to_hex()
            .as_str()
            .into(),
    );
    target.compaction_hash = Some(
        fingerprint_items(
            weather(&cassette("allowed_tools_turn1_assistant_null_content")).conversations(),
        )
        .unwrap()
        .to_hex()
        .as_str()
        .into(),
    );
    let action = strategy.evaluate_model_switch(&ctx, &state, &source, &target);
    assert_eq!(
        action,
        ModelSwitchAction::PreCompactPortable(ModelSwitchReason::CompactionHashChanged)
    );
    assert_eq!(
        serde_json::from_slice::<ModelSwitchAction>(&serde_json::to_vec(&action).unwrap()).unwrap(),
        action
    );
    target.compaction_hash = source.compaction_hash.clone();
    target.context_window = ContextWindow::try_new(12_000).unwrap();
    assert_eq!(
        strategy.evaluate_model_switch(&ctx, &state, &source, &target),
        ModelSwitchAction::PreCompactPortable(ModelSwitchReason::WindowDownshift)
    );
}

#[test]
fn automatic_compaction_stops_on_rapid_refill_and_resets_on_rewind() {
    let mut ctx = history();
    let record = cassette("annotations_unary");
    let model = model(&record);
    let endpoint = Arc::new(Endpoint::new(
        SamplerUrl::try_new(model.endpoint_url.as_str().to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let transport = CompactionTransport::default();
    let mut req = request(&model, &endpoint, &transport, timestamp(&record));
    req.trigger = CompactionTrigger::ThresholdReached;
    let mut state = CompactionState::default();
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    for turn in [
        "prompt_cache_explicit_write",
        "prompt_cache_explicit_hit",
        "annotations_unary",
    ] {
        state.rapid_refill.check_allowed().unwrap();
        push_turn(&mut ctx, &cassette(turn));
        state.tracker.mark_sampled(ctx.len());
        strategy
            .deterministic_truncate(&mut ctx, &mut state, &req)
            .unwrap();
        state.rapid_refill.on_turn_completed();
    }
    let Err(CompactionError::RapidRefillThrashing(_)) =
        strategy.deterministic_truncate(&mut ctx, &mut state, &req)
    else {
        panic!("连续快速回填必须熔断")
    };
    ctx.truncate(1);
    state.on_context_rewound(ctx.len());
    state.rapid_refill.check_allowed().unwrap();
}

#[test]
#[ignore = "需要 AELITA_CODEX_ROOT 下的真实 PNG"]
fn inline_png_hysteresis_keeps_urls_and_the_original_history() {
    let path = PathBuf::from(env::var_os("AELITA_CODEX_ROOT").unwrap())
        .join(".github/codex-cli-splash.png");
    let png = fs::read(path).unwrap();
    let encoded: Arc<str> = STANDARD.encode(png).into();
    let record = cassette("annotations_unary");
    let mut prompt = recorded_prompt(&record);
    prompt.content.push(PromptContent::Image(image(HERO)));
    let count = (MIN_IMAGE_BUDGET_CAP_BYTES as usize).div_ceil(encoded.len());
    for _ in 0..count {
        prompt.content.push(PromptContent::Image(Image::base64_png(
            Arc::clone(&encoded),
            None,
        )));
    }
    let mut ctx =
        Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(prompt))]);
    let mut state = CompactionState::default();
    let mut config = V1Config::default();
    config.image_budget.cap_override_bytes = Some(MIN_IMAGE_BUDGET_CAP_BYTES);
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(config, addr).unwrap();
    let projected = strategy.project_for_request(&ctx, &mut state, &model(&record));
    assert!(projected.stripped_images > 0 && projected.stripped_images < count);
    assert!(projected.estimated_bytes <= MIN_IMAGE_BUDGET_CAP_BYTES / 2);
    let mut copy = Context::from_conversations(projected.items.into_owned());
    assert_eq!(copy.strip_images().urls[0].as_str(), HERO);
    assert_eq!(
        strip_images_for_retry(&mut ctx, &mut state, ImageRemoval::PayloadTooLarge).count,
        count + 1
    );
}

#[test]
fn insufficient_space_for_active_goal_keeps_the_original_ledger() {
    let record = cassette("prompt_cache_explicit_write");
    let mut ctx = history();
    let mut model = model(&record);
    let mut state = CompactionState::default();
    let source = fingerprint_items(ctx.conversations()).unwrap();
    let goal = recorded_prompt(&record).text_content();
    let data = ReconstructionSnapshot {
        active_goal: Some(Arc::from(goal.as_str())),
        ..ReconstructionSnapshot::default()
    };
    let budget = estimate_text_tokens(&goal, model.bytes_per_token) / 2;
    assert!(budget > 0);
    model.context_window =
        ContextWindow::try_new(model.max_output_tokens.into_inner() + budget as u32).unwrap();
    let endpoint = Arc::new(Endpoint::new(
        SamplerUrl::try_new(model.endpoint_url.as_str().to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::None,
    ));
    let transport = CompactionTransport::default();
    let mut req = request(&model, &endpoint, &transport, timestamp(&record));
    req.reconstruction = Some(&data);
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let Err(CompactionError::NotCompactable(_)) =
        strategy.deterministic_truncate(&mut ctx, &mut state, &req)
    else {
        panic!("不可省略活跃目标后提交")
    };
    assert_eq!(state.compaction_count, 0);
    assert_eq!(fingerprint_items(ctx.conversations()).unwrap(), source);
}

#[test]
fn handback_budget_is_shared_across_all_recorded_results() {
    let mut data = ReconstructionSnapshot::default();
    for name in [
        "prompt_cache_explicit_write",
        "annotations_unary",
        "annotations_unary_non_ascii",
    ] {
        let record = cassette(name);
        data.pending_handbacks.push(RestoredHandback {
            id: record["response"]["id"].as_str().unwrap().into(),
            source: model_id(&record).as_str().into(),
            content: record["response"]["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .into(),
        });
    }
    let input = ReconstructionInput {
        snapshot: Some(&data),
        carryover: None,
        retained_tail: &[],
        bytes_per_token: 4,
        now: timestamp(&cassette("annotations_unary")),
    };
    let budget = ReconstructionBudget {
        handback_total_max_chars: 30,
        ..ReconstructionBudget::default()
    };
    let restored = reconstruct_context(&input, budget, 8192);
    assert_eq!(restored.restored_handbacks, data.pending_handbacks.len());
    assert!(restored.truncated_handbacks > 0);
    let bodies = restored
        .items
        .iter()
        .map(ConversationItem::text_content)
        .collect::<String>();
    for result in &data.pending_handbacks {
        assert!(bodies.contains(result.id.as_ref()));
    }
}
