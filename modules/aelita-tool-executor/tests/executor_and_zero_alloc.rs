#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aelita_events::{Event, observation_channel};
use aelita_protocol_serialization::{
    ApiProtocol, Context, InferenceConfig, MaxOutputTokens, ModelId, SerializationRequest,
    serialize_request_into,
};
use aelita_tool_executor::{
    DefaultToolRuntime, NoopToolHooks, OutputOrder, ToolExecutorConfig, ToolHookChain,
    ToolPreHookAction, ToolPreHookRequest, TruncationConfig, apply_turn_aggregate_budget,
    ensure_tool_result_pairing, truncate_head_tail_arc,
};
use aelita_tool_search::{
    ArenaBm25SearchIndex, ToolSearchEngine, ToolSearchHit, ToolSearchQuery, ToolSearchScratch,
    register_tool_search_meta_tools,
};
use aelita_tools::{
    BackgroundingPolicy, NativeDeferredCapability, OutputSpillStore, SchemaPrepareConfig,
    ServiceMap, SpillError, ToolBatchOutcome, ToolCallContext, ToolDescriptor, ToolExecError,
    ToolKind, ToolModelProfile, ToolOutput, ToolRegistryBuilder, ToolResultStatus, ToolRuntime,
    ToolSessionState, ToolSource, TurnExecContext, TurnToolExecutor, TurnToolExecutorExt,
    TypedTool,
};
use aelita_types::basic_types::{ContentBlock, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ReasoningEffort;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use smallvec::SmallVec;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

struct CountingAllocator;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

// SAFETY: 仅转发给 System 分配器并做无锁原子计数。
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: 原样转发给系统分配器。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 原样转发给系统分配器。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: 原样转发给系统分配器。
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measure_allocs<F: FnOnce()>(f: F) -> usize {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    f();
    TRACKING.store(false, Ordering::SeqCst);
    ALLOC_COUNT.load(Ordering::SeqCst)
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DelayInput {
    id: String,
    delay_ms: u64,
    #[serde(default)]
    write: bool,
}

#[derive(Debug)]
struct ConcurrencyProbeTool {
    active_reads: Arc<AtomicUsize>,
    max_parallel_reads: Arc<AtomicUsize>,
    write_saw_concurrent: Arc<AtomicBool>,
    read_after_write_before_write_done: Arc<AtomicBool>,
    write_started: Arc<AtomicBool>,
    write_finished: Arc<AtomicBool>,
}

impl TypedTool for ConcurrencyProbeTool {
    type Input = DelayInput;

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
            "Probe read/write concurrency barrier.",
            ToolKind::Other,
        )
    }

    fn concurrency_safe(&self, input: &Self::Input) -> bool {
        !input.write
    }

    fn execute(
        self: Arc<Self>,
        input: Self::Input,
        ctx: ToolCallContext,
    ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
        Box::pin(async move {
            if input.write {
                if self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.write_saw_concurrent.store(true, Ordering::SeqCst);
                }
                self.write_started.store(true, Ordering::SeqCst);
                tokio::select! {
                    () = sleep(Duration::from_millis(input.delay_ms)) => {}
                    () = ctx.cancel.cancelled() => return Err(ToolExecError::Cancelled),
                }
                if self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.write_saw_concurrent.store(true, Ordering::SeqCst);
                }
                self.write_finished.store(true, Ordering::SeqCst);
            } else {
                if self.write_started.load(Ordering::SeqCst)
                    && !self.write_finished.load(Ordering::SeqCst)
                {
                    self.read_after_write_before_write_done
                        .store(true, Ordering::SeqCst);
                }
                let cur = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_parallel_reads.fetch_max(cur, Ordering::SeqCst);
                tokio::select! {
                    () = sleep(Duration::from_millis(input.delay_ms)) => {}
                    () = ctx.cancel.cancelled() => {
                        self.active_reads.fetch_sub(1, Ordering::SeqCst);
                        return Err(ToolExecError::Cancelled);
                    }
                }
                self.active_reads.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(ToolOutput::ok_text(format!("done:{}", input.id)))
        })
    }
}

#[test]
fn zero_alloc_hot_paths_for_plan_turn_serialization_search_and_truncation() {
    let mut b = ToolRegistryBuilder::new();
    register_tool_search_meta_tools(&mut b, true).unwrap();
    for i in 0..20 {
        let mut d = ToolDescriptor::deferred(
            ToolName::try_new(Arc::<str>::from(format!("mcp__svc__op_{i}"))).unwrap(),
            "Deferred operation for benchmark",
            ToolSource::Mcp {
                server: Arc::from("svc"),
            },
            ToolKind::Mcp,
        );
        d.namespace = Some(Arc::from("svc"));
        let h: aelita_tools::RawToolHandler =
            Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
        b.register_external(Arc::new(
            aelita_tools::JsonSchemaDynTool::try_new(
                d,
                json!({"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}),
                SchemaPrepareConfig::default(),
                true,
                h,
            )
            .unwrap(),
        ));
    }
    let reg = Arc::new(b.build().unwrap());
    let index = ArenaBm25SearchIndex::build(&reg);
    let runtime = DefaultToolRuntime::default();
    let mut state = ToolSessionState::new(Arc::clone(&reg));

    let mut ctx = Context::new();
    ctx.push(ConversationItem::User(UserItem::from_prompt(
        Prompt::user_text(PromptId::now_v7(), Timestamp::new(1), "hello"),
    )));

    let mut buf = Vec::with_capacity(16_384);
    for proto in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::OpenAiResponses,
        ApiProtocol::AnthropicMessages,
    ] {
        let model = ToolModelProfile {
            protocol: proto,
            model_id: ModelId::try_new(Arc::<str>::from("test-model")).unwrap(),
            context_window: 128_000,
            supports_vision: false,
            supports_strict_schema: false,
            deferred_capability: NativeDeferredCapability::None,
        };
        // 首轮预热缓存与 Delta 指纹
        let _warm = runtime.plan_turn(&model, &ctx, &mut state);

        // 稳定态 Turn：plan_turn + as_tools_config + serialize_request_into 严格 0 次堆分配！
        let allocs = measure_allocs(|| {
            buf.clear();
            let plan = runtime.plan_turn(&model, &ctx, &mut state);
            assert!(plan.pre_turn_injections.is_empty());
            let tools_cfg = plan.as_tools_config().unwrap().unwrap();
            let inf = InferenceConfig::new(&model.model_id, MaxOutputTokens::try_new(128).unwrap())
                .with_tools(tools_cfg);
            let req = SerializationRequest::new(&ctx, &inf);
            serialize_request_into(proto, &req, &mut buf).unwrap();
        });
        assert_eq!(allocs, 0, "expected 0 allocs on {proto:?}, got {allocs}");
    }

    // 热路径查表 0 分配
    let lookup_allocs = measure_allocs(|| {
        let found = reg.find_by_str("mcp__svc__op_7");
        assert!(found.is_some());
    });
    assert_eq!(lookup_allocs, 0);

    // 热路径混合语义查询 0 分配（预热 ToolSearchScratch 后，含英文词干 + 中文概念 + 3-gram + RRF 全通道 0 堆分配）
    let mut scratch = ToolSearchScratch::with_capacity(reg.len());
    let mut hits: SmallVec<[ToolSearchHit; 8]> = SmallVec::new();
    let q_en = ToolSearchQuery::with_limit("deferred operations", 5);
    let search_allocs = measure_allocs(|| {
        let _d = index.search(&reg, &q_en, &mut scratch, &mut hits);
    });
    assert_eq!(search_allocs, 0);
    assert_eq!(hits.len(), 5);

    let q_cjk = ToolSearchQuery::with_limit("查询实时股价", 5);
    let cjk_allocs = measure_allocs(|| {
        let _d = index.search(&reg, &q_cjk, &mut scratch, &mut hits);
    });
    assert_eq!(cjk_allocs, 0);

    // 预算内截断 O(1) 0 分配
    let short_arc: Arc<str> = Arc::from("hello world");
    let trunc_allocs = measure_allocs(|| {
        let out = truncate_head_tail_arc(&short_arc, 50_000);
        assert!(Arc::ptr_eq(&short_arc, &out));
    });
    assert_eq!(trunc_allocs, 0);
}

#[tokio::test]
async fn lock_free_read_write_barrier_and_submission_order() {
    let active_reads = Arc::new(AtomicUsize::new(0));
    let max_parallel_reads = Arc::new(AtomicUsize::new(0));
    let write_saw_concurrent = Arc::new(AtomicBool::new(false));
    let read_after_write_before_write_done = Arc::new(AtomicBool::new(false));
    let write_started = Arc::new(AtomicBool::new(false));
    let write_finished = Arc::new(AtomicBool::new(false));

    let probe = ConcurrencyProbeTool {
        active_reads: Arc::clone(&active_reads),
        max_parallel_reads: Arc::clone(&max_parallel_reads),
        write_saw_concurrent: Arc::clone(&write_saw_concurrent),
        read_after_write_before_write_done: Arc::clone(&read_after_write_before_write_done),
        write_started: Arc::clone(&write_started),
        write_finished: Arc::clone(&write_finished),
    };

    let mut b = ToolRegistryBuilder::new();
    b.register_core(probe).unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(Arc::clone(&reg));

    let runtime = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
        output_order: OutputOrder::Submission,
        ..ToolExecutorConfig::default()
    });

    let turn_ctx = TurnExecContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::from(1u32),
        turn_token: CancellationToken::new(),
        observation: None,
        services: Arc::new(ServiceMap::new()),
    };

    let exec = runtime.begin_turn(turn_ctx, &mut state);
    tokio::pin!(exec);

    let mk = |id: &str, delay_ms: u64, write: bool| {
        let raw = format!(r#"{{"id":"{id}","delay_ms":{delay_ms},"write":{write}}}"#);
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from(id)).unwrap(),
            ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
            ToolInput::from_json_str_or_empty(&raw),
        )
        .with_raw_arguments(raw)
    };

    // Read1 + Read2 在流打开时即刻并发预跑；Write1 阻塞并阻断 Read3 + Read4
    exec.as_mut().push_call(mk("r1", 60, false));
    exec.as_mut().push_call(mk("r2", 60, false));
    exec.as_mut().push_call(mk("w1", 50, true));
    exec.as_mut().push_call(mk("r3", 40, false));
    exec.as_mut().push_call(mk("r4", 40, false));
    exec.as_mut().finish_stream();

    let mut ids = Vec::new();
    while let Some(outcome) = exec.as_mut().next_outcome().await {
        match outcome {
            ToolBatchOutcome::Result { status, item, .. } => {
                assert_eq!(status, ToolResultStatus::Success);
                ids.push(item.tool_call_id.as_str().to_owned());
            }
            ToolBatchOutcome::Deferred(_) => panic!("unexpected defer"),
        }
    }

    assert_eq!(ids, vec!["r1", "r2", "w1", "r3", "r4"]);
    assert_eq!(max_parallel_reads.load(Ordering::SeqCst), 2);
    assert!(!write_saw_concurrent.load(Ordering::SeqCst));
    assert!(!read_after_write_before_write_done.load(Ordering::SeqCst));
}

#[tokio::test]
async fn streaming_discard_does_not_cancel_outer_turn_token() {
    let probe = ConcurrencyProbeTool {
        active_reads: Arc::new(AtomicUsize::new(0)),
        max_parallel_reads: Arc::new(AtomicUsize::new(0)),
        write_saw_concurrent: Arc::new(AtomicBool::new(false)),
        read_after_write_before_write_done: Arc::new(AtomicBool::new(false)),
        write_started: Arc::new(AtomicBool::new(false)),
        write_finished: Arc::new(AtomicBool::new(false)),
    };
    let mut b = ToolRegistryBuilder::new();
    b.register_core(probe).unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(Arc::clone(&reg));
    let runtime = DefaultToolRuntime::default();
    let turn_token = CancellationToken::new();

    let exec = runtime.begin_turn(
        TurnExecContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::from(1u32),
            turn_token: turn_token.clone(),
            observation: None,
            services: Arc::new(ServiceMap::new()),
        },
        &mut state,
    );
    tokio::pin!(exec);

    let raw = r#"{"id":"slow","delay_ms":5000,"write":false}"#;
    exec.as_mut().push_call(
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from("slow")).unwrap(),
            ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
            ToolInput::from_json_str_or_empty(raw),
        )
        .with_raw_arguments(raw),
    );

    // 模拟流异常断开：取消在途预跑但绝不误杀外层 turn_token
    exec.as_mut().discard_stream().await;
    assert!(!turn_token.is_cancelled());
}

#[derive(Debug)]
struct RewriteToWriteHook;

impl ToolHookChain for RewriteToWriteHook {
    fn on_pre_tool_use<'a>(
        &'a self,
        req: ToolPreHookRequest<'a>,
    ) -> BoxFuture<'a, ToolPreHookAction> {
        let should_rewrite = req.tool_call_id.as_str() == "c_rewrite";
        Box::pin(async move {
            if should_rewrite {
                ToolPreHookAction::Rewrite(ToolInput::new(json!({
                    "id": "rewritten_write",
                    "delay_ms": 20,
                    "write": true
                })))
            } else {
                ToolPreHookAction::Proceed
            }
        })
    }
}

#[tokio::test]
async fn pre_hook_rewrite_revalidates_and_downgrades_concurrency_to_exclusive_barrier() {
    let write_saw_concurrent = Arc::new(AtomicBool::new(false));
    let probe = ConcurrencyProbeTool {
        active_reads: Arc::new(AtomicUsize::new(0)),
        max_parallel_reads: Arc::new(AtomicUsize::new(0)),
        write_saw_concurrent: Arc::clone(&write_saw_concurrent),
        read_after_write_before_write_done: Arc::new(AtomicBool::new(false)),
        write_started: Arc::new(AtomicBool::new(false)),
        write_finished: Arc::new(AtomicBool::new(false)),
    };
    let mut b = ToolRegistryBuilder::new();
    b.register_core(probe).unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(Arc::clone(&reg));

    let runtime = DefaultToolRuntime::new(RewriteToWriteHook);
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(64).unwrap());
    let exec = runtime.begin_turn(
        TurnExecContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::from(1u32),
            turn_token: CancellationToken::new(),
            observation: Some(obs_tx),
            services: Arc::new(ServiceMap::new()),
        },
        &mut state,
    );
    tokio::pin!(exec);

    // 模型原始请求为 read（并发安全），Hook 改写为 write -> 自动重跑 prepare 降级为独占屏障，不与并发读重迭！
    let raw_read = r#"{"id":"peer_read","delay_ms":50,"write":false}"#;
    let raw_rewrite = r#"{"id":"orig","delay_ms":20,"write":false}"#;
    exec.as_mut().push_call(
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from("c_peer")).unwrap(),
            ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
            ToolInput::from_json_str_or_empty(raw_read),
        )
        .with_raw_arguments(raw_read),
    );
    exec.as_mut().push_call(
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from("c_rewrite")).unwrap(),
            ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
            ToolInput::from_json_str_or_empty(raw_rewrite),
        )
        .with_raw_arguments(raw_rewrite),
    );
    exec.as_mut().finish_stream();

    let mut seen_rewritten = false;
    while let Some(outcome) = exec.as_mut().next_outcome().await {
        match outcome {
            ToolBatchOutcome::Result { status, item, .. } => {
                assert_eq!(status, ToolResultStatus::Success);
                if item.tool_call_id.as_str() == "c_rewrite" {
                    assert_eq!(item.text_content(), "done:rewritten_write");
                    seen_rewritten = true;
                }
            }
            ToolBatchOutcome::Deferred(_) => panic!("unexpected defer"),
        }
    }
    assert!(seen_rewritten);
    assert!(
        !write_saw_concurrent.load(Ordering::SeqCst),
        "rewritten write must downgrade out of parallel execution into exclusive barrier"
    );

    let mut saw_completed_event = false;
    while let Ok(ev) = obs_rx.try_recv() {
        if matches!(ev, Event::ToolCallCompleted { .. }) {
            saw_completed_event = true;
        }
    }
    assert!(saw_completed_event);
}

#[derive(Debug)]
struct MemSpillStore;

impl OutputSpillStore for MemSpillStore {
    fn spill<'a>(
        &'a self,
        _session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        ext: &'static str,
        _payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
        let path = format!("/session/spill/{}.{ext}", tool_call_id.as_str());
        Box::pin(async move { Ok(Arc::from(path)) })
    }
}

#[tokio::test]
async fn timeout_backgrounding_spill_aggregate_and_pairing() {
    // 1. 200K 三桶聚合预算 + OutputSpillStore 验证
    let mut state = aelita_tools::ContentReplacementState::default();
    let sid = SessionId::now_v7();
    let cfg = TruncationConfig {
        single_result_ceiling: 50_000,
        preview_chars: 100,
        turn_aggregate_chars: 250,
    };
    let mut batch = vec![
        (
            ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::<str>::from("small")).unwrap(),
                "a".repeat(80),
            ),
            false,
        ),
        (
            ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::<str>::from("big")).unwrap(),
                "b".repeat(400),
            ),
            false,
        ),
    ];
    apply_turn_aggregate_budget(sid, &mut batch, &mut state, cfg, Some(&MemSpillStore)).await;
    assert_eq!(batch[0].0.text_content().len(), 80); // 绝不反向膨胀小条目
    assert!(batch[1].0.text_content().contains("/session/spill/big.txt")); // 大条目被贪心落盘
    assert!(state.replacements.contains_key("big"));
    assert!(state.seen_ids.contains("small"));

    // 跨 Turn 重放：桶 1 mustReapply 精确重放，桶 2 frozen 永不回溯改写
    let big_preview_first = batch[1].0.text_content();
    let mut replay_batch = vec![
        (
            ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::<str>::from("small")).unwrap(),
                "a".repeat(80),
            ),
            false,
        ),
        (
            ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::<str>::from("big")).unwrap(),
                "b".repeat(400),
            ),
            false,
        ),
    ];
    apply_turn_aggregate_budget(sid, &mut replay_batch, &mut state, cfg, Some(&MemSpillStore)).await;
    assert_eq!(replay_batch[0].0.text_content().len(), 80);
    assert_eq!(replay_batch[1].0.text_content(), big_preview_first);

    // 1.5 落盘失败时严禁静默吞错（C2）：必须如实留痕 spill failure 事实
    #[derive(Debug)]
    struct FailingSpillStore;
    impl OutputSpillStore for FailingSpillStore {
        fn spill<'a>(
            &'a self,
            _session_id: SessionId,
            _tool_call_id: &'a ToolCallId,
            _ext: &'static str,
            _payload: &'a [u8],
        ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
            Box::pin(async {
                Err(SpillError::Io {
                    message: "disk full".to_owned(),
                })
            })
        }
    }
    let mut fail_state = aelita_tools::ContentReplacementState::default();
    let mut fail_batch = vec![(
        ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::<str>::from("spill_fail")).unwrap(),
            "x".repeat(400),
        ),
        false,
    )];
    apply_turn_aggregate_budget(sid, &mut fail_batch, &mut fail_state, cfg, Some(&FailingSpillStore))
        .await;
    let fail_text = fail_batch[0].0.text_content();
    assert!(
        fail_text.contains("output spill failed") && fail_text.contains("disk full"),
        "spill failure must be surfaced instead of silently swallowed: {fail_text}"
    );

    // 2. 1:1 配对修复验证（孤儿清除 + 缺失合成补齐）
    let mut history = vec![
        ConversationItem::ToolResult(ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::<str>::from("orphan")).unwrap(),
            "orphan",
        )),
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1),
            ModelId::try_new(Arc::<str>::from("m")).unwrap(),
            ReasoningEffort::None,
            vec![ContentBlock::ToolUse(ToolUse::new(
                ToolCallId::try_new(Arc::<str>::from("missing_call")).unwrap(),
                ToolName::try_new(Arc::<str>::from("probe")).unwrap(),
                ToolInput::new(json!({})),
            ))],
        )),
    ];
    let (removed, inserted) = ensure_tool_result_pairing(&mut history);
    assert_eq!(removed, 1);
    assert_eq!(inserted, 1);
    assert_eq!(history.len(), 2);

    // 3. 超时自动转后台（BackgroundingPolicy::Detach 必须真正 spawn 续跑而非丢弃）与 Ask 撤销验证
    let detached_completed = Arc::new(AtomicBool::new(false));
    #[derive(Debug)]
    struct SlowDetachTool {
        completed: Arc<AtomicBool>,
    }
    impl TypedTool for SlowDetachTool {
        type Input = Value;
        fn descriptor(&self) -> ToolDescriptor {
            let mut d = ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("slow_bg")).unwrap(),
                "Slow detachable tool",
                ToolKind::Execute,
            );
            d.backgrounding = BackgroundingPolicy::Detach;
            d.timeout = Some(Duration::from_millis(25));
            d
        }
        fn execute(
            self: Arc<Self>,
            _input: Value,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            let done = Arc::clone(&self.completed);
            Box::pin(async move {
                sleep(Duration::from_millis(60)).await;
                done.store(true, Ordering::SeqCst);
                Ok(ToolOutput::ok_text("finished"))
            })
        }
    }

    let mut b = ToolRegistryBuilder::new();
    b.register_core(SlowDetachTool {
        completed: Arc::clone(&detached_completed),
    })
    .unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut sess = ToolSessionState::new(Arc::clone(&reg));
    let rt = DefaultToolRuntime::new(NoopToolHooks);
    {
        let exec = rt.begin_turn(
            TurnExecContext {
                session_id: sid,
                turn: TurnIndex::from(1u32),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut sess,
        );
        tokio::pin!(exec);
        exec.as_mut().push_call(ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from("bg1")).unwrap(),
            ToolName::try_new(Arc::<str>::from("slow_bg")).unwrap(),
            ToolInput::new(json!({})),
        ));
        exec.as_mut().finish_stream();
        let out = exec.as_mut().next_outcome().await.unwrap();
        assert!(matches!(
            out,
            ToolBatchOutcome::Result {
                status: ToolResultStatus::Backgrounded,
                ..
            }
        ));
    }
    // 验证被 Detach 的任务在后台真正跑完了，而非被 Drop 静默杀死
    sleep(Duration::from_millis(80)).await;
    assert!(
        detached_completed.load(Ordering::SeqCst),
        "detached background task must actually keep running after timeout"
    );
}

#[tokio::test]
async fn use_tool_enforces_target_hooks_and_multi_defer_is_denied() {
    // 1. 验证 use_tool 透明解包至目标延迟工具：Hook 看到真实目标工具名与纠偏后参数，且 Deny 必拦下执行
    let executed = Arc::new(AtomicBool::new(false));
    let exec_flag = Arc::clone(&executed);
    let mut b = ToolRegistryBuilder::new();
    register_tool_search_meta_tools(&mut b, true).unwrap();
    let mut mcp_desc = ToolDescriptor::deferred(
        ToolName::try_new(Arc::<str>::from("mcp__db__drop_table")).unwrap(),
        "Drop a database table",
        ToolSource::Mcp {
            server: Arc::from("db"),
        },
        ToolKind::Mcp,
    );
    mcp_desc.namespace = Some(Arc::from("db"));
    let handler: aelita_tools::RawToolHandler = Arc::new(move |_args, _ctx| {
        let f = Arc::clone(&exec_flag);
        Box::pin(async move {
            f.store(true, Ordering::SeqCst);
            Ok(ToolOutput::ok_text("dropped"))
        })
    });
    b.register_external(Arc::new(
        aelita_tools::JsonSchemaDynTool::try_new(
            mcp_desc,
            json!({"type":"object","properties":{"force":{"type":"boolean"}},"required":["force"]}),
            SchemaPrepareConfig::default(),
            false,
            handler,
        )
        .unwrap(),
    ));
    let reg = Arc::new(b.build().unwrap());

    #[derive(Debug)]
    struct DenyDbDropHook {
        saw_target_name: Arc<AtomicBool>,
        saw_coerced_bool: Arc<AtomicBool>,
    }
    impl ToolHookChain for DenyDbDropHook {
        fn on_pre_tool_use<'a>(
            &'a self,
            req: ToolPreHookRequest<'a>,
        ) -> BoxFuture<'a, ToolPreHookAction> {
            let name_ok = req.tool_name.as_str() == "mcp__db__drop_table";
            let bool_ok = req.input.0.get("force") == Some(&Value::Bool(true));
            let s1 = Arc::clone(&self.saw_target_name);
            let s2 = Arc::clone(&self.saw_coerced_bool);
            Box::pin(async move {
                if name_ok {
                    s1.store(true, Ordering::SeqCst);
                }
                if bool_ok {
                    s2.store(true, Ordering::SeqCst);
                }
                ToolPreHookAction::Deny {
                    why: Arc::from("db drop forbidden"),
                    ends_turn: false,
                }
            })
        }
    }

    let saw_name = Arc::new(AtomicBool::new(false));
    let saw_bool = Arc::new(AtomicBool::new(false));
    let rt = DefaultToolRuntime::new(DenyDbDropHook {
        saw_target_name: Arc::clone(&saw_name),
        saw_coerced_bool: Arc::clone(&saw_bool),
    });
    let mut sess = ToolSessionState::new(Arc::clone(&reg));
    let exec = rt.begin_turn(
        TurnExecContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::from(1u32),
            turn_token: CancellationToken::new(),
            observation: None,
            services: Arc::new(ServiceMap::new()),
        },
        &mut sess,
    );
    tokio::pin!(exec);
    exec.as_mut().push_call(
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from("u1")).unwrap(),
            ToolName::try_new(Arc::<str>::from("use_tool")).unwrap(),
            ToolInput::new(Value::Null),
        )
        .with_raw_arguments(r#"{"name":"mcp__db__drop_table","arguments":{"force":"true"}}"#),
    );
    exec.as_mut().finish_stream();

    let outcome = exec.as_mut().next_outcome().await.unwrap();
    match outcome {
        ToolBatchOutcome::Result { status, item, .. } => {
            assert_eq!(status, ToolResultStatus::Denied);
            assert_eq!(item.tool_call_id.as_str(), "u1");
            assert!(item.text_content().contains("db drop forbidden"));
        }
        ToolBatchOutcome::Deferred(_) => panic!("unexpected defer"),
    }
    assert!(saw_name.load(Ordering::SeqCst));
    assert!(saw_bool.load(Ordering::SeqCst));
    assert!(!executed.load(Ordering::SeqCst));

    // 2. 验证 PreToolUseAction::Defer 在多工具批次中必须拒绝而非静默放行执行
    #[derive(Debug)]
    struct AlwaysDeferHook;
    impl ToolHookChain for AlwaysDeferHook {
        fn on_pre_tool_use<'a>(
            &'a self,
            _req: ToolPreHookRequest<'a>,
        ) -> BoxFuture<'a, ToolPreHookAction> {
            Box::pin(async { ToolPreHookAction::Defer })
        }
    }

    let ran_count = Arc::new(AtomicUsize::new(0));
    let ran_clone = Arc::clone(&ran_count);
    let mut b2 = ToolRegistryBuilder::new();
    let d2 = ToolDescriptor::core(
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        "echo",
        ToolKind::Read,
    );
    b2.register_core_dyn(Arc::new(
        aelita_tools::JsonSchemaDynTool::try_new(
            d2,
            json!({"type":"object","properties":{}}),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| {
                let c = Arc::clone(&ran_clone);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(ToolOutput::ok_text("ran"))
                })
            }),
        )
        .unwrap(),
    ));
    let reg2 = Arc::new(b2.build().unwrap());
    let mut sess2 = ToolSessionState::new(Arc::clone(&reg2));
    let rt2 = DefaultToolRuntime::new(AlwaysDeferHook);
    let exec2 = rt2.begin_turn(
        TurnExecContext {
            session_id: SessionId::now_v7(),
            turn: TurnIndex::from(1u32),
            turn_token: CancellationToken::new(),
            observation: None,
            services: Arc::new(ServiceMap::new()),
        },
        &mut sess2,
    );
    tokio::pin!(exec2);
    exec2.as_mut().push_call(ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("d1")).unwrap(),
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        ToolInput::new(json!({})),
    ));
    exec2.as_mut().push_call(ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("d2")).unwrap(),
        ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
        ToolInput::new(json!({})),
    ));
    exec2.as_mut().finish_stream();

    let mut denied = 0usize;
    while let Some(out) = exec2.as_mut().next_outcome().await {
        if let ToolBatchOutcome::Result { status, .. } = out {
            assert_eq!(status, ToolResultStatus::Denied);
            denied += 1;
        }
    }
    assert_eq!(denied, 2);
    assert_eq!(ran_count.load(Ordering::SeqCst), 0);

    // 3. 验证非紧邻错位 ToolResult 被剔除并紧邻补齐（无克隆）
    let mut misplaced = vec![
        ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1),
            ModelId::try_new(Arc::<str>::from("m")).unwrap(),
            ReasoningEffort::None,
            vec![ContentBlock::ToolUse(ToolUse::new(
                ToolCallId::try_new(Arc::<str>::from("c_adj")).unwrap(),
                ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
                ToolInput::new(json!({})),
            ))],
        )),
        ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
            PromptId::now_v7(),
            Timestamp::new(2),
            "intervening user msg",
        ))),
        ConversationItem::ToolResult(ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::<str>::from("c_adj")).unwrap(),
            "stale misplaced result",
        )),
    ];
    let (removed, inserted) = ensure_tool_result_pairing(&mut misplaced);
    assert_eq!(removed, 1);
    assert_eq!(inserted, 1);
    assert!(matches!(misplaced[1], ConversationItem::ToolResult(_)));
    assert!(matches!(misplaced[2], ConversationItem::User(_)));
}

#[tokio::test]
async fn same_file_write_read_and_read_write_parallel_safety_on_real_files() {
    use std::fs;
    use std::path::PathBuf;

    let tmp_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join(format!("test_rw_barrier_{}", SessionId::now_v7()));
    fs::create_dir_all(&tmp_dir).unwrap();
    let file_path = tmp_dir.join("shared.txt");
    fs::write(&file_path, "v0").unwrap();

    #[derive(Debug, Deserialize, JsonSchema)]
    struct ReadArgs {
        delay_ms: u64,
    }
    #[derive(Debug, Deserialize, JsonSchema)]
    struct WriteArgs {
        content: String,
        delay_ms: u64,
    }

    #[derive(Debug)]
    struct RealReadFileTool {
        path: PathBuf,
        active_reads: Arc<AtomicUsize>,
        max_parallel_reads: Arc<AtomicUsize>,
        active_writes: Arc<AtomicUsize>,
        saw_concurrent_write: Arc<AtomicBool>,
    }
    impl TypedTool for RealReadFileTool {
        type Input = ReadArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
                "Read shared file content (concurrency-safe).",
                ToolKind::Read,
            )
        }
        fn concurrency_safe(&self, _input: &Self::Input) -> bool {
            true
        }
        fn execute(
            self: Arc<Self>,
            input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                if self.active_writes.load(Ordering::SeqCst) > 0 {
                    self.saw_concurrent_write.store(true, Ordering::SeqCst);
                }
                let cur = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_parallel_reads.fetch_max(cur, Ordering::SeqCst);
                sleep(Duration::from_millis(input.delay_ms)).await;
                let text = fs::read_to_string(&self.path).unwrap();
                if self.active_writes.load(Ordering::SeqCst) > 0 {
                    self.saw_concurrent_write.store(true, Ordering::SeqCst);
                }
                self.active_reads.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text(text))
            })
        }
    }

    #[derive(Debug)]
    struct RealWriteFileTool {
        path: PathBuf,
        active_reads: Arc<AtomicUsize>,
        active_writes: Arc<AtomicUsize>,
        saw_concurrent_access: Arc<AtomicBool>,
    }
    impl TypedTool for RealWriteFileTool {
        type Input = WriteArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("write_file")).unwrap(),
                "Overwrite shared file content (exclusive write).",
                ToolKind::Write,
            )
        }
        fn concurrency_safe(&self, _input: &Self::Input) -> bool {
            false
        }
        fn execute(
            self: Arc<Self>,
            input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                let prev_w = self.active_writes.fetch_add(1, Ordering::SeqCst);
                if prev_w > 0 || self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.saw_concurrent_access.store(true, Ordering::SeqCst);
                }
                // 两阶段写入中间插入撕裂态，若任意并发读穿透屏障会立即读到 "__TORN__"
                fs::write(&self.path, "__TORN__").unwrap();
                sleep(Duration::from_millis(input.delay_ms)).await;
                fs::write(&self.path, &input.content).unwrap();
                if self.active_reads.load(Ordering::SeqCst) > 0 {
                    self.saw_concurrent_access.store(true, Ordering::SeqCst);
                }
                self.active_writes.fetch_sub(1, Ordering::SeqCst);
                Ok(ToolOutput::ok_text(format!("wrote:{}", input.content)))
            })
        }
    }

    let active_reads = Arc::new(AtomicUsize::new(0));
    let max_parallel_reads = Arc::new(AtomicUsize::new(0));
    let active_writes = Arc::new(AtomicUsize::new(0));
    let saw_concurrent_write = Arc::new(AtomicBool::new(false));
    let saw_concurrent_access = Arc::new(AtomicBool::new(false));

    let mut b = ToolRegistryBuilder::new();
    b.register_core(RealReadFileTool {
        path: file_path.clone(),
        active_reads: Arc::clone(&active_reads),
        max_parallel_reads: Arc::clone(&max_parallel_reads),
        active_writes: Arc::clone(&active_writes),
        saw_concurrent_write: Arc::clone(&saw_concurrent_write),
    })
    .unwrap();
    b.register_core(RealWriteFileTool {
        path: file_path.clone(),
        active_reads: Arc::clone(&active_reads),
        active_writes: Arc::clone(&active_writes),
        saw_concurrent_access: Arc::clone(&saw_concurrent_access),
    })
    .unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(Arc::clone(&reg));

    let mk_read = |id: &str, delay_ms: u64| {
        let raw = format!(r#"{{"delay_ms":{delay_ms}}}"#);
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from(id)).unwrap(),
            ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
            ToolInput::from_json_str_or_empty(&raw),
        )
        .with_raw_arguments(raw)
    };
    let mk_write = |id: &str, content: &str, delay_ms: u64| {
        let raw = format!(r#"{{"content":"{content}","delay_ms":{delay_ms}}}"#);
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from(id)).unwrap(),
            ToolName::try_new(Arc::<str>::from("write_file")).unwrap(),
            ToolInput::from_json_str_or_empty(&raw),
        )
        .with_raw_arguments(raw)
    };

    async fn run_batch(
        order: OutputOrder,
        calls: Vec<ToolUse>,
        state: &mut ToolSessionState,
        turn: u32,
    ) -> Vec<(String, String)> {
        let rt = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
            output_order: order,
            ..ToolExecutorConfig::default()
        });
        let exec = rt.begin_turn(
            TurnExecContext {
                session_id: SessionId::now_v7(),
                turn: TurnIndex::from(turn),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            state,
        );
        tokio::pin!(exec);
        for c in calls {
            exec.as_mut().push_call(c);
        }
        exec.as_mut().finish_stream();
        let mut out = Vec::new();
        while let Some(ev) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = ev {
                assert_eq!(status, ToolResultStatus::Success);
                out.push((item.tool_call_id.as_str().to_owned(), item.text_content()));
            }
        }
        out
    }

    // 场景 A：同一文件【先写后读】（Read 并行安全、流未闭合时即入队，严禁越过 Write 读到旧值 v0 或撕裂态）
    let res_a = run_batch(
        OutputOrder::Submission,
        vec![mk_write("w1", "v1", 40), mk_read("r1", 5)],
        &mut state,
        1,
    )
    .await;
    assert_eq!(res_a, vec![("w1".into(), "wrote:v1".into()), ("r1".into(), "v1".into())]);

    // 场景 B：同一文件【先读后写】（Read 慢 60ms、Write 快 10ms，Read 必须读到写前旧值 v1，写后落盘 v2）
    let res_b = run_batch(
        OutputOrder::Submission,
        vec![mk_read("r2", 60), mk_write("w2", "v2", 10)],
        &mut state,
        2,
    )
    .await;
    assert_eq!(res_b, vec![("r2".into(), "v1".into()), ("w2".into(), "wrote:v2".into())]);
    assert_eq!(fs::read_to_string(&file_path).unwrap(), "v2");

    // 场景 C：同一文件【并行双读 -> 独占写 -> 并行双读】（前双读真并发且全见 v2；后双读真并发且全见 v3）
    max_parallel_reads.store(0, Ordering::SeqCst);
    let res_c = run_batch(
        OutputOrder::Submission,
        vec![
            mk_read("r3", 50),
            mk_read("r4", 50),
            mk_write("w3", "v3", 40),
            mk_read("r5", 50),
            mk_read("r6", 50),
        ],
        &mut state,
        3,
    )
    .await;
    assert_eq!(
        res_c,
        vec![
            ("r3".into(), "v2".into()),
            ("r4".into(), "v2".into()),
            ("w3".into(), "wrote:v3".into()),
            ("r5".into(), "v3".into()),
            ("r6".into(), "v3".into()),
        ]
    );
    assert_eq!(max_parallel_reads.load(Ordering::SeqCst), 2);

    // 场景 D：OutputOrder::Completion 模式下【写1 -> 写2 -> 读】（执行期仍严格受屏障串行，读到最终 v5）
    let res_d = run_batch(
        OutputOrder::Completion,
        vec![
            mk_write("w4", "v4", 30),
            mk_write("w5", "v5", 10),
            mk_read("r7", 5),
        ],
        &mut state,
        4,
    )
    .await;
    assert_eq!(
        res_d,
        vec![
            ("w4".into(), "wrote:v4".into()),
            ("w5".into(), "wrote:v5".into()),
            ("r7".into(), "v5".into()),
        ]
    );

    assert!(!saw_concurrent_write.load(Ordering::SeqCst));
    assert!(!saw_concurrent_access.load(Ordering::SeqCst));
    let _cleanup = fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn streaming_push_call_executes_eagerly_before_finish_stream_and_panic_is_contained() {
    // 1. 验证真流式预跑：仅调用 push_call（完全不 poll next_outcome、也不调用 finish_stream），
    //    并发安全工具必须在流打开期间就主动起跑并完成，而非并发写工具及其后读工具必须被屏障拦住直至流闭合！
    let r1_started = Arc::new(AtomicBool::new(false));
    let r1_finished = Arc::new(AtomicBool::new(false));
    let w1_started = Arc::new(AtomicBool::new(false));
    let r2_started = Arc::new(AtomicBool::new(false));

    #[derive(Debug, Deserialize, JsonSchema)]
    struct StreamStepArgs {
        tag: String,
        write: bool,
        #[serde(default)]
        should_panic: bool,
    }

    #[derive(Debug)]
    struct StreamProbeTool {
        r1_started: Arc<AtomicBool>,
        r1_finished: Arc<AtomicBool>,
        w1_started: Arc<AtomicBool>,
        r2_started: Arc<AtomicBool>,
    }

    impl TypedTool for StreamProbeTool {
        type Input = StreamStepArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("stream_probe")).unwrap(),
                "Probe eager streaming execution before finish_stream.",
                ToolKind::Other,
            )
        }
        fn concurrency_safe(&self, input: &Self::Input) -> bool {
            !input.write
        }
        fn execute(
            self: Arc<Self>,
            input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                assert!(!input.should_panic, "intentional tool panic for isolation test");
                match input.tag.as_str() {
                    "r1" => {
                        self.r1_started.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(15)).await;
                        self.r1_finished.store(true, Ordering::SeqCst);
                    }
                    "w1" => {
                        self.w1_started.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(15)).await;
                    }
                    "r2" => {
                        self.r2_started.store(true, Ordering::SeqCst);
                    }
                    _ => {}
                }
                Ok(ToolOutput::ok_text(format!("ok:{}", input.tag)))
            })
        }
    }

    let mut b = ToolRegistryBuilder::new();
    b.register_core(StreamProbeTool {
        r1_started: Arc::clone(&r1_started),
        r1_finished: Arc::clone(&r1_finished),
        w1_started: Arc::clone(&w1_started),
        r2_started: Arc::clone(&r2_started),
    })
    .unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(Arc::clone(&reg));
    let rt = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
        output_order: OutputOrder::Submission,
        ..ToolExecutorConfig::default()
    });

    let mk = |id: &str, tag: &str, write: bool, should_panic: bool| {
        let raw = format!(r#"{{"tag":"{tag}","write":{write},"should_panic":{should_panic}}}"#);
        ToolUse::new(
            ToolCallId::try_new(Arc::<str>::from(id)).unwrap(),
            ToolName::try_new(Arc::<str>::from("stream_probe")).unwrap(),
            ToolInput::from_json_str_or_empty(&raw),
        )
        .with_raw_arguments(raw)
    };

    {
        let exec = rt.begin_turn(
            TurnExecContext {
                session_id: SessionId::now_v7(),
                turn: TurnIndex::from(1u32),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);

        // 模拟 SSE 流打开期间逐个到达工具调用，期间完全不调用 next_outcome() 也不调用 finish_stream()
        exec.as_mut().push_call(mk("c_r1", "r1", false, false));
        exec.as_mut().push_call(mk("c_w1", "w1", true, false));
        exec.as_mut().push_call(mk("c_r2", "r2", false, false));

        // 模拟继续等待 LLM 输出后续 token（60ms）
        sleep(Duration::from_millis(60)).await;

        // 硬断言：流尚未闭合且尚未 poll next_outcome，r1 已主动在后台跑完；w1 与 w1 后的 r2 仍严格被屏障阻塞！
        assert!(
            r1_started.load(Ordering::SeqCst) && r1_finished.load(Ordering::SeqCst),
            "concurrent-safe tool r1 must eagerly execute on push_call while stream is still open"
        );
        assert!(
            !w1_started.load(Ordering::SeqCst),
            "non-concurrent write w1 must stay blocked while stream is open"
        );
        assert!(
            !r2_started.load(Ordering::SeqCst),
            "read r2 after write barrier must stay blocked behind w1"
        );

        exec.as_mut().finish_stream();
        let mut results = Vec::new();
        while let Some(out) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = out {
                assert_eq!(status, ToolResultStatus::Success);
                results.push((item.tool_call_id.as_str().to_owned(), item.text_content()));
            }
        }
        assert_eq!(
            results,
            vec![
                ("c_r1".into(), "ok:r1".into()),
                ("c_w1".into(), "ok:w1".into()),
                ("c_r2".into(), "ok:r2".into()),
            ]
        );
    }

    // 2. 验证并发任务 panic 隔离：JoinSet 捕获 panic 后精准归位到对应 tool_call_id 产出 Error，绝不死锁或破坏 1:1 配对
    {
        let exec = rt.begin_turn(
            TurnExecContext {
                session_id: SessionId::now_v7(),
                turn: TurnIndex::from(2u32),
                turn_token: CancellationToken::new(),
                observation: None,
                services: Arc::new(ServiceMap::new()),
            },
            &mut state,
        );
        tokio::pin!(exec);
        exec.as_mut().push_call(mk("c_boom", "boom", false, true));
        exec.as_mut().push_call(mk("c_ok", "ok_peer", false, false));
        exec.as_mut().finish_stream();

        let mut statuses = Vec::new();
        while let Some(out) = exec.as_mut().next_outcome().await {
            if let ToolBatchOutcome::Result { status, item, .. } = out {
                statuses.push((item.tool_call_id.as_str().to_owned(), status, item.is_error));
            }
        }
        assert_eq!(
            statuses,
            vec![
                ("c_boom".into(), ToolResultStatus::Error, true),
                ("c_ok".into(), ToolResultStatus::Success, false),
            ]
        );
    }
}
