#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aelita_events::Event;
use aelita_tool_executor::{
    DefaultToolRuntime, OutputOrder, ToolExecutorConfig, TruncationConfig,
    apply_single_result_limit, ensure_tool_result_pairing, format_persisted_preview,
};
use aelita_tools::{
    OutputSpillStore, ServiceMap, SpillError, ToolBatchOutcome, ToolCallContext, ToolDescriptor,
    ToolExecError, ToolKind, ToolOutput, ToolRegistryBuilder, ToolResultStatus, ToolRuntime,
    ToolSessionState, TurnExecContext, TurnToolExecutor, TurnToolExecutorExt, TypedTool,
};
use aelita_types::basic_types::{ContentBlock, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::ReasoningEffort;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

fn mk_call_id(s: &str) -> ToolCallId {
    ToolCallId::try_new(Arc::<str>::from(s)).unwrap()
}

fn mk_assistant_calls(ids: &[&str]) -> ConversationItem {
    let blocks = ids
        .iter()
        .map(|id| {
            ContentBlock::ToolUse(ToolUse::new(
                mk_call_id(id),
                ToolName::try_new(Arc::<str>::from("echo")).unwrap(),
                ToolInput::new(json!({})),
            ))
        })
        .collect();
    ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1),
        ModelId::try_new(Arc::<str>::from("m")).unwrap(),
        ReasoningEffort::None,
        blocks,
    ))
}

fn mk_user(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(Prompt::user_text(
        PromptId::now_v7(),
        Timestamp::new(2),
        text,
    )))
}

#[test]
fn pairing_preserves_reused_tool_call_id_across_turns_e3a() {
    // 1. 合法历史跨两轮复用同一 ToolCallId，快路径原样保留（0 删 0 补）。
    let mut valid = vec![
        mk_assistant_calls(&["call_1"]),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("call_1"), "turn1")),
        mk_user("next turn"),
        mk_assistant_calls(&["call_1"]),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("call_1"), "turn2")),
    ];
    assert_eq!(ensure_tool_result_pairing(&mut valid), (0, 0));
    assert_eq!(valid.len(), 5);

    // 2. 存在前导孤儿触发修复路径时，两轮复用同一 ToolCallId 的合法结果仍全部保留。
    let mut with_orphan = vec![
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("orphan"), "bad")),
        mk_assistant_calls(&["call_1"]),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("call_1"), "turn1")),
        mk_user("next turn"),
        mk_assistant_calls(&["call_1"]),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("call_1"), "turn2")),
    ];
    assert_eq!(ensure_tool_result_pairing(&mut with_orphan), (1, 0));
    assert_eq!(with_orphan.len(), 5);
    assert!(matches!(
        &with_orphan[1],
        ConversationItem::ToolResult(tr) if tr.text_content() == "turn1"
    ));
    assert!(matches!(
        &with_orphan[4],
        ConversationItem::ToolResult(tr) if tr.text_content() == "turn2"
    ));
    assert_eq!(ensure_tool_result_pairing(&mut with_orphan), (0, 0));
}

#[test]
fn pairing_is_idempotent_on_duplicate_tool_call_id_e3b() {
    // 1. 单条 Assistant 内出现重复 ToolCallId 且缺失结果：仅补 1 条，二次调用严格幂等 (0, 0)。
    let mut missing_dup = vec![mk_assistant_calls(&["dup", "dup"])];
    assert_eq!(ensure_tool_result_pairing(&mut missing_dup), (0, 1));
    assert_eq!(missing_dup.len(), 2);
    assert_eq!(ensure_tool_result_pairing(&mut missing_dup), (0, 0));

    // 2. 单条 Assistant 内重复 ToolCallId 附带两条重复 ToolResult：剔除多余 1 条，二次调用幂等 (0, 0)。
    let mut extra_dup = vec![
        mk_assistant_calls(&["dup", "dup"]),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("dup"), "first")),
        ConversationItem::ToolResult(ToolResultItem::ok_text(mk_call_id("dup"), "second")),
    ];
    assert_eq!(ensure_tool_result_pairing(&mut extra_dup), (1, 0));
    assert_eq!(extra_dup.len(), 2);
    assert_eq!(ensure_tool_result_pairing(&mut extra_dup), (0, 0));
}

#[tokio::test]
async fn truncation_cjk_preview_boundary_e1a_and_explicit_tool_limit_e1b() {
    // E1a: CJK 多字节文本在 preview_chars/2 边界（落在 '测' 字中间）不越界且正确对齐后半段换行符。
    let cjk = "你好世界测试\n第二行中文内容\n第三行更多数据用于验证截断";
    let preview = format_persisted_preview(cjk, "/spill/cjk.txt", 10);
    assert!(preview.contains("/spill/cjk.txt"));
    assert!(preview.contains("你好世界测试\n"));
    assert!(!preview.contains("第二行"));

    // E1b: 显式 tool_limit 高于默认 single_result_ceiling 时应得到尊重（如 tool_search 100K）。
    let mut blocks = vec![ToolExecOutput::text("a".repeat(80), None)];
    let cfg = TruncationConfig {
        single_result_ceiling: 50,
        preview_chars: 20,
        turn_aggregate_chars: 200,
    };
    apply_single_result_limit(
        SessionId::now_v7(),
        &mk_call_id("c1"),
        &mut blocks,
        Some(100),
        cfg,
        None,
    )
    .await;
    if let ToolExecOutput::Text(tb) = &blocks[0] {
        assert_eq!(tb.text.len(), 80);
    } else {
        panic!("expected text block");
    }
}

#[tokio::test]
async fn exclusive_barrier_holds_during_async_aggregate_spill_e4a() {
    #[derive(Debug)]
    struct SlowSpillStore {
        spill_done: Arc<AtomicBool>,
    }
    impl OutputSpillStore for SlowSpillStore {
        fn spill<'a>(
            &'a self,
            _session_id: SessionId,
            tool_call_id: &'a ToolCallId,
            ext: &'static str,
            _payload: &'a [u8],
        ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
            let done = Arc::clone(&self.spill_done);
            let path = format!("/spill/{}.{ext}", tool_call_id.as_str());
            Box::pin(async move {
                sleep(Duration::from_millis(40)).await;
                done.store(true, Ordering::SeqCst);
                Ok(Arc::from(path))
            })
        }
    }

    #[derive(Debug, Deserialize, JsonSchema)]
    struct BarrierArgs {
        write: bool,
    }

    #[derive(Debug)]
    struct BarrierTool {
        spill_done: Arc<AtomicBool>,
        read_ran_before_spill_done: Arc<AtomicBool>,
    }
    impl TypedTool for BarrierTool {
        type Input = BarrierArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("barrier_tool")).unwrap(),
                "Test exclusive barrier during async spill",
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
                if input.write {
                    Ok(ToolOutput::ok_text("w".repeat(300)))
                } else {
                    if !self.spill_done.load(Ordering::SeqCst) {
                        self.read_ran_before_spill_done
                            .store(true, Ordering::SeqCst);
                    }
                    Ok(ToolOutput::ok_text("r"))
                }
            })
        }
    }

    let spill_done = Arc::new(AtomicBool::new(false));
    let read_before_done = Arc::new(AtomicBool::new(false));

    let mut b = ToolRegistryBuilder::new();
    b.register_core(BarrierTool {
        spill_done: Arc::clone(&spill_done),
        read_ran_before_spill_done: Arc::clone(&read_before_done),
    })
    .unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(reg);

    let rt = DefaultToolRuntime::default()
        .with_executor_config(ToolExecutorConfig {
            output_order: OutputOrder::Submission,
            truncation: TruncationConfig {
                single_result_ceiling: 10_000,
                preview_chars: 50,
                turn_aggregate_chars: 100,
            },
            ..ToolExecutorConfig::default()
        })
        .with_spill_store(Arc::new(SlowSpillStore { spill_done }));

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
    exec.as_mut().push_call(
        ToolUse::new(
            mk_call_id("w1"),
            ToolName::try_new(Arc::<str>::from("barrier_tool")).unwrap(),
            ToolInput::new(json!({"write": true})),
        )
        .with_raw_arguments(r#"{"write":true}"#),
    );
    exec.as_mut().push_call(
        ToolUse::new(
            mk_call_id("r1"),
            ToolName::try_new(Arc::<str>::from("barrier_tool")).unwrap(),
            ToolInput::new(json!({"write": false})),
        )
        .with_raw_arguments(r#"{"write":false}"#),
    );
    exec.as_mut().finish_stream();

    let mut statuses = Vec::new();
    while let Some(ToolBatchOutcome::Result { status, .. }) = exec.as_mut().next_outcome().await {
        statuses.push(status);
    }
    assert_eq!(
        statuses,
        vec![ToolResultStatus::Success, ToolResultStatus::Success]
    );
    assert!(
        !read_before_done.load(Ordering::SeqCst),
        "concurrent read must not bypass exclusive barrier while async aggregate spill is in flight"
    );
}

#[tokio::test]
async fn discard_stream_prevents_state_pollution_and_completed_event_e4b() {
    #[derive(Debug, Deserialize, JsonSchema)]
    struct EmptyArgs {}

    #[derive(Debug)]
    struct SlowDiscoverTool;
    impl TypedTool for SlowDiscoverTool {
        type Input = EmptyArgs;
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("slow_discover")).unwrap(),
                "Slow tool returning discovered_tools",
                ToolKind::Read,
            )
        }
        fn concurrency_safe(&self, _input: &Self::Input) -> bool {
            true
        }
        fn execute(
            self: Arc<Self>,
            _input: Self::Input,
            _ctx: ToolCallContext,
        ) -> BoxFuture<'static, Result<ToolOutput, ToolExecError>> {
            Box::pin(async move {
                sleep(Duration::from_millis(30)).await;
                let mut out = ToolOutput::ok_text("x".repeat(200));
                out.discovered_tools
                    .push(ToolName::try_new(Arc::<str>::from("phantom_tool")).unwrap());
                Ok(out)
            })
        }
    }

    let mut b = ToolRegistryBuilder::new();
    b.register_core(SlowDiscoverTool).unwrap();
    let reg = Arc::new(b.build().unwrap());
    let mut state = ToolSessionState::new(reg);
    let rt = DefaultToolRuntime::default().with_executor_config(ToolExecutorConfig {
        truncation: TruncationConfig {
            single_result_ceiling: 10_000,
            preview_chars: 50,
            turn_aggregate_chars: 100,
        },
        ..ToolExecutorConfig::default()
    });
    let (obs_tx, mut obs_rx) = mpsc::channel(16);
    {
        let exec = rt.begin_turn(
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
        exec.as_mut().push_call(
            ToolUse::new(
                mk_call_id("d1"),
                ToolName::try_new(Arc::<str>::from("slow_discover")).unwrap(),
                ToolInput::new(json!({})),
            )
            .with_raw_arguments("{}"),
        );
        sleep(Duration::from_millis(5)).await;
        exec.as_mut().discard_stream().await;
    }
    assert!(state.discovered_tools.is_empty());
    assert!(state.content_replacements.seen_ids.is_empty());
    assert!(state.content_replacements.replacements.is_empty());
    while let Ok(ev) = obs_rx.try_recv() {
        assert!(!matches!(ev, Event::ToolCallCompleted { .. }));
    }
}
