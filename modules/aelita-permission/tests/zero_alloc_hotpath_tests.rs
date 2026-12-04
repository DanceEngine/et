#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::indexing_slicing
)]

//! 零堆分配与高性能热路径硬验证测试（使用无锁 `CountingAllocator` 直接证明热路径堆分配次数与字节数为 0）。

use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::Instant;

use aelita_events::PermissionActor;
use aelita_permission::{
    AdmissionDecision, AnalyzerRegistry, CompiledPolicy, GrantOffer, GrantScope, MatchTarget,
    PermissionCheckRequest, PermissionConfig, PermissionEngine, PermissionMode, PermissionRule,
    PolicyLock, RuleAction, RuleLayer, TargetMatcher, ToolPermission, ToolSelector, ToolSourceKind,
    contains_secret_material, default_analysis, is_offer_persistable, matches_boundary_prefix,
    neutralize_boundary_tags, truncate_utf8_bytes, truncate_utf8_chars,
};
use aelita_tools::{ServiceMap, ToolDescriptor, ToolKind, ToolSource};
use aelita_types::basic_types::{ToolInput, ToolUse};
use aelita_types::context::Context;
use aelita_types::id::{ToolCallId, ToolName, TurnIndex};
use serde_json::json;
use tokio_util::sync::CancellationToken;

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

/// 零分配同步轮询立即就绪的 Future（用于硬证明 `Allow` 热路径异步方法本身零堆分配）。
fn poll_ready_now<F: Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    let pinned = pin!(fut);
    match pinned.poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("hotpath future unexpectedly returned Pending"),
    }
}

fn tool_name(name: &str) -> ToolName {
    ToolName::try_new(Arc::<str>::from(name)).unwrap()
}

fn build_large_policy(rule_count: usize) -> CompiledPolicy {
    let mut rules = Vec::with_capacity(rule_count + 8);
    for i in 0..rule_count {
        rules.push(PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: tool_name(&format!("tool_{i}")),
            },
            target: Some(TargetMatcher::BoundaryPrefix {
                kind: Some(Arc::from("cmd")),
                prefix: Arc::from("cargo check"),
            }),
            reason: Some(Arc::from("pre-approved build step")),
        });
    }
    rules.push(PermissionRule {
        layer: RuleLayer::Project,
        action: RuleAction::Allow,
        tool: ToolSelector::Glob {
            pattern: Arc::from("mcp__docs__*"),
        },
        target: None,
        reason: Some(Arc::from("docs mcp allowed")),
    });
    rules.push(PermissionRule {
        layer: RuleLayer::Managed,
        action: RuleAction::Deny,
        tool: ToolSelector::Exact {
            name: tool_name("danger_tool"),
        },
        target: None,
        reason: Some(Arc::from("managed deny")),
    });
    rules.push(PermissionRule {
        layer: RuleLayer::Project,
        action: RuleAction::Allow,
        tool: ToolSelector::SourceKind {
            source: ToolSourceKind::Core,
        },
        target: Some(TargetMatcher::Glob {
            kind: Some(Arc::from("path")),
            pattern: Arc::from("src/**/*.rs"),
        }),
        reason: None,
    });

    CompiledPolicy::compile(rules, &PolicyLock::default()).unwrap()
}

#[test]
fn hotpath_primitives_and_engine_allow_are_strictly_zero_alloc_and_fast() {
    let policy = build_large_policy(200);
    let desc_core = ToolDescriptor::core(tool_name("tool_42"), "test tool", ToolKind::Execute);
    let desc_mcp = ToolDescriptor::deferred(
        tool_name("mcp__docs__search"),
        "docs search",
        ToolSource::Mcp {
            server: Arc::from("docs"),
        },
        ToolKind::Mcp,
    );
    let call = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("call_hot")).unwrap(),
        tool_name("tool_42"),
        ToolInput::new(json!({})),
    );
    let targets = [
        MatchTarget::new("cmd", "cargo check --all-targets"),
        MatchTarget::new("path", "src/engine.rs"),
    ];
    let nested_targets = [
        MatchTarget::new("cmd", "cargo check --all-targets"),
        MatchTarget::new("path", "src/a/b/engine.rs"),
    ];
    let clean_text = "Run unit tests and check workspace formatting.";
    let offer = GrantOffer {
        label: Arc::from("Allow cargo check"),
        scope: GrantScope::Prefix,
        rule: PermissionRule {
            layer: RuleLayer::User,
            action: RuleAction::Allow,
            tool: ToolSelector::Exact {
                name: tool_name("tool_42"),
            },
            target: Some(TargetMatcher::BoundaryPrefix {
                kind: Some(Arc::from("cmd")),
                prefix: Arc::from("cargo check"),
            }),
            reason: None,
        },
        suggest_persistable: true,
    };
    let lock = PolicyLock::default();

    // 1. CompiledPolicy::evaluate（含 200+ 规则分桶、NFA Glob 匹配与复合目标木桶折叠）—— 严格 0 分配
    let (summary, allocs, bytes) =
        measure_allocs(|| policy.evaluate("tool_42", Some(&desc_core), &targets));
    assert_eq!(summary.action, Some(RuleAction::Allow));
    assert_eq!(
        allocs, 0,
        "CompiledPolicy::evaluate allocated {allocs} times ({bytes} bytes)"
    );
    assert_eq!(bytes, 0);

    let (nested_summary, allocs, bytes) =
        measure_allocs(|| policy.evaluate("tool_42", Some(&desc_core), &nested_targets));
    assert_eq!(nested_summary.action, Some(RuleAction::Allow));
    assert_eq!(
        allocs, 0,
        "nested ** Glob evaluate allocated {allocs} times ({bytes} bytes)"
    );

    let (mcp_summary, allocs, bytes) =
        measure_allocs(|| policy.evaluate("mcp__docs__search", Some(&desc_mcp), &[]));
    assert_eq!(mcp_summary.action, Some(RuleAction::Allow));
    assert_eq!(
        allocs, 0,
        "MCP Glob evaluate allocated {allocs} times ({bytes} bytes)"
    );

    // 2. default_analysis（Allow/Deny 热路径绝不构造默认提案字符串）
    let (analysis, allocs, bytes) = measure_allocs(|| default_analysis(&call, Some(&desc_core)));
    assert!(analysis.grant_offers.is_none());
    assert_eq!(
        allocs, 0,
        "default_analysis allocated {allocs} times ({bytes} bytes)"
    );

    // 3. matches_boundary_prefix
    let (matched, allocs, bytes) =
        measure_allocs(|| matches_boundary_prefix("/workspace/src/lib.rs", "/workspace"));
    assert!(matched);
    assert_eq!(
        allocs, 0,
        "matches_boundary_prefix allocated {allocs} times ({bytes} bytes)"
    );

    // 4. neutralize_boundary_tags（无尖括号快路径零分配借用）
    let (neutralized, allocs, bytes) = measure_allocs(|| neutralize_boundary_tags(clean_text));
    assert!(matches!(neutralized, Cow::Borrowed(_)));
    assert_eq!(
        allocs, 0,
        "neutralize_boundary_tags clean fast path allocated {allocs} times ({bytes} bytes)"
    );

    // 5. truncate_utf8_chars & truncate_utf8_bytes
    let (_, allocs, bytes) = measure_allocs(|| {
        let a = truncate_utf8_chars(clean_text, 12);
        let b = truncate_utf8_bytes(clean_text, 16);
        (a.len(), b.len())
    });
    assert_eq!(
        allocs, 0,
        "UTF-8 truncation allocated {allocs} times ({bytes} bytes)"
    );

    // 6. contains_secret_material & is_offer_persistable
    let (persistable, allocs, bytes) = measure_allocs(|| {
        let s = contains_secret_material("cargo test --workspace");
        assert!(!s);
        is_offer_persistable(&offer, PermissionMode::Default, &lock, true)
    });
    assert!(persistable);
    assert_eq!(
        allocs, 0,
        "secret/persistable guardrail allocated {allocs} times ({bytes} bytes)"
    );

    // 7. PermissionEngine::request_tool_call 完整 Allow 热路径 —— 0 堆分配、0 字节
    let rules = vec![PermissionRule {
        layer: RuleLayer::User,
        action: RuleAction::Allow,
        tool: ToolSelector::Exact {
            name: tool_name("run_tests"),
        },
        target: None,
        reason: Some(Arc::from("allowed test runner")),
    }];
    let mut engine = PermissionEngine::try_new(
        PermissionConfig::default(),
        rules,
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )
    .unwrap();

    let read_desc = ToolDescriptor::core(tool_name("read_file"), "read", ToolKind::Read);
    let read_call = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("call_ro")).unwrap(),
        tool_name("read_file"),
        ToolInput::new(json!({"path": "Cargo.toml"})),
    );
    let rule_desc = ToolDescriptor::core(tool_name("run_tests"), "run", ToolKind::Execute);
    let rule_call = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from("call_rule")).unwrap(),
        tool_name("run_tests"),
        ToolInput::new(json!({})),
    );
    let ctx = Context::new();
    let services = ServiceMap::new();
    let cancel = CancellationToken::new();

    let (dec_ro, allocs_ro, bytes_ro) = measure_allocs(|| {
        poll_ready_now(engine.request_tool_call(PermissionCheckRequest {
            turn: TurnIndex::new(1),
            ordinal: 0,
            tool_use: &read_call,
            descriptor: Some(&read_desc),
            context: &ctx,
            services: &services,
            hook_ask: None,
            cancel: &cancel,
        }))
    });
    assert!(matches!(
        dec_ro,
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy
        }
    ));
    assert_eq!(
        allocs_ro, 0,
        "read-only Allow fast path allocated {allocs_ro} times ({bytes_ro} bytes)"
    );

    let (dec_rule, allocs_rule, bytes_rule) = measure_allocs(|| {
        poll_ready_now(engine.request_tool_call(PermissionCheckRequest {
            turn: TurnIndex::new(1),
            ordinal: 1,
            tool_use: &rule_call,
            descriptor: Some(&rule_desc),
            context: &ctx,
            services: &services,
            hook_ask: None,
            cancel: &cancel,
        }))
    });
    assert!(matches!(
        dec_rule,
        AdmissionDecision::Allow {
            actor: PermissionActor::Policy
        }
    ));
    assert_eq!(
        allocs_rule, 0,
        "explicit Allow rule fast path allocated {allocs_rule} times ({bytes_rule} bytes)"
    );

    // 8. 吞吐量基准检查（203 条规则下执行 50_000 次完整裁决）
    let bench_targets = [MatchTarget::new("cmd", "cargo check --lib")];
    let started = Instant::now();
    for _ in 0..50_000 {
        let res = policy.evaluate("tool_42", Some(&rule_desc), &bench_targets);
        assert_eq!(res.action, Some(RuleAction::Allow));
    }
    let elapsed = started.elapsed();
    println!(
        "CompiledPolicy::evaluate (203 rules, 50_000 iters): {:?} ({:.1} ns/op)",
        elapsed,
        elapsed.as_nanos() as f64 / 50_000.0
    );
}
