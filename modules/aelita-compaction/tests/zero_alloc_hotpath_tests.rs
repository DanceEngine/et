#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

//! 计数器在独立测试进程内只覆盖调用方的连续投影与只读水位评估。
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, CompactionStrategy, ModelWindowSpec};
use aelita_sampler::{SamplerActor, SamplerActorConfig};
use aelita_types::context::{Context, ConversationItem, UserItem};
use aelita_types::id::{ContextWindow, EndpointUrl, MaxOutputTokens, ModelId, PromptId, Timestamp};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ApiProtocol;
use serde_json::Value;
use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

#[test]
fn unchanged_history_borrows_without_allocating() {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    let record = records
        .iter()
        .find(|record| record["name"] == "annotations_unary_non_ascii")
        .unwrap();
    let model = ModelWindowSpec::new(
        ModelId::try_new(Arc::from(record["request"]["model"].as_str().unwrap())).unwrap(),
        ApiProtocol::OpenAiChatCompletions,
        EndpointUrl::try_new(Arc::from("https://api.openai.com")).unwrap(),
        ContextWindow::try_new(128_000).unwrap(),
        MaxOutputTokens::try_new(8192).unwrap(),
    );
    let user = Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::new(record["response"]["created"].as_i64().unwrap() * 1000),
        record["request"]["messages"][0]["content"]
            .as_str()
            .unwrap(),
    );
    let ctx =
        Context::from_conversations(vec![ConversationItem::User(UserItem::from_prompt(user))]);
    let (_actor, addr) = SamplerActor::new(SamplerActorConfig::default());
    let strategy = V1CompactionStrategy::new(V1Config::default(), addr).unwrap();
    let mut state = CompactionState::default();
    let first = strategy.project_for_request(&ctx, &mut state, &model);
    let ((projection, status), count, bytes) = measure_allocs(|| {
        let projection = strategy.project_for_request(&ctx, &mut state, &model);
        (projection, strategy.evaluate(&ctx, &state, &model))
    });
    assert_eq!(projection, first);
    assert!(ptr::eq(ctx.conversations(), projection.items.as_ref()));
    assert!(status.active_tokens > 0);
    assert_eq!((count, bytes), (0, 0));
}
