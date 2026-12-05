#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::str_to_string
)]

use std::hint::black_box;
use std::io::Error as IoError;
use std::sync::Arc;
use std::time::Instant;

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, QueueRecord, apply_record, claim_by_id,
};
use aelita_compaction::util::fingerprint::fingerprint_items;
use aelita_compaction::util::projection::project_context_for_request;
use aelita_compaction::util::token::estimate_items_tokens;
use aelita_compaction::v1::{ImageBudgetPolicy, PruningPolicy};
use aelita_compaction::{CompactionState, ModelWindowSpec};
use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookChain, HookEntryConfig, HookFuture, HookPointSet,
    PreToolUseContext, PreToolUseHookOutcome,
};
use aelita_permission::{
    CompiledPolicy, MatchTarget, PermissionRule, PolicyLock, RuleAction, RuleLayer, TargetMatcher,
    ToolSelector, truncate_utf8_bytes as perm_truncate_utf8_bytes,
};
use aelita_protocol_serialization::{
    ApiProtocol, InferenceConfig, MaxOutputTokens, SerializationRequest, ToolDefinition,
    ToolsConfig, serialize_request_into,
};
use aelita_sampler::{DoomLoopConfig, DoomLoopDetector, SseStream, peek_doom_loop_bytes};
use aelita_tool_executor::{
    DefaultTurnToolExecutor, ToolExecutorConfig, ensure_tool_result_pairing,
};
use aelita_tool_search::{
    ArenaBm25SearchIndex, ToolSearchEngine, ToolSearchQuery, ToolSearchScratch,
};
use aelita_tools::{
    JsonSchemaDynTool, SchemaPrepareConfig, ServiceMap, ToolDescriptor, ToolKind, ToolOutput,
    ToolRegistryBuilder, ToolSessionState, ToolSource, TurnExecContext, TurnToolExecutor,
    TurnToolExecutorExt,
};
use aelita_types::basic_types::{ContentBlock, Image, Text, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    ContextWindow, EndpointUrl, MediaUrl, ModelId, PromptId, ResponseId, SessionId, Timestamp,
    ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::ReasoningEffort;
use bytes::Bytes;
use futures::{StreamExt, stream};
use serde_json::json;
use smallvec::SmallVec;
use tokio_util::sync::CancellationToken;

fn report(name: &str, iters: u64, elapsed_ns: u128) {
    let per_iter_us = (elapsed_ns as f64) / (iters as f64) / 1_000.0;
    println!(
        "BENCH | {name:<42} | iters={iters:<6} | total_ms={:>9.3} | per_iter_us={:>10.3}",
        (elapsed_ns as f64) / 1_000_000.0,
        per_iter_us
    );
}

#[derive(Debug)]
struct SyncNoopHook {
    name: String,
}
impl AgentLoopHook for SyncNoopHook {
    fn name(&self) -> &str {
        &self.name
    }
    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

#[tokio::test]
#[ignore = "run explicitly in --release for baseline/after perf comparison"]
async fn run_all_perf_benchmarks() {
    // B1: SSE framing of a 1 MiB single line arriving in 1 KiB chunks
    {
        let mut raw = Vec::with_capacity(1024 * 1024 + 16);
        raw.extend_from_slice(b"data: ");
        raw.resize(1024 * 1024 + 6, b'a');
        raw.extend_from_slice(b"\n\n");
        let chunks: Vec<Bytes> = raw.chunks(1024).map(Bytes::copy_from_slice).collect();
        let iters = 3u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let iter = chunks.iter().cloned().map(Ok::<Bytes, IoError>);
            let mut s = SseStream::new(stream::iter(iter));
            let ev = s.next().await.unwrap().unwrap();
            black_box(ev.data.len());
        }
        report("B1_sse_1mb_line_1kb_chunks", iters, t0.elapsed().as_nanos());
    }

    // B2a: DoomLoopDetector with 2,500 distinct confident triggers in one SSE frame
    {
        let mut triggers = Vec::with_capacity(2500);
        for i in 0..2500usize {
            triggers.push(format!(
                "tail_repetition:{:06}@thinking",
                if i % 2 == 0 { 2 } else { 3 }
            ));
            // make unique raw strings by varying leading zeros up to 256B
            let pad = "0".repeat((i % 120) + 1);
            let t = 2 + (i / 120);
            triggers[i] = format!("tail_repetition:{pad}{t}@thinking");
        }
        let payload = serde_json::to_vec(&json!({
            "type": "response.doom_loop_check",
            "doom_loop_check": { "triggers": triggers }
        }))
        .unwrap();
        let iters = 5u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let mut det = DoomLoopDetector::new(DoomLoopConfig::default());
            let insp = det.inspect_bytes("response.doom_loop_check", &payload);
            black_box(insp.abort_triggers.map(|v| v.len()));
        }
        report(
            "B2a_doom_loop_2500_triggers",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B2b: DoomLoop peek on clean 8 KiB SSE data frame
    {
        let clean = vec![b'x'; 8192];
        let iters = 20_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(peek_doom_loop_bytes(black_box(&clean)));
        }
        report(
            "B2b_doom_loop_peek_clean_8kb",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B3: ToolSearch BM25 index on 2,000 tools (normal query + adversarial long token query)
    {
        let handler: aelita_tools::RawToolHandler =
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
        let mut builder = ToolRegistryBuilder::new();
        for i in 0..2000usize {
            let tool = JsonSchemaDynTool::try_new(
                ToolDescriptor::deferred(
                    ToolName::try_new(Arc::<str>::from(format!("mcp__srv_{}__op_{i}", i % 40)))
                        .unwrap(),
                    format!("Execute database sql query record operation number {i} on server {}", i % 40),
                    ToolSource::Mcp {
                        server: Arc::from(format!("srv_{}", i % 40)),
                    },
                    ToolKind::Read,
                ),
                json!({"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer"}}}),
                SchemaPrepareConfig::default(),
                true,
                Arc::clone(&handler),
            )
            .unwrap();
            builder.register_external(Arc::new(tool));
        }
        let reg = Arc::new(builder.build().unwrap());
        let index = ArenaBm25SearchIndex::build(&reg);
        let mut scratch = ToolSearchScratch::with_capacity(reg.len());
        let mut out = SmallVec::new();

        let q_normal = ToolSearchQuery::with_limit("database sql op_1234", 5);
        let iters = 2_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(index.search(&reg, &q_normal, &mut scratch, &mut out));
            black_box(out.len());
        }
        report(
            "B3a_tool_search_2000_normal",
            iters,
            t0.elapsed().as_nanos(),
        );

        let adv = format!("+{}", "a_b_".repeat(4000));
        let q_adv = ToolSearchQuery::with_limit(adv, 5);
        let iters_adv = 3u64;
        let t0 = Instant::now();
        for _ in 0..iters_adv {
            black_box(index.search(&reg, &q_adv, &mut scratch, &mut out));
            black_box(out.len());
        }
        report(
            "B3b_tool_search_2000_adv_16kb",
            iters_adv,
            t0.elapsed().as_nanos(),
        );
    }

    // B4: PromptPendingQueue burst of 3,000 Push + Replace + claim_by_id
    {
        let iters = 3u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let mut q = PromptPendingQueue::default();
            let mut ids = Vec::with_capacity(3000);
            for i in 0..3000i64 {
                let id = PromptId::now_v7();
                ids.push(id);
                black_box(apply_record(
                    &mut q,
                    QueueRecord::Push {
                        prompt: Prompt {
                            id,
                            source: PromptSource::User,
                            delivery: Delivery::FollowUp,
                            created_at: Timestamp::new(i + 1),
                            trust: TrustLevel::Human,
                            content: vec![PromptContent::text("hello")],
                        },
                        follow_up: FollowUpMode::Single,
                    },
                ));
            }
            for &id in ids.iter().rev() {
                black_box(claim_by_id(&mut q, id));
            }
        }
        report(
            "B4_prompt_queue_3000_push_claim",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B5: Full-context token estimation over 500 growing turns
    {
        let model = ModelId::try_new(Arc::<str>::from("m-1")).unwrap();
        let mut ctx = Context::new();
        let t0 = Instant::now();
        let mut total = 0u64;
        for i in 0..500usize {
            ctx.push(ConversationItem::User(UserItem::from_prompt(Prompt {
                id: PromptId::now_v7(),
                source: PromptSource::User,
                delivery: Delivery::Steering,
                created_at: Timestamp::new(i as i64),
                trust: TrustLevel::Human,
                content: vec![PromptContent::text("user turn message payload ".repeat(10))],
            })));
            ctx.push(ConversationItem::Assistant(AssistantItem::new(
                ResponseId::now_v7(),
                Timestamp::new(i as i64 + 1),
                model.clone(),
                ReasoningEffort::None,
                vec![ContentBlock::Text(Text::plain(
                    "assistant reply payload ".repeat(15),
                ))],
            )));
            total = total.wrapping_add(estimate_items_tokens(ctx.conversations(), 4));
        }
        black_box(total);
        report("B5_token_est_500_growing_turns", 1, t0.elapsed().as_nanos());
    }

    // B6a: Permission truncate_utf8_bytes on 200 KiB text
    {
        let big = "a".repeat(200_000);
        let iters = 2_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(perm_truncate_utf8_bytes(black_box(&big), 150_000).len());
        }
        report(
            "B6a_perm_truncate_utf8_200kb",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B6b: CompiledPolicy evaluate with 200 rules & 16 targets
    {
        let mut rules = Vec::with_capacity(200);
        for i in 0..200usize {
            rules.push(PermissionRule {
                layer: RuleLayer::Project,
                action: RuleAction::Allow,
                tool: match i % 4 {
                    0 => ToolSelector::Kind {
                        kind: ToolKind::Write,
                    },
                    1 => ToolSelector::McpServer {
                        server: Arc::from(format!("srv_{}", i % 20)),
                    },
                    2 => ToolSelector::Glob {
                        pattern: Arc::from(format!("mcp__srv_{}__*", i % 20)),
                    },
                    _ => ToolSelector::Exact {
                        name: ToolName::try_new(Arc::<str>::from(format!("tool_{i}"))).unwrap(),
                    },
                },
                target: Some(TargetMatcher::Glob {
                    kind: None,
                    pattern: Arc::from(format!("/workspace/dir_{}/*", i % 30)),
                }),
                reason: None,
            });
        }
        let policy = CompiledPolicy::compile(rules, &PolicyLock::default()).unwrap();
        let desc = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
            "read",
            ToolKind::Read,
        );
        let targets: Vec<MatchTarget> = (0..16)
            .map(|i| MatchTarget {
                kind: Arc::from("path"),
                value: Arc::from(format!("/workspace/dir_{i}/file.rs")),
                is_read_only: Some(true),
            })
            .collect();
        let iters = 2_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(policy.evaluate(desc.name.as_str(), Some(&desc), &targets));
        }
        report(
            "B6b_perm_eval_200rules_16targets",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B7: Compaction project_context_for_request + fingerprint_items on 400-item Context
    {
        let model = ModelId::try_new(Arc::<str>::from("m-1")).unwrap();
        let mut ctx = Context::new();
        for i in 0..200usize {
            let cid = ToolCallId::try_new(Arc::<str>::from(format!("c_{i}"))).unwrap();
            let tn = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();
            ctx.push(ConversationItem::Assistant(AssistantItem::new(
                ResponseId::now_v7(),
                Timestamp::new(i as i64),
                model.clone(),
                ReasoningEffort::None,
                vec![ContentBlock::ToolUse(ToolUse::new(
                    cid.clone(),
                    tn,
                    ToolInput::new(json!({"path": format!("src/f_{i}.rs")})),
                ))],
            )));
            ctx.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
                cid,
                "fn main() { println!(\"hello\"); }\n".repeat(10),
            )));
        }
        let state = CompactionState::default();
        let spec = ModelWindowSpec::new(
            model,
            ApiProtocol::AnthropicMessages,
            EndpointUrl::try_new(Arc::<str>::from("https://api.anthropic.com/v1")).unwrap(),
            ContextWindow::try_new(200_000).unwrap(),
            MaxOutputTokens::try_new(8_192).unwrap(),
        );
        let iters = 100u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let p = project_context_for_request(
                &ctx,
                &state,
                &spec,
                PruningPolicy::default(),
                ImageBudgetPolicy::default(),
            );
            black_box(p.items.len());
        }
        report(
            "B7a_compaction_project_400items",
            iters,
            t0.elapsed().as_nanos(),
        );

        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(fingerprint_items(ctx.conversations()));
        }
        report(
            "B7b_compaction_fingerprint_400items",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B8: HookChain 20 sync hooks, 10,000 dispatches of on_pre_tool_use
    {
        let mut chain = HookChain::new();
        for i in 0..20usize {
            let mut cfg = HookEntryConfig::default();
            if i < 19 {
                cfg.points = Some(HookPointSet::of(CoreHookPoint::TurnEnd));
            } else {
                cfg.points = Some(HookPointSet::of(CoreHookPoint::PreToolUse));
            }
            chain
                .try_push_with_config(
                    Box::new(SyncNoopHook {
                        name: format!("h_{i}"),
                    }),
                    cfg,
                )
                .unwrap();
        }
        let sid = SessionId::now_v7();
        let cid = ToolCallId::try_new(Arc::<str>::from("call_1")).unwrap();
        let desc = ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
            "read",
            ToolKind::Read,
        );
        let input = ToolInput::new(json!({"path": "a.rs"}));
        let services = ServiceMap::new();
        let ctx = Context::new();
        let iters = 10_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let res = chain
                .on_pre_tool_use(PreToolUseContext {
                    session_id: sid,
                    turn: TurnIndex::new(1),
                    tool_call_id: &cid,
                    tool_name: &desc.name,
                    ordinal: 0,
                    descriptor: &desc,
                    input: &input,
                    raw_arguments: None,
                    context: &ctx,
                    subagent: None,
                    services: &services,
                })
                .await
                .unwrap();
            black_box(res);
        }
        report(
            "B8_hooks_20entries_1sub_pre_tool",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B9: AssistantItem::has_visible_content on 500 KiB text + strip_images_by_url
    {
        let model = ModelId::try_new(Arc::<str>::from("m-1")).unwrap();
        let asst = AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1),
            model,
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain(
                "hello world ".repeat(40_000),
            ))],
        );
        let iters = 5_000u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(asst.has_visible_content());
        }
        report(
            "B9a_assistant_has_visible_500kb",
            iters,
            t0.elapsed().as_nanos(),
        );

        let urls: Vec<MediaUrl> = (0..50)
            .map(|i| {
                MediaUrl::try_new(Arc::<str>::from(format!("https://img.example/{i}.png"))).unwrap()
            })
            .collect();
        let mut base_ctx = Context::new();
        for i in 0..200usize {
            base_ctx.push(ConversationItem::User(UserItem::from_prompt(Prompt {
                id: PromptId::now_v7(),
                source: PromptSource::User,
                delivery: Delivery::Steering,
                created_at: Timestamp::new(i as i64),
                trust: TrustLevel::Human,
                content: vec![PromptContent::Image(Image::from_url(
                    MediaUrl::try_new(Arc::<str>::from(format!(
                        "https://img.example/{}.png",
                        i % 50
                    )))
                    .unwrap(),
                    None,
                ))],
            })));
        }
        let iters_s = 200u64;
        let t0 = Instant::now();
        for _ in 0..iters_s {
            let mut c = base_ctx.fork();
            black_box(c.strip_images_by_url(&urls));
        }
        report(
            "B9b_context_strip_200imgs_50urls",
            iters_s,
            t0.elapsed().as_nanos(),
        );
    }

    // B10: Protocol serialization with 20 strict RawJson tool schemas
    {
        let model = ModelId::try_new(Arc::<str>::from("gpt-5")).unwrap();
        let mut props = serde_json::Map::new();
        let mut req_keys = Vec::new();
        for k in 0..40usize {
            let key = format!("field_{k}");
            props.insert(key.clone(), json!({"type": "string"}));
            req_keys.push(json!(key));
        }
        let raw_schema = serde_json::to_string(&json!({
            "type": "object",
            "properties": props,
            "required": req_keys,
            "additionalProperties": false
        }))
        .unwrap();
        let names: Vec<ToolName> = (0..20)
            .map(|i| ToolName::try_new(Arc::<str>::from(format!("tool_{i}"))).unwrap())
            .collect();
        let defs: Vec<ToolDefinition<'_>> = names
            .iter()
            .map(|n| {
                ToolDefinition::from_raw_schema(n, Some("desc"), &raw_schema).with_strict(true)
            })
            .collect();
        let ctx = Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(
            Prompt {
                id: PromptId::now_v7(),
                source: PromptSource::User,
                delivery: Delivery::Steering,
                created_at: Timestamp::new(1),
                trust: TrustLevel::Human,
                content: vec![PromptContent::text("hello")],
            },
        ))]);
        let defs_slice = defs.as_slice();
        let tools_cfg = ToolsConfig::try_new(Some(&defs_slice), &[], None, None).unwrap();
        let cfg = InferenceConfig::new(&model, MaxOutputTokens::try_new(4096).unwrap())
            .with_tools(tools_cfg);
        let req = SerializationRequest::new(&ctx, &cfg);
        let mut buf = Vec::with_capacity(64 * 1024);
        let iters = 500u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            buf.clear();
            serialize_request_into(ApiProtocol::OpenAiResponses, &req, &mut buf).unwrap();
            black_box(buf.len());
        }
        report(
            "B10_ser_20_strict_raw_schemas",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B11a: ensure_tool_result_pairing on valid 1,000-item history
    {
        let model = ModelId::try_new(Arc::<str>::from("m-1")).unwrap();
        let mut items = Vec::with_capacity(1000);
        for i in 0..500usize {
            let cid = ToolCallId::try_new(Arc::<str>::from(format!("c_{i}"))).unwrap();
            let tn = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();
            items.push(ConversationItem::Assistant(AssistantItem::new(
                ResponseId::now_v7(),
                Timestamp::new(i as i64),
                model.clone(),
                ReasoningEffort::None,
                vec![ContentBlock::ToolUse(ToolUse::new(
                    cid.clone(),
                    tn,
                    ToolInput::new(json!({})),
                ))],
            )));
            items.push(ConversationItem::ToolResult(ToolResultItem::with_outputs(
                cid,
                vec![ToolExecOutput::text("ok", None)],
                false,
            )));
        }
        let iters = 500u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(ensure_tool_result_pairing(&mut items));
        }
        report(
            "B11a_pairing_valid_1000items",
            iters,
            t0.elapsed().as_nanos(),
        );
    }

    // B11b: DefaultTurnToolExecutor 100 concurrent calls scheduling overhead
    {
        let handler: aelita_tools::RawToolHandler =
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
        let tool = JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("fast_read")).unwrap(),
                "fast",
                ToolKind::Read,
            ),
            json!({"type":"object","properties":{}}),
            SchemaPrepareConfig::default(),
            true,
            handler,
        )
        .unwrap();
        let mut builder = ToolRegistryBuilder::new();
        builder.register_core_dyn(Arc::new(tool));
        let reg = Arc::new(builder.build().unwrap());
        let tn = ToolName::try_new(Arc::<str>::from("fast_read")).unwrap();
        let iters = 20u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            let mut state = ToolSessionState::new(Arc::clone(&reg));
            let mut exec = std::pin::pin!(DefaultTurnToolExecutor::new(
                ToolExecutorConfig::default(),
                TurnExecContext {
                    session_id: SessionId::now_v7(),
                    turn: TurnIndex::new(1),
                    services: Arc::new(ServiceMap::new()),
                    observation: None,
                    turn_token: CancellationToken::new(),
                },
                Arc::clone(&reg),
                None,
                &mut state,
            ));
            for i in 0..100u32 {
                let cid = ToolCallId::try_new(Arc::<str>::from(format!("c_{i}"))).unwrap();
                exec.as_mut().push_call(
                    ToolUse::new(cid, tn.clone(), ToolInput::new(json!({})))
                        .with_raw_arguments("{}"),
                );
            }
            exec.as_mut().finish_stream();
            let mut count = 0usize;
            while let Some(out) = exec.as_mut().next_outcome().await {
                black_box(out);
                count += 1;
            }
            assert_eq!(count, 100);
        }
        report(
            "B11b_executor_100_calls_batch",
            iters,
            t0.elapsed().as_nanos(),
        );
    }
}
