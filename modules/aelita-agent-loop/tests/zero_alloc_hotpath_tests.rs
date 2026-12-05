//! `aelita-agent-loop` 零堆分配热路径硬证明（无锁 `CountingAllocator` 实测分配次数与字节数为 0）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use aelita_agent_loop::{
    LoopEnd, LoopState, TurnState, TurnUsage, compute_backoff_ms, compute_final_output_index,
    map_sampler_retry_reason, model_error_to_retry_reason,
};
use aelita_compaction::{CompactionSystemPrompt, CompactionTools};
use aelita_events::{ModelError, ModelErrorKind};
use aelita_protocol_serialization::{ToolDefSource, ToolDefinition};
use aelita_sampler::RetryReason as SamplerRetryReason;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ToolDescriptor, ToolKind,
    ToolOutput, ToolRegistryBuilder, ToolSessionState, ToolSource,
};
use aelita_types::basic_types::{ContentBlock, Text, Thinking};
use aelita_types::context::{AssistantItem, Context, ConversationItem};
use aelita_types::id::{
    DurationMs, HttpStatusCode, ModelId, PromptSegmentSource, ResponseId, Timestamp, ToolName,
    TurnIndex,
};
use aelita_types::prompt::{SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::{AssistantPhase, ReasoningEffort, StopReason, Usage};
use serde_json::json;

struct CountingAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: 仅透传转发至 `std::alloc::System` 并记录无锁原子计数，不改变任何内存布局或对齐不变量。
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 委托系统全局分配器。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 委托系统全局分配器释放。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: 委托系统全局分配器重分配。
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    COUNTING_ENABLED.store(true, Ordering::SeqCst);
    let result = f();
    COUNTING_ENABLED.store(false, Ordering::SeqCst);
    let count = ALLOC_COUNT.load(Ordering::SeqCst);
    let bytes = ALLOC_BYTES.load(Ordering::SeqCst);
    (result, count, bytes)
}

#[derive(Debug)]
struct DummyDefs;

impl ToolDefSource for DummyDefs {
    fn tool_len(&self) -> usize {
        0
    }

    fn tool_at(&self, _index: usize) -> ToolDefinition<'_> {
        panic!("DummyDefs is empty")
    }
}

#[test]
fn agent_loop_hotpaths_perform_zero_heap_allocations() {
    // 1. 预构造冻结注册表（静态 + 动态工具）与冻结系统提示词
    let handler: aelita_tools::RawToolHandler =
        Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) }));
    let static_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
            "Read file content",
            ToolKind::Read,
        ),
        json!({"type":"object","properties":{"path":{"type":"string"}}}),
        SchemaPrepareConfig::default(),
        true,
        Arc::clone(&handler),
    )
    .unwrap();
    let dynamic_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::deferred(
            ToolName::try_new(Arc::<str>::from("mcp__sql__query")).unwrap(),
            "Run SQL query",
            ToolSource::Mcp {
                server: Arc::from("sql"),
            },
            ToolKind::Read,
        ),
        json!({"type":"object","properties":{"sql":{"type":"string"}}}),
        SchemaPrepareConfig::default(),
        true,
        handler,
    )
    .unwrap();

    let mut builder = ToolRegistryBuilder::new();
    builder.register_core_dyn(Arc::new(static_tool));
    builder.register_external(Arc::new(dynamic_tool));
    let reg = Arc::new(builder.build().unwrap());
    let mut tool_state = ToolSessionState::new(Arc::clone(&reg));
    let _ = tool_state.mark_discovered(Arc::<str>::from("mcp__sql__query"));

    let sys_prompt = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "Frozen system prompt segment for zero-alloc O(1) budget proof.",
    )]);
    let frozen_sp = CompactionSystemPrompt::from_frozen(&sys_prompt);
    let dummy_defs = DummyDefs;
    let frozen_tools = CompactionTools::with_precomputed_bytes(
        &dummy_defs,
        tool_state.active_tools_wire_bytes(NativeDeferredCapability::AnthropicDeferLoading),
    );

    // 2. 预构造多阶段 Context（含纯思考 + FinalAnswer + Commentary）
    let model_id = ModelId::try_new(Arc::<str>::from("m-zero")).unwrap();
    let mut ctx = Context::new();
    ctx.push(ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(10),
        model_id.clone(),
        ReasoningEffort::High,
        vec![ContentBlock::Thinking(Thinking::from_text("chain"))],
    )));
    ctx.push(ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(11),
            model_id.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain("final answer"))],
        )
        .with_phase(AssistantPhase::FinalAnswer),
    ));
    ctx.push(ConversationItem::Assistant(
        AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(12),
            model_id,
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain("commentary"))],
        )
        .with_phase(AssistantPhase::Commentary),
    ));

    let err_503 = ModelError {
        kind: ModelErrorKind::ServerError,
        http_status: Some(HttpStatusCode::try_new(503).unwrap()),
        provider_code: None,
        retry_after_ms: None,
        message: "server busy".to_owned(),
    };
    let loop_state = LoopState::default();
    let turn_state = TurnState {
        turn: TurnIndex::new(1),
        usage: TurnUsage::default(),
        has_tool_use: false,
        context_compacted: false,
        stop_reason: Some(StopReason::EndTurn),
        response_complete: true,
        tools_signal_stop: false,
        assistant_range: 0..3,
        duration_ms: DurationMs::new(12),
    };
    let total_usage = Usage::default();
    let end = LoopEnd::Natural;

    // 3. 冻结工具 & 提示词 O(1) token 估算热路径：严格 0 堆分配
    let (tok_budget, count, bytes) = measure_allocs(|| {
        let s1 = reg.static_estimated_tokens_for(4);
        let s2 = tool_state.active_tools_estimated_tokens(NativeDeferredCapability::None, 4);
        let s3 = tool_state
            .active_tools_estimated_tokens(NativeDeferredCapability::AnthropicDeferLoading, 4);
        let s4 = frozen_tools.estimated_tokens(4);
        let s5 = frozen_sp.estimated_tokens(4);
        let has_def = reg.has_deferred_tools();
        (s1, s2, s3, s4, s5, has_def)
    });
    assert_eq!(
        (count, bytes),
        (0, 0),
        "frozen tool/prompt token estimation must do 0 allocs"
    );
    assert!(tok_budget.0 > 0 && tok_budget.2 > tok_budget.1 && tok_budget.4 > 0 && tok_budget.5);

    // 4. final_output_index 逆序终态认定热路径：严格 0 堆分配
    let (final_idx, count, bytes) = measure_allocs(|| compute_final_output_index(&ctx, 0..3));
    assert_eq!(
        (count, bytes),
        (0, 0),
        "compute_final_output_index must do 0 allocs"
    );
    assert_eq!(final_idx, Some(1));

    // 5. 退避、错误重试映射与快照构造热路径：严格 0 堆分配
    let (ms, count, bytes) = measure_allocs(|| {
        let backoff = compute_backoff_ms(1_000, 3, 42);
        let _r1 = map_sampler_retry_reason(SamplerRetryReason::IdleTimeout);
        let _r2 = model_error_to_retry_reason(&err_503);
        let _ls = loop_state.snapshot();
        let _ts = turn_state.snapshot(&total_usage);
        let _out = end.to_loop_outcome();
        backoff
    });
    assert_eq!(
        (count, bytes),
        (0, 0),
        "backoff/snapshot/mapping hotpaths must do 0 allocs"
    );
    assert!((8_000..=10_000).contains(&ms));
}
