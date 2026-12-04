#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]

//! 零堆分配与零拷贝热路径硬验证测试（使用无锁 `AtomicUsize` 计数分配器直接证明堆分配次数为 0）。

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use aelita_compaction::util::fingerprint::fingerprint_items;
use aelita_compaction::util::grouping::{deterministic_synthetic_id, needs_tool_pair_repair};
use aelita_compaction::util::projection::{estimate_items_wire_bytes, project_context_for_request};
use aelita_compaction::util::summary::{
    collapse_excess_newlines, extract_outermost_summary, neutralize_boundary_tags,
    strip_leading_analysis,
};
use aelita_compaction::util::token::{
    estimate_active_tokens, estimate_items_tokens, estimate_tool_specs_tokens,
};
use aelita_compaction::v1::{ImageBudgetPolicy, PruningPolicy};
use aelita_compaction::{CompactionState, ModelWindowSpec};
use aelita_types::anthropic::{MessagesContentBlock, TextBlock, ThinkingBlock};
use aelita_types::basic_types::{ContentBlock, ToolInput, ToolSpec, ToolUse};
use aelita_types::context::{
    AssistantItem, BackendToolCallItem, BackendToolKind, Context, ConversationItem,
    MessagesPauseHistory, ReasoningItem, ResponsesOutputHistory, SystemItem, ToolResultItem,
    UserItem,
};
use aelita_types::id::{
    ContextWindow, EndpointUrl, MaxOutputTokens, ModelId, PromptId, ResponseId, Timestamp,
    ToolCallId, ToolName,
};
use aelita_types::openai::responses::{
    CompactionOutputItem, OutputItem, ReasoningItem as ResponsesReasoningItem, WebSearchToolCall,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::json;

struct CountingAllocator;

static COUNTING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: 仅透传转发至 `std::alloc::System`，并记录无锁原子计数，不改变内存布局或对齐不变量。
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 委托给系统全局分配器。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 委托给系统全局分配器释放对应指针。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        // SAFETY: 委托给系统全局分配器重分配。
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

fn build_rich_context(turns: usize) -> (Context, Vec<ToolSpec>, ModelWindowSpec) {
    let mut items = Vec::with_capacity(turns * 4 + 4);
    items.push(ConversationItem::System(SystemItem::primary(
        "System prompt baseline for zero-alloc hotpath verification.",
    )));

    let model_id = ModelId::try_new(Arc::<str>::from("perf-model")).unwrap();
    let tool_name = ToolName::try_new(Arc::<str>::from("read_file")).unwrap();

    for i in 0..turns {
        let ts_offset = i64::try_from(i).unwrap();
        items.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(
                PromptId::now_v7(),
                Timestamp::new(1_700_000_000_000 + ts_offset),
                format!("Turn {i}: analyze module state and verify invariants."),
            ),
        )));
        let cid1 = ToolCallId::try_new(Arc::<str>::from(format!("call_{i}_a"))).unwrap();
        let cid2 = ToolCallId::try_new(Arc::<str>::from(format!("call_{i}_b"))).unwrap();
        items.push(ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1_700_000_000_001 + ts_offset),
            model_id.clone(),
            ReasoningEffort::Medium,
            vec![
                ContentBlock::ToolUse(ToolUse::new(
                    cid1.clone(),
                    tool_name.clone(),
                    ToolInput::new(json!({"path": "src/lib.rs", "offset": i, "limit": 200})),
                )),
                ContentBlock::ToolUse(ToolUse::new(
                    cid2.clone(),
                    tool_name.clone(),
                    ToolInput::new(json!({"path": "src/v1/strategy.rs", "offset": 0})),
                )),
            ],
        )));
        items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
            cid1,
            "pub fn ok() -> usize { 42 }\n".repeat(40),
        )));
        items.push(ConversationItem::ToolResult(ToolResultItem::ok_text(
            cid2,
            "fn handle_request() {}\n".repeat(40),
        )));
    }

    items.push(ConversationItem::BackendToolCall(BackendToolCallItem::new(
        BackendToolKind::WebSearch(WebSearchToolCall {
            id: "ws_1".to_owned(),
            status: Some("completed".to_owned()),
            action: None,
        }),
    )));
    items.push(ConversationItem::Reasoning(ReasoningItem::from_responses(
        ResponsesReasoningItem {
            id: "rs_1".to_owned(),
            summary: vec![],
            content: vec![],
            encrypted_content: Some("E".repeat(2048)),
            status: None,
        },
    )));
    items.push(ConversationItem::Reasoning(ReasoningItem::from_anthropic(
        ThinkingBlock {
            thinking: "thought trace".to_owned(),
            signature: None,
        },
    )));
    items.push(ConversationItem::ResponsesOutput(
        ResponsesOutputHistory::new(
            vec![OutputItem::Compaction(CompactionOutputItem {
                id: Some("cmp_1".to_owned()),
                encrypted_content: "X".repeat(240),
                created_by: None,
            })],
            vec![],
        ),
    ));
    items.push(ConversationItem::MessagesPause(MessagesPauseHistory::new(
        vec![MessagesContentBlock::Text(TextBlock {
            text: "paused segment".to_owned(),
            citations: None,
            cache_control: None,
        })],
        None,
    )));

    let tools = vec![
        ToolSpec {
            name: tool_name,
            description: Some(Arc::<str>::from("Read workspace file range")),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer"}
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: ToolName::try_new(Arc::<str>::from("run_shell")).unwrap(),
            description: Some(Arc::<str>::from("Execute a command in workspace")),
            parameters: json!({
                "type": "object",
                "properties": {"cmd": {"type": "string"}},
                "required": ["cmd"]
            }),
        },
    ];

    let model = ModelWindowSpec::new(
        model_id,
        ApiProtocol::OpenAiResponses,
        EndpointUrl::try_new(Arc::<str>::from("https://api.example.com")).unwrap(),
        ContextWindow::try_new(500_000).unwrap(),
        MaxOutputTokens::try_new(16_384).unwrap(),
    );

    (Context::from_conversations(items), tools, model)
}

#[test]
fn hot_paths_perform_zero_heap_allocations_and_zero_copies() {
    let (ctx, tools, model) = build_rich_context(250); // ~1,006 items, ~500 KiB payload
    let state = CompactionState::default();
    let raw = ctx.conversations();
    let clean_summary_wire = "<analysis>internal draft</analysis>\n<summary>\n1. Active Goal: Ship zero-copy compaction.\n\n2. Next Step: Benchmark.\n</summary>";
    let clean_body = "1. Active Goal: Ship zero-copy compaction.\n\n2. Next Step: Benchmark.";

    // 1. Token 估算：0 次堆分配
    let (tok_items, allocs, bytes) = measure_allocs(|| estimate_items_tokens(raw, 4));
    assert!(tok_items > 0);
    assert_eq!(
        allocs, 0,
        "estimate_items_tokens allocated {allocs}x ({bytes} B)"
    );

    let (tok_active, allocs, bytes) =
        measure_allocs(|| estimate_active_tokens(raw, &state.tracker, 4));
    assert_eq!(tok_active, tok_items);
    assert_eq!(
        allocs, 0,
        "estimate_active_tokens allocated {allocs}x ({bytes} B)"
    );

    let (tok_tools, allocs, bytes) = measure_allocs(|| estimate_tool_specs_tokens(&tools, 4));
    assert!(tok_tools > 0);
    assert_eq!(
        allocs, 0,
        "estimate_tool_specs_tokens allocated {allocs}x ({bytes} B)"
    );

    // 2. 线字节估算：0 次堆分配
    let (wire_bytes, allocs, bytes) = measure_allocs(|| estimate_items_wire_bytes(raw));
    assert!(wire_bytes > 0);
    assert_eq!(
        allocs, 0,
        "estimate_items_wire_bytes allocated {allocs}x ({bytes} B)"
    );

    // 3. 工具配对快检（含 250 轮并行工具调用）：0 次堆分配
    let (needs_repair, allocs, bytes) = measure_allocs(|| needs_tool_pair_repair(raw));
    assert!(!needs_repair);
    assert_eq!(
        allocs, 0,
        "needs_tool_pair_repair allocated {allocs}x ({bytes} B)"
    );

    // 4. 流式 BLAKE3 前缀指纹（1,006 条含 JSON 序列化）：0 次堆分配
    let (fp1, allocs, bytes) = measure_allocs(|| fingerprint_items(raw));
    assert_eq!(
        allocs, 0,
        "fingerprint_items allocated {allocs}x ({bytes} B)"
    );
    assert_eq!(fp1, fingerprint_items(raw));

    // 5. 发包前投影（含完整配对校验、图片校验、水位评估）：0 次堆分配 + 指针等价零拷贝借用
    let (proj, allocs, bytes) = measure_allocs(|| {
        project_context_for_request(
            &ctx,
            &state,
            &model,
            PruningPolicy::default(),
            ImageBudgetPolicy::default(),
        )
    });
    assert!(matches!(proj.items, Cow::Borrowed(_)));
    assert_eq!(proj.items.as_ptr(), raw.as_ptr());
    assert_eq!(
        allocs, 0,
        "project_context_for_request allocated {allocs}x ({bytes} B)"
    );

    // 6. 摘要快路径清洗（剥离 <analysis>、提取 <summary>、空行折叠、标签中和）：0 次堆分配
    let ((stripped, extracted, collapsed, neutralized), allocs, bytes) = measure_allocs(|| {
        let (after_a, s) = strip_leading_analysis(clean_summary_wire);
        let inner = extract_outermost_summary(after_a).unwrap();
        let col = collapse_excess_newlines(inner);
        let neut = neutralize_boundary_tags(clean_body);
        (
            s,
            inner.len(),
            matches!(col, Cow::Borrowed(_)),
            matches!(neut, Cow::Borrowed(_)),
        )
    });
    assert!(stripped && extracted > 0 && collapsed && neutralized);
    assert_eq!(
        allocs, 0,
        "clean summary fast path allocated {allocs}x ({bytes} B)"
    );

    // 7. 确定性合成 ID（<= 128B 短键走栈缓冲）：0 次堆分配
    let (_uid, allocs, bytes) = measure_allocs(|| deterministic_synthetic_id("fc", "call_99_a"));
    assert_eq!(
        allocs, 0,
        "deterministic_synthetic_id allocated {allocs}x ({bytes} B)"
    );

    // 8. 吞吐量测量（1,006 条上下文全热路径耗时）
    let t0 = Instant::now();
    let _p = project_context_for_request(
        &ctx,
        &state,
        &model,
        PruningPolicy::default(),
        ImageBudgetPolicy::default(),
    );
    let proj_us = t0.elapsed().as_micros();

    let t1 = Instant::now();
    let _fp = fingerprint_items(raw);
    let fp_us = t1.elapsed().as_micros();

    println!(
        "[Perf 1006 items / {wire_bytes} B] project_context_for_request={proj_us}us (0 allocs), fingerprint_items={fp_us}us (0 allocs)"
    );
}
