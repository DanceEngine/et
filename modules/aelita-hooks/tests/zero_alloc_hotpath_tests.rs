#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! 零堆分配与高性能热路径硬验证测试（使用无锁 `CountingAllocator` 直接证明热路径分配次数与字节数为 0）。

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll, Waker};

use aelita_hooks::{
    AgentLoopHook, CoreHookPoint, HookChain, HookEntryConfig, HookFuture, HookPointSet,
    NoopAgentLoopHook, PreToolUseContext, PreToolUseHookOutcome, StopGuard, StopHookAction,
    StreamEventContext, TurnEndClaim, cap_denial_reason, replacement_output_bytes,
    truncate_utf8_bytes, validate_entry_config, validate_post_tool_replacement,
};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind};
use aelita_types::basic_types::{ToolExecOutput, ToolInput};
use aelita_types::context::Context;
use aelita_types::id::{RequestId, SessionId, TurnIndex};
use aelita_types::protocol::{ModelStreamDelta, Usage};
use serde_json::json;

use common::{sample_pre_tool_ctx, sample_stop_ctx, tool_call_id, tool_name};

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

fn poll_ready_now<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    let pinned = pin!(fut);
    match pinned.poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("hotpath future unexpectedly returned Pending"),
    }
}

struct SyncStreamCounterHook {
    name: &'static str,
    tokens: u64,
}

impl AgentLoopHook for SyncStreamCounterHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_stream_event<'a>(&'a mut self, _ctx: StreamEventContext<'a>) -> HookFuture<'a, ()> {
        self.tokens += 1;
        HookFuture::ok(())
    }
}

struct SyncPreToolCounterHook {
    name: &'static str,
    hits: Arc<AtomicUsize>,
}

impl AgentLoopHook for SyncPreToolCounterHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        HookFuture::ok(PreToolUseHookOutcome::default())
    }
}

#[test]
fn hotpaths_perform_zero_heap_allocations() {
    // 1. HookChain::new() 零堆分配
    let (mut empty_chain, count, bytes) = measure_allocs(HookChain::new);
    assert_eq!((count, bytes), (0, 0));

    // 2. 预构造只读上下文
    let name = tool_name("bash").unwrap();
    let call_id = tool_call_id("c_zero").unwrap();
    let descriptor = ToolDescriptor::core(name.clone(), "run", ToolKind::Execute);
    let input = ToolInput::new(json!({"cmd": "ls"}));
    let context = Context::new();
    let services = ServiceMap::new();
    let usage = Usage::default();
    let delta = ModelStreamDelta::Text {
        text: Arc::from("hello"),
    };
    let stream_ctx = StreamEventContext {
        session_id: SessionId::now_v7(),
        turn: TurnIndex::new(1),
        request_id: RequestId::now_v7(),
        chunk_index: 1,
        delta: &delta,
        subagent: None,
    };

    // 3. NoopAgentLoopHook 热路径零堆分配
    let mut noop = NoopAgentLoopHook;
    let (_, count, bytes) = measure_allocs(|| {
        poll_ready_now(noop.on_stream_event(stream_ctx)).unwrap();
        poll_ready_now(noop.on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        )))
        .unwrap();
        poll_ready_now(noop.before_stop(sample_stop_ctx(
            TurnIndex::new(1),
            &usage,
            &context,
            &services,
        )))
        .unwrap();
    });
    assert_eq!((count, bytes), (0, 0));

    // 4. 空链 / 未订阅扩展点 O(1) 位图短路零堆分配
    let (_, count, bytes) = measure_allocs(|| {
        for _ in 0..1000 {
            poll_ready_now(empty_chain.on_stream_event(stream_ctx)).unwrap();
        }
        poll_ready_now(empty_chain.on_pre_tool_use(sample_pre_tool_ctx(
            &call_id,
            &name,
            &descriptor,
            &input,
            &context,
            &services,
        )))
        .unwrap();
        poll_ready_now(empty_chain.before_stop(sample_stop_ctx(
            TurnIndex::new(1),
            &usage,
            &context,
            &services,
        )))
        .unwrap();
    });
    assert_eq!((count, bytes), (0, 0));
    assert_eq!(empty_chain.stop_guard.claimed_end, Some(TurnEndClaim::Stop));

    // 5. 注册多个活跃同步 StreamEvent Hook：1000 次流式分发依然 0 次堆分配、0 字节！
    let mut stream_chain = HookChain::new();
    stream_chain
        .try_push_for_point(
            Box::new(SyncStreamCounterHook {
                name: "tok_1",
                tokens: 0,
            }),
            CoreHookPoint::StreamEvent,
            HookEntryConfig::default(),
        )
        .unwrap();
    stream_chain
        .try_push_for_point(
            Box::new(SyncStreamCounterHook {
                name: "tok_2",
                tokens: 0,
            }),
            CoreHookPoint::StreamEvent,
            HookEntryConfig::default(),
        )
        .unwrap();
    let (_, count, bytes) = measure_allocs(|| {
        for _ in 0..1000 {
            poll_ready_now(stream_chain.on_stream_event(stream_ctx)).unwrap();
        }
    });
    assert_eq!((count, bytes), (0, 0));

    // 6. StopGuard / sanitize / 校验 / Debug（写入预分配缓冲）全部零堆分配
    let short_reason: Arc<str> = Arc::from("denied");
    let feedback: Arc<str> = Arc::from("retry");
    let outputs = [ToolExecOutput::text("ok output", None)];
    let mut dbg_buf = String::with_capacity(512);
    let (_, count, bytes) = measure_allocs(|| {
        let mut guard = StopGuard::default();
        guard.begin_turn(TurnIndex::new(1));
        for _ in 0..8 {
            let _ = guard.resolve_stop_action(
                TurnIndex::new(1),
                StopHookAction::Continue {
                    feedback: Arc::clone(&feedback),
                },
            );
        }
        let _ = guard.resolve_stop_action(
            TurnIndex::new(1),
            StopHookAction::Continue {
                feedback: Arc::clone(&feedback),
            },
        );
        assert_eq!(truncate_utf8_bytes("中文安全截断测试", 6), "中文");
        assert_eq!(
            cap_denial_reason(Arc::clone(&short_reason)).as_ref(),
            "denied"
        );
        assert_eq!(replacement_output_bytes(&outputs), 9);
        validate_post_tool_replacement(&outputs).unwrap();
        validate_entry_config(HookEntryConfig {
            points: Some(HookPointSet::of(CoreHookPoint::PreToolUse)),
            ..Default::default()
        })
        .unwrap();
        write!(&mut dbg_buf, "{stream_chain:?}").unwrap();
    });
    assert_eq!((count, bytes), (0, 0));

    // 7. 含 19 条非订阅干扰 Hook + 1 条同步 PreToolUse Hook（B8 形态）：1000 次分发零堆分配！
    let pre_hits = Arc::new(AtomicUsize::new(0));
    let mut pre_chain = HookChain::new();
    for _ in 0..19 {
        pre_chain
            .try_push_for_point(
                Box::new(SyncStreamCounterHook {
                    name: "other_point",
                    tokens: 0,
                }),
                CoreHookPoint::TurnEnd,
                HookEntryConfig::default(),
            )
            .unwrap();
    }
    pre_chain
        .try_push_for_point(
            Box::new(SyncPreToolCounterHook {
                name: "sync_pre",
                hits: Arc::clone(&pre_hits),
            }),
            CoreHookPoint::PreToolUse,
            HookEntryConfig::default(),
        )
        .unwrap();
    let (_, count, bytes) = measure_allocs(|| {
        for _ in 0..1000 {
            poll_ready_now(pre_chain.on_pre_tool_use(sample_pre_tool_ctx(
                &call_id,
                &name,
                &descriptor,
                &input,
                &context,
                &services,
            )))
            .unwrap();
        }
    });
    assert_eq!((count, bytes), (0, 0));
    assert_eq!(pre_hits.load(Ordering::Relaxed), 1000);
}
