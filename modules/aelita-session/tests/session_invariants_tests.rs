//! `aelita-session` 显式/隐式不变量与反例回归测试套件（零锁、无 `sleep` 竞态）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::collections::VecDeque;
use std::fs;
use std::hash::Hash;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch, RequestPath};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{
    Event, HookPoint, LoopOutcome, SessionCloseReason, SessionOrigin, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigChangeAction, ConfigChangeContext, ConfigChangeHookOutcome, ConfigSource,
    HookChain, HookContextInjection, HookError, HookFuture, ObserveHookOutcome, PreCompactContext,
    PreCompactHookOutcome, SessionEndContext, SessionStartAction, SessionStartContext,
    SessionStartHookOutcome, ToolsUpdateAction, ToolsUpdateContext, ToolsUpdateHookOutcome,
    TurnStartContext, TurnStartHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionMode,
};
use aelita_protocol_serialization::{ReasoningConfig, Temperature};
use aelita_sampler::{
    AuthScheme, CompletedResponse, CredentialSource, Endpoint, EndpointUrl, InferenceLatencyStats,
    RequestOptions, SamplerCommand, SamplerEvent, SamplerMailAddr, SamplingChannel, SecretToken,
    StopReason,
};
use aelita_session::storage::{save_context_atomic, save_meta_atomic, save_session_atomic};
use aelita_session::{
    ControlDisposition, ControlHandle, DeferredRecord, ForkRange, ForkRequest, LoopConfigPatch,
    MailHandle, Session, SessionChannelCapacities, SessionConfig, SessionControlError,
    SessionError, SessionEvent, SessionExit, SessionExitReason, SessionHandle, SessionIdentity,
    SessionLoopError, SessionMailError, SessionMeta, SessionPaths, SessionRuntime,
    SessionStorageError, UsageOverflowError, UsageTracker, build_forked_data,
    build_forked_data_owned, ensure_session_not_exists, load_meta, load_session,
    repair_context_for_resume,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolDescriptor,
    ToolExposure, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, SyntheticReason, ToolResultItem, UserItem,
};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl as TypesEndpointUrl, MaxOutputTokens, ModeName,
    ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use smallvec::smallvec;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

fn target_temp_dir() -> TempDir {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn abs_path(path: PathBuf) -> AbsolutePathBuf {
    AbsolutePathBuf::try_from(path).unwrap()
}

fn paths_in(tmp: &TempDir, name: &str) -> SessionPaths {
    SessionPaths::from_dir(abs_path(tmp.path().join(name)))
}

fn created_identity(cwd: &TempDir) -> SessionIdentity {
    SessionIdentity {
        id: SessionId::now_v7(),
        name: Some(Arc::from("inv-session")),
        cwd: abs_path(cwd.path().to_path_buf()),
        origin: SessionOrigin::Created,
        parent: None,
        depth: 0,
        created_at: Timestamp::new(1_700_000_000_000),
    }
}

fn capacities(obs: usize) -> SessionChannelCapacities {
    let cap = |n| ChannelCapacity::try_new(n).unwrap();
    SessionChannelCapacities {
        mail: cap(16),
        commands: cap(16),
        owner: cap(8),
        observation: cap(obs),
    }
}

fn usage(prompt: u64, completion: u64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt.saturating_add(completion),
        reasoning_tokens: 0,
        cached_prompt_tokens: 0,
        cache_creation_prompt_tokens: 0,
        server_tool_calls: 0,
    }
}

fn test_active_model(model: &str, cw: u32) -> ActiveModelConfig {
    let model_id = ModelId::try_new(Arc::<str>::from(model)).unwrap();
    let endpoint_url = TypesEndpointUrl::try_new(Arc::<str>::from("https://mock.local")).unwrap();
    let mut spec = ModelWindowSpec::new(
        model_id.clone(),
        ApiProtocol::AnthropicMessages,
        endpoint_url,
        ContextWindow::try_new(cw).unwrap(),
        MaxOutputTokens::try_new(4096).unwrap(),
    );
    spec.native_compaction = NativeCompactionCapability::None;
    ActiveModelConfig {
        window_spec: spec,
        tool_profile: ToolModelProfile {
            protocol: ApiProtocol::AnthropicMessages,
            model_id,
            context_window: u64::from(cw),
            supports_vision: true,
            supports_strict_schema: true,
            deferred_capability: NativeDeferredCapability::None,
        },
        endpoint: Arc::new(Endpoint::new(
            EndpointUrl::try_new("https://mock.local".to_owned()).unwrap(),
            AuthScheme::Bearer,
            CredentialSource::None,
        )),
        request_path: RequestPath::try_new("/v1/messages").unwrap(),
        extra_headers: Vec::new(),
        sampler_options: RequestOptions::default(),
        reasoning_effort: ReasoningEffort::None,
        reasoning_config: None,
        temperature: None,
        top_p: None,
        text_verbosity: None,
        service_tier: None,
        prompt_cache_key: None,
        store: None,
        user_id: None,
        container_id: None,
        hosted_tools: Vec::new(),
        output_format: None,
        stop_sequences: None,
    }
}

fn test_config(mode: &str, model: &str) -> SessionConfig {
    SessionConfig {
        mode: ModeName::try_new(Arc::<str>::from(mode)).unwrap(),
        active_model: test_active_model(model, 128_000),
        system_prompt: None,
        loop_config: AgentLoopConfig::default(),
        capacities: capacities(256),
        max_agent_depth: 4,
    }
}

fn user_prompt(id: PromptId, delivery: Delivery, text: &str) -> Prompt {
    Prompt {
        id,
        source: PromptSource::User,
        delivery,
        created_at: Timestamp::new(1_700_000_000_000),
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

fn user_item(text: &str) -> ConversationItem {
    ConversationItem::User(UserItem::from_prompt(user_prompt(
        PromptId::now_v7(),
        Delivery::Steering,
        text,
    )))
}

fn assistant_text(text: &str) -> ConversationItem {
    ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_700_000_000_002),
        ModelId::try_new(Arc::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::Text(Text::plain(text))],
    ))
}

fn assistant_tool_use(call_id: &str, tool: &str) -> ConversationItem {
    let tu = ToolUse::new(
        ToolCallId::try_new(Arc::from(call_id)).unwrap(),
        ToolName::try_new(Arc::from(tool)).unwrap(),
        ToolInput::new(json!({})),
    );
    ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_700_000_000_003),
        ModelId::try_new(Arc::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::ToolUse(tu)],
    ))
}

fn tool_result(call_id: &str, text: &str) -> ConversationItem {
    ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: ToolCallId::try_new(Arc::from(call_id)).unwrap(),
        content: vec![ToolExecOutput::text(text, None)],
        is_error: false,
        cache_control: None,
    })
}

fn simple_registry(tool_name: &'static str, out_text: &'static str) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from(tool_name)).unwrap(),
                "test tool",
                ToolKind::Read,
            ),
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| Box::pin(async move { Ok(ToolOutput::ok_text(out_text)) })),
        )
        .unwrap(),
    ));
    Arc::new(b.build().unwrap())
}

fn make_text_response(text: &str, u: Usage) -> CompletedResponse {
    CompletedResponse {
        items: vec![assistant_text(text)],
        malformed_tool_calls: Vec::new(),
        usage: Some(u),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

fn make_tool_response(call_id: &str, tool_name: &str, u: Usage) -> CompletedResponse {
    CompletedResponse {
        items: vec![assistant_tool_use(call_id, tool_name)],
        malformed_tool_calls: Vec::new(),
        usage: Some(u),
        stop_reason: Some(StopReason::ToolUse),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

enum ScriptedReply {
    Immediate {
        text: String,
        usage: Usage,
    },
    ToolUse {
        call_id: &'static str,
        tool_name: &'static str,
        usage: Usage,
    },
    Gated {
        entered: Arc<Notify>,
        gate: Arc<Notify>,
        text: String,
        usage: Usage,
    },
    WaitForCancel {
        entered: Arc<Notify>,
        cancelled: Arc<Notify>,
    },
    StreamingThenComplete {
        deltas: usize,
        entered: Arc<Notify>,
        gate: Option<Arc<Notify>>,
        text: String,
        usage: Usage,
    },
}

fn spawn_sampler(
    replies: Vec<ScriptedReply>,
) -> (
    SamplerMailAddr,
    Arc<AtomicUsize>,
    mpsc::UnboundedReceiver<Value>,
    JoinHandle<()>,
) {
    let (tx, mut rx) = mpsc::channel::<SamplerCommand>(32);
    let (cap_tx, cap_rx) = mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);

    let task = tokio::spawn(async move {
        let mut queue = VecDeque::from(replies);
        while let Some(cmd) = rx.recv().await {
            if let SamplerCommand::Submit(req) = cmd {
                calls_bg.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_slice(&req.payload.body).unwrap();
                let _ = cap_tx.send(parsed);
                let reply = queue
                    .pop_front()
                    .unwrap_or_else(|| ScriptedReply::Immediate {
                        text: "default".to_owned(),
                        usage: usage(10, 5),
                    });
                tokio::spawn(async move {
                    let req = *req;
                    match reply {
                        ScriptedReply::Immediate { text, usage } => {
                            let _ = req
                                .response_tx
                                .send(SamplerEvent::Completed {
                                    request_id: req.request_id,
                                    response: Box::new(make_text_response(&text, usage)),
                                })
                                .await;
                        }
                        ScriptedReply::ToolUse {
                            call_id,
                            tool_name,
                            usage,
                        } => {
                            let _ = req
                                .response_tx
                                .send(SamplerEvent::Completed {
                                    request_id: req.request_id,
                                    response: Box::new(make_tool_response(
                                        call_id, tool_name, usage,
                                    )),
                                })
                                .await;
                        }
                        ScriptedReply::Gated {
                            entered,
                            gate,
                            text,
                            usage,
                        } => {
                            entered.notify_one();
                            tokio::select! {
                                _ = req.response_tx.closed() => {}
                                _ = gate.notified() => {
                                    let _ = req
                                        .response_tx
                                        .send(SamplerEvent::Completed {
                                            request_id: req.request_id,
                                            response: Box::new(make_text_response(&text, usage)),
                                        })
                                        .await;
                                }
                            }
                        }
                        ScriptedReply::WaitForCancel { entered, cancelled } => {
                            entered.notify_one();
                            req.response_tx.closed().await;
                            cancelled.notify_one();
                        }
                        ScriptedReply::StreamingThenComplete {
                            deltas,
                            entered,
                            gate,
                            text,
                            usage,
                        } => {
                            entered.notify_one();
                            if let Some(g) = gate {
                                tokio::select! {
                                    _ = req.response_tx.closed() => return,
                                    _ = g.notified() => {}
                                }
                            }
                            for i in 0..deltas {
                                if req
                                    .response_tx
                                    .send(SamplerEvent::ChannelToken {
                                        request_id: req.request_id,
                                        channel: SamplingChannel::Text,
                                        text: format!("d{i} "),
                                        chunk_index: i as u64,
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let _ = req
                                .response_tx
                                .send(SamplerEvent::Completed {
                                    request_id: req.request_id,
                                    response: Box::new(make_text_response(&text, usage)),
                                })
                                .await;
                        }
                    }
                });
            }
        }
    });
    (SamplerMailAddr::from_sender(tx), calls, cap_rx, task)
}

fn make_runtime(
    registry: Arc<ToolRegistry>,
    sampler: SamplerMailAddr,
    hooks: HookChain,
    perm_cfg: PermissionConfig,
    v1_cfg: V1Config,
    event_tx: Option<mpsc::Sender<SessionEvent>>,
) -> SessionRuntime {
    let compaction = V1CompactionStrategy::new(v1_cfg, sampler.clone());
    let permission = PermissionEngine::try_new(
        perm_cfg,
        Vec::new(),
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap();
    SessionRuntime {
        tool_registry: registry,
        tool_runtime: DefaultToolRuntime::new(),
        compaction,
        hooks,
        permission,
        sampler,
        permission_tx: None,
        event_tx,
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    }
}

async fn wait_event(
    rx: &mut mpsc::Receiver<SessionEvent>,
    mut pred: impl FnMut(&Event) -> bool,
) -> Vec<SessionEvent> {
    let mut seen = Vec::new();
    timeout(TEST_TIMEOUT, async {
        while let Some(ev) = rx.recv().await {
            let matched = pred(&ev.event);
            seen.push(ev);
            if matched {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for SessionEvent");
    seen
}

async fn wait_until_idle(control: &ControlHandle) {
    timeout(TEST_TIMEOUT, async {
        loop {
            if control
                .interrupt(TurnInterruptReason::UserAbort)
                .await
                .unwrap()
                == ControlDisposition::NoOp
            {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for Idle");
}

fn seed_history_on_disk(paths: &SessionPaths, identity: SessionIdentity, turns: usize) {
    fs::create_dir_all(paths.dir.as_path()).unwrap();
    let mut ctx = Context::new();
    for idx in 0..turns {
        ctx.push(user_item(&format!(
            "History section {idx}: {}",
            "Detailed invariant verification payload for compaction testing. ".repeat(10)
        )));
        ctx.push(assistant_text(&format!(
            "Ack section {idx}: {}",
            "Detailed assistant response payload. ".repeat(8)
        )));
    }
    let meta = SessionMeta::new(identity);
    fs::write(paths.meta.as_path(), serde_json::to_vec(&meta).unwrap()).unwrap();
    fs::write(paths.context.as_path(), serde_json::to_vec(&ctx).unwrap()).unwrap();
}

// ============================================================================
// INV-1: 类型级能力隔离（!Clone 独占句柄）+ 源码级零锁 / 禁黑魔法静态门禁
// ============================================================================

#[test]
fn inv01_type_level_ownership_and_zero_lock_source_audit() {
    fn assert_send<T: Send>() {}
    fn assert_clone_send_sync<T: Clone + Send + Sync>() {}
    fn assert_value_type<T: Clone + PartialEq + Eq + Hash + Serialize + DeserializeOwned>() {}
    fn assert_exit_type<T: Clone + PartialEq + Eq>() {}

    assert_send::<SessionHandle>();
    assert_clone_send_sync::<MailHandle>();
    assert_clone_send_sync::<ControlHandle>();
    assert_value_type::<SessionPaths>();
    assert_exit_type::<SessionExit>();

    // 利用 autoref 特化证明 `SessionHandle` 与 `SessionRuntime` 绝未实现 `Clone`。
    struct CloneProbe<T>(PhantomData<T>);
    trait NotClone {
        fn is_clone(&self) -> bool {
            false
        }
    }
    impl<T> NotClone for &CloneProbe<T> {}
    impl<T: Clone> CloneProbe<T> {
        fn is_clone(&self) -> bool {
            true
        }
    }
    assert!(
        !(&CloneProbe::<SessionHandle>(PhantomData)).is_clone(),
        "SessionHandle must NOT implement Clone"
    );
    assert!(
        !(&CloneProbe::<SessionRuntime>(PhantomData)).is_clone(),
        "SessionRuntime must NOT implement Clone"
    );
    assert!(CloneProbe::<MailHandle>(PhantomData).is_clone());
    assert!(CloneProbe::<ControlHandle>(PhantomData).is_clone());

    // 源码级静态审计：生产代码严禁出现任何锁、mem::take/replace/swap、unwrap/expect/panic!
    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                collect_rs(&p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs(&src_dir, &mut files);
    assert!(!files.is_empty());

    let forbidden = [
        "Mutex",
        "RwLock",
        "parking_lot",
        "DashMap",
        "RefCell",
        "mem::take",
        "mem::replace",
        "mem::swap",
        ".unwrap()",
        ".expect(",
        "unwrap_or_default",
        "panic!",
        "todo!",
        "unimplemented!",
    ];
    for file in files {
        let content = fs::read_to_string(&file).unwrap();
        for (idx, line) in content.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for pat in forbidden {
                assert!(
                    !code.contains(pat),
                    "forbidden pattern `{pat}` found at {}:{}: {line}",
                    file.display(),
                    idx + 1
                );
            }
        }
    }
}

// ============================================================================
// INV-2: 存储半写防覆写、损坏 JSON Fail-Closed、写失败零残留 .tmp
// ============================================================================

#[tokio::test]
async fn inv02_storage_partial_files_corrupt_json_and_zero_orphan_tmp_on_failure() {
    for bad in ["relative/dir", ".", "..", "a/b"] {
        assert!(matches!(
            SessionPaths::try_from_dir(bad),
            Err(SessionStorageError::InvalidPath { .. })
        ));
    }

    let tmp = target_temp_dir();

    // 1. 仅存在 context.json（崩溃半写）：create 拒覆写，resume Fail-Closed
    let only_ctx = paths_in(&tmp, "only-context");
    save_context_atomic(&only_ctx, &Context::new())
        .await
        .unwrap();
    assert!(matches!(
        ensure_session_not_exists(&only_ctx).await,
        Err(SessionStorageError::AlreadyExists { .. })
    ));
    assert!(matches!(
        load_session(&only_ctx).await,
        Err(SessionStorageError::NotFound { .. })
    ));

    // 2. 仅存在 meta.json（崩溃半写）：create 拒覆写，resume Fail-Closed
    let only_meta = paths_in(&tmp, "only-meta");
    save_meta_atomic(&only_meta, &SessionMeta::new(created_identity(&tmp)))
        .await
        .unwrap();
    assert!(matches!(
        ensure_session_not_exists(&only_meta).await,
        Err(SessionStorageError::AlreadyExists { .. })
    ));
    assert!(matches!(
        load_session(&only_meta).await,
        Err(SessionStorageError::NotFound { .. })
    ));

    // 3. 损坏 meta.json 与损坏 context.json 均返回 Deserialize
    let bad_meta = paths_in(&tmp, "corrupt-meta");
    fs::create_dir_all(bad_meta.dir.as_path()).unwrap();
    fs::write(bad_meta.meta.as_path(), b"{broken-json").unwrap();
    fs::write(bad_meta.context.as_path(), b"[]").unwrap();
    assert!(matches!(
        load_session(&bad_meta).await,
        Err(SessionStorageError::Deserialize { kind: "meta", .. })
    ));

    let bad_ctx = paths_in(&tmp, "corrupt-ctx");
    save_meta_atomic(&bad_ctx, &SessionMeta::new(created_identity(&tmp)))
        .await
        .unwrap();
    fs::write(bad_ctx.context.as_path(), b"{not-a-context").unwrap();
    assert!(matches!(
        load_session(&bad_ctx).await,
        Err(SessionStorageError::Deserialize {
            kind: "context",
            ..
        })
    ));

    // 4. 原子写入失败时绝不残留 `.tmp` 文件
    let sabotage = paths_in(&tmp, "write-fail-no-tmp");
    fs::create_dir_all(sabotage.context.as_path()).unwrap();
    fs::write(sabotage.context.as_path().join("blocker"), b"x").unwrap();
    let err = save_session_atomic(
        &sabotage,
        &SessionMeta::new(created_identity(&tmp)),
        &Context::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SessionStorageError::Io { .. }));
    for entry in fs::read_dir(sabotage.dir.as_path()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp"),
            "failed atomic write must clean up temp file, found: {name}"
        );
    }
}

// ============================================================================
// INV-3: Identity 血缘真值表完备校验 + 前置校验失败零副作用（不写盘不调 Hook）
// ============================================================================

struct CountingStartHook {
    calls: Arc<AtomicUsize>,
    abort_reason: Option<&'static str>,
}

impl AgentLoopHook for CountingStartHook {
    fn name(&self) -> &str {
        "counting_start"
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.abort_reason {
            Some(r) => HookFuture::ok(SessionStartHookOutcome {
                action: SessionStartAction::Abort {
                    reason: Arc::from(r),
                },
                ..SessionStartHookOutcome::default()
            }),
            None => HookFuture::ok(SessionStartHookOutcome::default()),
        }
    }
}

#[tokio::test]
async fn inv03_identity_lineage_truth_table_and_zero_side_effect_validation() {
    let tmp = target_temp_dir();

    // 1. Exhaustive SessionIdentity::validate truth table
    let root = created_identity(&tmp);
    assert!(root.validate(0).is_ok(), "root allowed when max_depth == 0");

    let mut empty_name = created_identity(&tmp);
    empty_name.name = Some(Arc::from(""));
    assert!(matches!(empty_name.validate(4), Err(SessionError::BlankName)));

    let mut ws_name = created_identity(&tmp);
    ws_name.name = Some(Arc::from(" \t\r\n "));
    assert!(matches!(ws_name.validate(4), Err(SessionError::BlankName)));

    let mut no_name = created_identity(&tmp);
    no_name.name = None;
    assert!(no_name.validate(4).is_ok());

    let mut parent_zero_depth = created_identity(&tmp);
    parent_zero_depth.parent = Some(SessionId::now_v7());
    parent_zero_depth.depth = 0;
    assert!(matches!(
        parent_zero_depth.validate(4),
        Err(SessionError::InvalidLineage { .. })
    ));

    let mut no_parent_nonzero_depth = created_identity(&tmp);
    no_parent_nonzero_depth.depth = 1;
    assert!(matches!(
        no_parent_nonzero_depth.validate(4),
        Err(SessionError::InvalidLineage { .. })
    ));

    let mut exact_max_depth = created_identity(&tmp);
    exact_max_depth.parent = Some(SessionId::now_v7());
    exact_max_depth.depth = 2;
    assert!(exact_max_depth.validate(2).is_ok());
    assert!(matches!(
        exact_max_depth.validate(1),
        Err(SessionError::DepthExceeded {
            depth: 2,
            max_agent_depth: 1
        })
    ));

    let mut self_parent = created_identity(&tmp);
    self_parent.parent = Some(self_parent.id);
    self_parent.depth = 1;
    assert!(matches!(
        self_parent.validate(4),
        Err(SessionError::InvalidLineage { .. })
    ));

    let mut self_fork = created_identity(&tmp);
    self_fork.origin = SessionOrigin::Forked {
        parent_session_id: self_fork.id,
    };
    assert!(matches!(
        self_fork.validate(4),
        Err(SessionError::InvalidLineage { .. })
    ));

    // 2. 无效 AgentLoopConfig 在 create 中零写盘、零 Hook 调用
    let bad_configs = [
        AgentLoopConfig {
            max_turns: Some(0),
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            retry_base_delay_ms: 0,
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            sampler_event_channel_capacity: 0,
            ..AgentLoopConfig::default()
        },
        AgentLoopConfig {
            max_overflow_compact_passes: 0,
            ..AgentLoopConfig::default()
        },
    ];
    for (idx, lc) in bad_configs.into_iter().enumerate() {
        let p = paths_in(&tmp, &format!("bad-cfg-{idx}"));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(CountingStartHook {
                calls: Arc::clone(&hook_calls),
                abort_reason: None,
            }))
            .unwrap();
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut cfg = test_config("exec", "model-v1");
        cfg.loop_config = lc;
        let err = Session::create(
            created_identity(&tmp),
            p.clone(),
            cfg,
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SessionError::InvalidConfig(_)));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
        assert!(!p.dir.as_path().exists());
    }

    // 3. resume 时磁盘 meta.json 越界深度在 Hook 前拒绝，且 Hook Abort 不覆写需修复磁盘
    let deep_paths = paths_in(&tmp, "deep-disk");
    let mut deep_id = created_identity(&tmp);
    deep_id.parent = Some(SessionId::now_v7());
    deep_id.depth = 3;
    save_session_atomic(&deep_paths, &SessionMeta::new(deep_id), &Context::new())
        .await
        .unwrap();
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let mut hooks = HookChain::new();
    hooks
        .try_push(Box::new(CountingStartHook {
            calls: Arc::clone(&hook_calls),
            abort_reason: None,
        }))
        .unwrap();
    let (sampler, _, _, _t) = spawn_sampler(Vec::new());
    let mut cfg = test_config("exec", "model-v1");
    cfg.max_agent_depth = 2;
    let err = Session::resume(
        deep_paths,
        cfg,
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            hooks,
            PermissionConfig::default(),
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SessionError::DepthExceeded { .. }));
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);

    // 4. resume 需修复上下文但 on_session_start Abort 时，磁盘原内容绝不被改写
    let abort_paths = paths_in(&tmp, "resume-abort-untouched");
    let mut broken_ctx = Context::new();
    broken_ctx.push(tool_result("orphan_keep", "raw"));
    broken_ctx.push(user_item("hello"));
    save_session_atomic(
        &abort_paths,
        &SessionMeta::new(created_identity(&tmp)),
        &broken_ctx,
    )
    .await
    .unwrap();
    let before_bytes = fs::read(abort_paths.context.as_path()).unwrap();

    let mut abort_hooks = HookChain::new();
    abort_hooks
        .try_push(Box::new(CountingStartHook {
            calls: Arc::new(AtomicUsize::new(0)),
            abort_reason: Some("deny-resume"),
        }))
        .unwrap();
    let (sampler2, _, _, _t2) = spawn_sampler(Vec::new());
    let err = Session::resume(
        abort_paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler2,
            abort_hooks,
            PermissionConfig::default(),
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, SessionError::StartAborted { .. }));
    assert_eq!(fs::read(abort_paths.context.as_path()).unwrap(), before_bytes);
}

// ============================================================================
// INV-4: repair_context_for_resume 顺序证明、幂等性与 resume 按需回写
// ============================================================================

#[tokio::test]
async fn inv04_repair_ordering_idempotence_and_resume_conditional_write() {
    // 1. 顺序证明：必须先 repair_tool_pairs 再 ensure_valid_head
    // [ToolResult(orphan), User("hi"), Assistant("ok")] 清除孤儿后首条已是 User，head_repaired 必须为 false
    let mut orphan_before_user = Context::new();
    orphan_before_user.push(tool_result("orphan_head", "stale"));
    orphan_before_user.push(user_item("hi"));
    orphan_before_user.push(assistant_text("ok"));
    let (repaired, summary) =
        repair_context_for_resume(orphan_before_user, Timestamp::new(1_700_000_000_100));
    assert_eq!(summary.removed_orphan_results, 1);
    assert!(
        !summary.head_repaired,
        "ensure_valid_head must run AFTER orphan removal so valid User head is not prepended with a bogus placeholder"
    );
    assert_eq!(repaired.len(), 2);

    // 2. 多种损坏历史上的严格幂等性
    let cases = [
        vec![assistant_text("assistant-first")],
        vec![user_item("u1"), assistant_tool_use("c1", "read")],
        vec![
            user_item("u1"),
            assistant_tool_use("c1", "read"),
            tool_result("c1", "r1"),
            tool_result("c1", "dup"),
            tool_result("orphan", "bad"),
        ],
        vec![
            tool_result("orphan_0", "x"),
            assistant_tool_use("c2", "write"),
        ],
    ];
    for items in cases {
        let (r1, s1) =
            repair_context_for_resume(Context::from_conversations(items), Timestamp::new(1_000));
        assert!(s1.any_changed());
        let r1_copy = Context::from_conversations(r1.conversations().to_vec());
        let (r2, s2) = repair_context_for_resume(r1_copy, Timestamp::new(2_000));
        assert!(
            !s2.any_changed(),
            "repair_context_for_resume must be strictly idempotent"
        );
        assert_eq!(r2, r1);
    }

    // 3. resume 条件回写：干净历史（带自定义缩进 JSON）不触发磁盘写；损坏历史触发回写
    let tmp = target_temp_dir();
    let clean_paths = paths_in(&tmp, "resume-clean-no-write");
    fs::create_dir_all(clean_paths.dir.as_path()).unwrap();
    let mut clean_ctx = Context::new();
    clean_ctx.push(user_item("clean"));
    clean_ctx.push(assistant_text("reply"));
    let pretty_ctx = serde_json::to_vec_pretty(&clean_ctx).unwrap();
    fs::write(
        clean_paths.meta.as_path(),
        serde_json::to_vec_pretty(&SessionMeta::new(created_identity(&tmp))).unwrap(),
    )
    .unwrap();
    fs::write(clean_paths.context.as_path(), &pretty_ctx).unwrap();

    let (sampler, _, _, _t) = spawn_sampler(Vec::new());
    let handle = Session::resume(
        clean_paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(clean_paths.context.as_path()).unwrap(),
        pretty_ctx,
        "clean resume with zero injections must not needlessly rewrite context.json"
    );
    handle
        .evict(aelita_events::SessionEvictReason::IdleTimeout)
        .await
        .unwrap();
}

// ============================================================================
// INV-5: Fork 借用/零拷贝等价性、截断边界与 deferred/lineage 清理
// ============================================================================

#[test]
fn inv05_fork_borrowed_owned_equivalence_truncation_and_deferred_reset() {
    let tmp = target_temp_dir();
    let mut id = created_identity(&tmp);
    id.parent = Some(SessionId::now_v7());
    id.depth = 2;
    let mut src_meta = SessionMeta::new(id);
    src_meta.usage = usage(500, 120);
    src_meta.next_turn = TurnIndex::new(7);
    src_meta
        .discovered_tools
        .push(ToolName::try_new(Arc::from("dyn_tool")).unwrap());
    src_meta.deferred_call = Some(DeferredRecord {
        turn: TurnIndex::new(6),
        ordinal: 0,
        tool_call: ToolUse::new(
            ToolCallId::try_new(Arc::from("c_def")).unwrap(),
            ToolName::try_new(Arc::from("ext")).unwrap(),
            ToolInput::new(json!({})),
        ),
        placeholder: ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::from("c_def")).unwrap(),
            "placeholder",
        ),
    });

    let mut ctx = Context::new();
    ctx.push(user_item("u1"));
    ctx.push(assistant_tool_use("c1", "read"));
    ctx.push(tool_result("c1", "ok1"));
    ctx.push(assistant_text("a1"));
    ctx.push(user_item("u2"));
    ctx.push(assistant_text("a2"));

    let ts = Timestamp::new(1_700_000_001_000);
    let ranges = [
        ForkRange::Full,
        ForkRange::ContextLen(0),
        ForkRange::ContextLen(2),
        ForkRange::ContextLen(ctx.len()),
        ForkRange::LastTurns(NonZeroUsize::new(1).unwrap()),
        ForkRange::LastTurns(NonZeroUsize::new(99).unwrap()),
    ];
    for (idx, range) in ranges.into_iter().enumerate() {
        let req = ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from(format!("fork-{idx}"))),
            target_paths: paths_in(&tmp, &format!("fk-{idx}")),
            range,
        };
        let (bm, bc) = build_forked_data(&src_meta, &ctx, &req, ts).unwrap();
        let ctx_copy = Context::from_conversations(ctx.conversations().to_vec());
        let (om, oc) =
            build_forked_data_owned(src_meta.clone(), ctx_copy, req.clone(), ts).unwrap();
        assert_eq!(om, bm);
        assert_eq!(oc, bc);
        assert_eq!(
            om.identity.origin,
            SessionOrigin::Forked {
                parent_session_id: src_meta.identity.id
            }
        );
        assert_eq!(om.identity.parent, None);
        assert_eq!(om.identity.depth, 0);
        assert_eq!(om.usage, Usage::default());
        assert_eq!(om.next_turn, TurnIndex::new(0));
        assert_eq!(om.deferred_call, None);
        assert_eq!(om.discovered_tools, src_meta.discovered_tools);
        if matches!(range, ForkRange::ContextLen(0)) {
            assert!(oc.is_empty());
        }
    }

    // 空白名称与越界在借用和零拷贝两版本上均拒绝
    for bad_req in [
        ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("   ")),
            target_paths: paths_in(&tmp, "bad-name"),
            range: ForkRange::Full,
        },
        ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: paths_in(&tmp, "bad-len"),
            range: ForkRange::ContextLen(ctx.len() + 1),
        },
        ForkRequest {
            new_id: src_meta.identity.id,
            name: None,
            target_paths: paths_in(&tmp, "bad-self"),
            range: ForkRange::Full,
        },
    ] {
        assert!(build_forked_data(&src_meta, &ctx, &bad_req, ts).is_err());
        let ctx_copy = Context::from_conversations(ctx.conversations().to_vec());
        assert!(build_forked_data_owned(src_meta.clone(), ctx_copy, bad_req, ts).is_err());
    }
}

// ============================================================================
// INV-6 (CE-3 回归): 并发 Busy Fork 指向同一目标路径互斥防覆写 + 局部路径冲突拒绝
// ============================================================================

#[tokio::test]
async fn inv06_ce3_concurrent_busy_forks_same_target_mutually_exclusive() {
    let tmp = target_temp_dir();
    let parent_paths = paths_in(&tmp, "parent-race");
    let shared_target = paths_in(&tmp, "shared-fork-target");
    let turn1_entered = Arc::new(Notify::new());
    let turn1_gate = Arc::new(Notify::new());

    let (sampler, _, _, _t) = spawn_sampler(vec![
        ScriptedReply::ToolUse {
            call_id: "c_turn0",
            tool_name: "read_note",
            usage: usage(40, 10),
        },
        ScriptedReply::Gated {
            entered: Arc::clone(&turn1_entered),
            gate: Arc::clone(&turn1_gate),
            text: "parent-done".to_owned(),
            usage: usage(40, 10),
        },
    ]);

    let parent = Session::create(
        created_identity(&tmp),
        parent_paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("read_note", "COMMITTED_FACT"),
            sampler,
            HookChain::new(),
            PermissionConfig {
                initial_mode: PermissionMode::Bypass,
                ..PermissionConfig::default()
            },
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    parent
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "go"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, turn1_entered.notified())
        .await
        .unwrap();

    // 局部路径冲突（仅 meta 相同）也必须报 ForkSamePaths
    let mut partial_collision = paths_in(&tmp, "other-dir");
    partial_collision.meta = parent_paths.meta.clone();
    let same_err = parent
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: partial_collision,
            range: ForkRange::Full,
        })
        .await
        .unwrap_err();
    assert!(matches!(same_err, SessionControlError::ForkSamePaths));

    // 并发发起 8 个指向同一 target_paths 的 Busy Fork：必须且仅有 1 个成功，其余 7 个 AlreadyExists
    let mut futs = Vec::new();
    for idx in 0..8 {
        let ctrl = parent.control.clone();
        let target = shared_target.clone();
        let new_id = SessionId::now_v7();
        futs.push(tokio::spawn(async move {
            let res = ctrl
                .fork(ForkRequest {
                    new_id,
                    name: Some(Arc::from(format!("racer-{idx}"))),
                    target_paths: target,
                    range: ForkRange::Full,
                })
                .await;
            (new_id, res)
        }));
    }

    let mut winners = Vec::new();
    let mut already_exists = 0_usize;
    for h in futs {
        let (id, res) = timeout(TEST_TIMEOUT, h).await.unwrap().unwrap();
        match res {
            Ok(p) => {
                assert_eq!(p, shared_target);
                winners.push(id);
            }
            Err(SessionControlError::Storage(SessionStorageError::AlreadyExists { .. })) => {
                already_exists += 1;
            }
            other => panic!("unexpected concurrent fork result: {other:?}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one concurrent fork must win");
    assert_eq!(already_exists, 7);

    let (disk_meta, _) = load_session(&shared_target).await.unwrap();
    assert_eq!(
        disk_meta.identity.id, winners[0],
        "disk meta must match the sole winning fork without overwrite"
    );

    turn1_gate.notify_one();
    parent
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
}

// ============================================================================
// INV-7 (CE-1 回归): UsageTracker 全字段原子性 + UsageOverflow 禁止 finish() 污染磁盘
// ============================================================================

#[tokio::test]
async fn inv07_ce1_usage_overflow_fail_closed_preserves_clean_disk_and_tracker_atomicity() {
    // 1. UsageTracker 全部 7 个字段任一溢出均原子回滚，全部字段保持不变
    let base = Usage {
        prompt_tokens: 10,
        completion_tokens: 20,
        total_tokens: 30,
        reasoning_tokens: 40,
        cached_prompt_tokens: 50,
        cache_creation_prompt_tokens: 60,
        server_tool_calls: 70,
    };
    let deltas = [
        Usage {
            prompt_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            completion_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            total_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            reasoning_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            cached_prompt_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            cache_creation_prompt_tokens: u64::MAX,
            ..Usage::default()
        },
        Usage {
            server_tool_calls: u64::MAX,
            ..Usage::default()
        },
    ];
    for d in deltas {
        let mut t = UsageTracker::from_initial(base);
        assert_eq!(t.merge(&d), Err(UsageOverflowError));
        assert_eq!(t.total, base, "overflow must leave all 7 fields untouched");
    }

    // 2. CE-1 端到端回归：UsageOverflow 终止后，磁盘绝不能被 finish() 写入分裂的 next_turn/context
    let tmp = target_temp_dir();
    let paths = paths_in(&tmp, "overflow-disk-integrity");
    let mut seed_meta = SessionMeta::new(created_identity(&tmp));
    seed_meta.usage.prompt_tokens = u64::MAX - 5;
    seed_meta.usage.total_tokens = u64::MAX - 5;
    save_session_atomic(&paths, &seed_meta, &Context::new())
        .await
        .unwrap();

    let (sampler, _, _, _t) = spawn_sampler(vec![ScriptedReply::Immediate {
        text: "overflow-turn".to_owned(),
        usage: usage(20, 5),
    }]);
    let handle = Session::resume(
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    handle
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "trigger"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let err = timeout(TEST_TIMEOUT, handle.join())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(err, SessionLoopError::UsageOverflow(_)));

    let (disk_meta, disk_ctx) = load_session(&paths).await.unwrap();
    assert_eq!(disk_meta.usage, seed_meta.usage);
    assert_eq!(
        disk_meta.next_turn,
        TurnIndex::new(0),
        "finish() must NOT advance next_turn on disk after UsageOverflow"
    );
    assert!(
        disk_ctx.is_empty(),
        "finish() must NOT write un-accounted turn context to disk after UsageOverflow"
    );
}

// ============================================================================
// INV-8 (CE-2 回归): Idle 入口排队 ForceCompact 绝不触发 OccupancyLost
// ============================================================================

#[tokio::test]
async fn inv08_ce2_queued_force_compact_on_idle_entry_never_loses_occupancy() {
    let tmp = target_temp_dir();
    let paths = paths_in(&tmp, "force-compact-idle-entry");
    seed_history_on_disk(&paths, created_identity(&tmp), 3);

    let summary = format!(
        "<summary>{}</summary>",
        "Compacted summary preserving all essential session facts cleanly. ".repeat(4)
    );
    let mut replies = vec![ScriptedReply::Immediate {
        text: summary.clone(),
        usage: usage(30, 10),
    }];
    let mut gates = Vec::new();
    for idx in 0..4 {
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        gates.push((Arc::clone(&entered), Arc::clone(&gate)));
        replies.push(ScriptedReply::Gated {
            entered,
            gate,
            text: format!("turn-reply-{idx}"),
            usage: usage(20, 5),
        });
        replies.push(ScriptedReply::Immediate {
            text: summary.clone(),
            usage: usage(30, 10),
        });
    }

    let (sampler, _, _, _t) = spawn_sampler(replies);
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 64 },
        ..V1Config::default()
    };
    let handle = Session::resume(
        paths,
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            HookChain::new(),
            PermissionConfig::default(),
            v1_cfg,
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // 立即在 create/resume 返回瞬间（session_loop 尚未 poll select!，首拍进 drain_idle_inputs）发 ForceCompact
    let disp = timeout(TEST_TIMEOUT, handle.control.force_compact(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(disp, ControlDisposition::Applied);
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(
            e,
            Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
        )
    })
    .await;
    wait_until_idle(&handle.control).await;

    // 连续 4 轮在 Gated Run 放行瞬间同时投递 ForceCompact，验证切换 Busy->Idle->drain_idle_inputs 零崩溃
    for (idx, (entered, gate)) in gates.into_iter().enumerate() {
        handle
            .mail
            .push(
                user_prompt(
                    PromptId::now_v7(),
                    Delivery::Steering,
                    &format!("round {idx} {}", "padding ".repeat(30)),
                ),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();
        gate.notify_one();
        let d = timeout(TEST_TIMEOUT, handle.control.force_compact(None))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            d,
            ControlDisposition::Applied | ControlDisposition::Deferred
        ));
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::CompactionCompleted { .. } | Event::CompactionFailed { .. }
            )
        })
        .await;
        wait_until_idle(&handle.control).await;
    }

    let exit = handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    assert!(matches!(exit.reason, SessionExitReason::Closed { .. }));
}

// ============================================================================
// INV-9 (CE-4 & CE-9 回归): discovered_tools 重复元集双射同步 + resume 规范重绑
// ============================================================================

#[tokio::test]
async fn inv09_ce4_ce9_discovered_tools_duplicate_bijection_and_resume_rebinding() {
    let tmp = target_temp_dir();
    let paths = paths_in(&tmp, "dup-discovered-tools");

    // 磁盘预置重复项 ["tool_a", "tool_a"]（len = 2，但集合基数 = 1）
    let mut seed_meta = SessionMeta::new(created_identity(&tmp));
    let tool_a = ToolName::try_new(Arc::from("tool_a")).unwrap();
    let tool_b = ToolName::try_new(Arc::from("tool_b")).unwrap();
    seed_meta.discovered_tools = vec![tool_a.clone(), tool_a.clone()];
    save_session_atomic(&paths, &seed_meta, &Context::new())
        .await
        .unwrap();

    // 构造工具注册表：discover_b 执行时激活 tool_b（使 tool_state.discovered_tools = {"tool_a", "tool_b"}，len = 2！）
    let mut builder = ToolRegistryBuilder::new();
    let tool_b_for_exec = tool_b.clone();
    builder.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::from("discover_b")).unwrap(),
                "discovers tool_b",
                ToolKind::Read,
            ),
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| {
                let tb = tool_b_for_exec.clone();
                Box::pin(async move {
                    let mut out = ToolOutput::ok_text("discovered-b");
                    out.discovered_tools.push(tb);
                    Ok(out)
                })
            }),
        )
        .unwrap(),
    ));
    for name in ["tool_a", "tool_b"] {
        let mut desc = ToolDescriptor::core(
            ToolName::try_new(Arc::from(name)).unwrap(),
            "deferred dynamic tool",
            ToolKind::Read,
        );
        desc.exposure = ToolExposure::Deferred;
        builder.register_core_dyn(Arc::new(
            JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                SchemaPrepareConfig::default(),
                true,
                Arc::new(|_, _| Box::pin(async { Ok(ToolOutput::ok_text("ok")) })),
            )
            .unwrap(),
        ));
    }
    let registry = Arc::new(builder.build().unwrap());

    let (sampler, _, _, _t) = spawn_sampler(vec![
        ScriptedReply::ToolUse {
            call_id: "c_disc",
            tool_name: "discover_b",
            usage: usage(20, 5),
        },
        ScriptedReply::Immediate {
            text: "done".to_owned(),
            usage: usage(20, 5),
        },
    ]);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let handle = Session::resume(
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            registry,
            sampler,
            HookChain::new(),
            PermissionConfig {
                initial_mode: PermissionMode::Bypass,
                ..PermissionConfig::default()
            },
            V1Config::default(),
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    handle
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "discover"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();

    let final_meta = load_meta(&paths).await.unwrap();
    let mut names: Vec<&str> = final_meta
        .discovered_tools
        .iter()
        .map(ToolName::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["tool_a", "tool_b"],
        "sync_meta_from_idle must NOT drop tool_b when disk had duplicate [tool_a, tool_a]"
    );
}

// ============================================================================
// INV-10 (CE-5 回归): SwitchModel 穷举差异完整性 + 凭据脱敏不泄密
// ============================================================================

#[tokio::test]
async fn inv10_ce5_switch_model_diff_completeness_and_secret_redaction() {
    let tmp = target_temp_dir();
    let (sampler, _, _, _t) = spawn_sampler(Vec::new());
    let (ev_tx, mut ev_rx) = mpsc::channel(128);

    let mut initial_cfg = test_config("exec", "model-v1");
    initial_cfg.active_model.endpoint = Arc::new(Endpoint::new(
        EndpointUrl::try_new("https://mock.local".to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::Static(SecretToken::try_new("sk-old-secret-111".to_owned()).unwrap()),
    ));

    let handle = Session::create(
        created_identity(&tmp),
        paths_in(&tmp, "diff-complete"),
        initial_cfg,
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionInitialized { .. })
    })
    .await;

    // 1. 仅轮换 API Key（其余字段全同）必须 Applied（绝非 NoOp），且事件中绝不泄漏明文密钥
    let mut rotated = test_active_model("model-v1", 128_000);
    rotated.endpoint = Arc::new(Endpoint::new(
        EndpointUrl::try_new("https://mock.local".to_owned()).unwrap(),
        AuthScheme::Bearer,
        CredentialSource::Static(
            SecretToken::try_new("sk-rotated-secret-999".to_owned()).unwrap(),
        ),
    ));
    assert_eq!(
        handle
            .control
            .switch_model(ConfigSource::RuntimeOverride, rotated)
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let evs = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionConfigChanged { .. })
    })
    .await;
    let cfg_ev = evs
        .iter()
        .find_map(|e| match &e.event {
            Event::SessionConfigChanged { changes, .. } => Some(changes),
            _ => None,
        })
        .unwrap();
    assert!(cfg_ev.iter().any(|c| c.key.as_ref() == "endpoint"));
    let serialized = serde_json::to_string(cfg_ev).unwrap();
    assert!(
        !serialized.contains("sk-old-secret-111") && !serialized.contains("sk-rotated-secret-999"),
        "SessionConfigChanged must NEVER leak raw credentials: {serialized}"
    );

    // 2. 空 Option 补丁（全 None）直接 NoOp；非法补丁在入队前同步拒绝；部分字段补丁不覆盖其它字段
    assert_eq!(
        handle
            .control
            .update_inference(ConfigSource::RuntimeOverride, InferencePatch::default())
            .await
            .unwrap(),
        ControlDisposition::NoOp
    );
    assert_eq!(
        handle
            .control
            .update_loop_config(ConfigSource::RuntimeOverride, LoopConfigPatch::default())
            .await
            .unwrap(),
        ControlDisposition::NoOp
    );
    let invalid_loop_err = handle
        .control
        .update_loop_config(
            ConfigSource::RuntimeOverride,
            LoopConfigPatch {
                max_turns: Some(Some(0)),
                ..LoopConfigPatch::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        invalid_loop_err,
        SessionControlError::InvalidLoopConfig(_)
    ));

    // 先设置 max_turns = Some(7)，再只补丁 emit_raw_frames = true，验证 previous/current 且不覆盖 max_turns
    assert_eq!(
        handle
            .control
            .update_loop_config(
                ConfigSource::RuntimeOverride,
                LoopConfigPatch {
                    max_turns: Some(Some(7)),
                    ..LoopConfigPatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionConfigChanged { .. })
    })
    .await;
    assert_eq!(
        handle
            .control
            .update_loop_config(
                ConfigSource::RuntimeOverride,
                LoopConfigPatch {
                    emit_raw_frames: Some(true),
                    ..LoopConfigPatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let evs_loop = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionConfigChanged { .. })
    })
    .await;
    let loop_changes = evs_loop
        .iter()
        .find_map(|e| match &e.event {
            Event::SessionConfigChanged { changes, .. } => Some(changes),
            _ => None,
        })
        .unwrap();
    assert_eq!(loop_changes.len(), 1);
    assert_eq!(loop_changes[0].key.as_ref(), "emit_raw_frames");
    assert_eq!(loop_changes[0].previous, Some(Value::Bool(false)));
    assert_eq!(loop_changes[0].current, Some(Value::Bool(true)));

    // 3. Option 补丁清空与设置：None -> Some 与 Some -> None 必须保留真正的 None，绝不为 Some("None") 或 Some(Value::Null)
    assert_eq!(
        handle
            .control
            .update_inference(
                ConfigSource::RuntimeOverride,
                InferencePatch {
                    reasoning_config: Some(Some(ReasoningConfig::Disabled)),
                    temperature: Some(Some(Temperature::try_new(0.5).unwrap())),
                    ..InferencePatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let evs_set = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionConfigChanged { .. })
    })
    .await;
    let set_changes = evs_set
        .iter()
        .find_map(|e| match &e.event {
            Event::SessionConfigChanged { changes, .. } => Some(changes),
            _ => None,
        })
        .unwrap();
    let rc_set = set_changes
        .iter()
        .find(|c| c.key.as_ref() == "reasoning_config")
        .unwrap();
    assert_eq!(
        rc_set.previous, None,
        "Option::None must map to ConfigChange.previous = None (never Some(\"None\") or Some(Null))"
    );
    assert_eq!(rc_set.current, Some(Value::String("Disabled".to_owned())));
    let temp_set = set_changes
        .iter()
        .find(|c| c.key.as_ref() == "temperature")
        .unwrap();
    assert_eq!(temp_set.previous, None);
    assert!(temp_set.current.is_some());

    assert_eq!(
        handle
            .control
            .update_inference(
                ConfigSource::RuntimeOverride,
                InferencePatch {
                    reasoning_config: Some(None),
                    temperature: Some(None),
                    ..InferencePatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let evs_clr = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionConfigChanged { .. })
    })
    .await;
    let clr_changes = evs_clr
        .iter()
        .find_map(|e| match &e.event {
            Event::SessionConfigChanged { changes, .. } => Some(changes),
            _ => None,
        })
        .unwrap();
    let rc_clr = clr_changes
        .iter()
        .find(|c| c.key.as_ref() == "reasoning_config")
        .unwrap();
    assert_eq!(rc_clr.previous, Some(Value::String("Disabled".to_owned())));
    assert_eq!(rc_clr.current, None);
    let temp_clr = clr_changes
        .iter()
        .find(|c| c.key.as_ref() == "temperature")
        .unwrap();
    assert!(temp_clr.previous.is_some());
    assert_eq!(temp_clr.current, None);

    handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
}

// ============================================================================
// INV-11 (CE-6 回归): Preempt 非粘滞 + 取消 ManualCompaction + 无 event_tx 仍生效
// ============================================================================

#[tokio::test]
async fn inv11_ce6_preempt_non_sticky_cancels_manual_compaction_and_works_without_event_tx() {
    let tmp = target_temp_dir();

    // A. Preempt 不存在的 PromptId 不得粘滞影响后续 Run；Busy ManualCompaction 收到 Preempt 应取消压缩并优先执行目标
    let paths_a = paths_in(&tmp, "preempt-compact");
    seed_history_on_disk(&paths_a, created_identity(&tmp), 3);

    let compact_entered = Arc::new(Notify::new());
    let compact_cancelled = Arc::new(Notify::new());
    let (sampler_a, _, _, _ta) = spawn_sampler(vec![
        // Run 1 (missing preempt fallback)
        ScriptedReply::Immediate {
            text: "r1".to_owned(),
            usage: usage(10, 5),
        },
        // Manual compaction waits for cancel
        ScriptedReply::WaitForCancel {
            entered: Arc::clone(&compact_entered),
            cancelled: Arc::clone(&compact_cancelled),
        },
        // After compaction cancelled, p_urgent then p_normal
        ScriptedReply::Immediate {
            text: "for-urgent".to_owned(),
            usage: usage(10, 5),
        },
        ScriptedReply::Immediate {
            text: "for-normal".to_owned(),
            usage: usage(10, 5),
        },
    ]);
    let (ev_tx, mut ev_rx) = mpsc::channel(128);
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 64 },
        ..V1Config::default()
    };
    let handle_a = Session::resume(
        paths_a,
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler_a,
            HookChain::new(),
            PermissionConfig::default(),
            v1_cfg,
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // 1. Preempt 一个不存在的 ID，随后正常推 p1 跑完
    assert_eq!(
        handle_a.control.preempt(PromptId::now_v7()).await.unwrap(),
        ControlDisposition::Applied
    );
    handle_a
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "normal-1"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    wait_until_idle(&handle_a.control).await;

    // 2. 启动 ManualCompaction 进入 Busy，期间推 p_normal、p_urgent 并 Preempt(p_urgent)
    assert_eq!(
        handle_a.control.force_compact(None).await.unwrap(),
        ControlDisposition::Applied
    );
    timeout(TEST_TIMEOUT, compact_entered.notified())
        .await
        .unwrap();

    let p_normal = PromptId::now_v7();
    let p_urgent = PromptId::now_v7();
    handle_a
        .mail
        .push(
            user_prompt(p_normal, Delivery::FollowUp, "NORMAL_AFTER_COMPACT"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    handle_a
        .mail
        .push(
            user_prompt(p_urgent, Delivery::FollowUp, "URGENT_PREEMPT"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    assert_eq!(
        handle_a.control.preempt(p_urgent).await.unwrap(),
        ControlDisposition::Deferred
    );
    timeout(TEST_TIMEOUT, compact_cancelled.notified())
        .await
        .unwrap();

    let mut evs = wait_event(&mut ev_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    wait_until_idle(&handle_a.control).await;
    while let Ok(ev) = ev_rx.try_recv() {
        evs.push(ev);
    }
    assert!(
        evs.iter()
            .any(|e| matches!(e.event, Event::CompactionCancelled { .. })),
        "Preempt during ManualCompaction must cancel compaction"
    );
    let added: Vec<PromptId> = evs
        .iter()
        .filter_map(|e| match e.event {
            Event::PromptAdded { prompt_id, .. } => Some(prompt_id),
            _ => None,
        })
        .collect();
    let pos_u = added
        .iter()
        .position(|id| *id == p_urgent)
        .expect("p_urgent added");
    let pos_n = added
        .iter()
        .position(|id| *id == p_normal)
        .expect("p_normal added");
    assert!(pos_u < pos_n, "p_urgent must precede p_normal");
    handle_a
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();

    // B. event_tx: None 下 Preempt 依然优先消费 p_b 且正常清理
    let entered_b = Arc::new(Notify::new());
    let gate_b = Arc::new(Notify::new());
    let (sampler_b, _, mut cap_b, _tb) = spawn_sampler(vec![
        ScriptedReply::Gated {
            entered: Arc::clone(&entered_b),
            gate: Arc::clone(&gate_b),
            text: "initial".to_owned(),
            usage: usage(10, 5),
        },
        ScriptedReply::Immediate {
            text: "second".to_owned(),
            usage: usage(10, 5),
        },
        ScriptedReply::Immediate {
            text: "third".to_owned(),
            usage: usage(10, 5),
        },
    ]);
    let handle_b = Session::create(
        created_identity(&tmp),
        paths_in(&tmp, "preempt-no-event-tx"),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler_b,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    handle_b
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "INIT_NONE"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, entered_b.notified()).await.unwrap();
    let _ = cap_b.recv().await.unwrap();

    let pa = PromptId::now_v7();
    let pb = PromptId::now_v7();
    handle_b
        .mail
        .push(
            user_prompt(pa, Delivery::FollowUp, "PA_SECOND"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    handle_b
        .mail
        .push(
            user_prompt(pb, Delivery::FollowUp, "PB_FIRST"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    assert_eq!(
        handle_b.control.preempt(pb).await.unwrap(),
        ControlDisposition::Forwarded
    );
    let next_req = timeout(TEST_TIMEOUT, cap_b.recv())
        .await
        .unwrap()
        .unwrap()
        .to_string();
    assert!(
        next_req.contains("PB_FIRST") && !next_req.contains("PA_SECOND"),
        "even with event_tx: None, preempted PB_FIRST must run before PA_SECOND"
    );
    handle_b
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
}

// ============================================================================
// INV-12 (CE-7 回归): HookFatal 全点一致 Fail-Closed + HookChain 失败隔离 + ManagedPolicy 不可拦截
// ============================================================================

struct ScriptedPointHook {
    turn_start_err: Option<bool>, // Some(true) = Fatal, Some(false) = Recoverable once
    fired: AtomicBool,
    block_config: bool,
    fatal_config: bool,
    reject_tools: bool,
    fatal_tools: bool,
    fatal_pre_compact: bool,
    fatal_session_end: bool,
}

impl Default for ScriptedPointHook {
    fn default() -> Self {
        Self {
            turn_start_err: None,
            fired: AtomicBool::new(false),
            block_config: false,
            fatal_config: false,
            reject_tools: false,
            fatal_tools: false,
            fatal_pre_compact: false,
            fatal_session_end: false,
        }
    }
}

impl AgentLoopHook for ScriptedPointHook {
    fn name(&self) -> &str {
        "scripted_point_hook"
    }

    fn on_turn_start<'a>(
        &'a mut self,
        _ctx: TurnStartContext<'a>,
    ) -> HookFuture<'a, TurnStartHookOutcome> {
        match self.turn_start_err {
            Some(true) => HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal turn_start"),
            }),
            Some(false) if !self.fired.swap(true, Ordering::SeqCst) => {
                HookFuture::err(HookError::ExecutionFailed {
                    detail: Arc::from("recoverable turn_start"),
                })
            }
            _ => HookFuture::ok(TurnStartHookOutcome::default()),
        }
    }

    fn on_config_change<'a>(
        &'a mut self,
        _ctx: ConfigChangeContext<'a>,
    ) -> HookFuture<'a, ConfigChangeHookOutcome> {
        if self.fatal_config {
            return HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal config_change"),
            });
        }
        if self.block_config {
            return HookFuture::ok(ConfigChangeHookOutcome {
                action: ConfigChangeAction::Block {
                    reason: Arc::from("blocked by hook"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ConfigChangeHookOutcome::default())
    }

    fn on_tools_update<'a>(
        &'a mut self,
        _ctx: ToolsUpdateContext<'a>,
    ) -> HookFuture<'a, ToolsUpdateHookOutcome> {
        if self.fatal_tools {
            return HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal tools_update"),
            });
        }
        if self.reject_tools {
            return HookFuture::ok(ToolsUpdateHookOutcome {
                action: ToolsUpdateAction::Reject {
                    reason: Arc::from("rejected tools"),
                },
                system_message: None,
            });
        }
        HookFuture::ok(ToolsUpdateHookOutcome::default())
    }

    fn before_compact<'a>(
        &'a mut self,
        _ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        if self.fatal_pre_compact {
            return HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal pre_compact"),
            });
        }
        HookFuture::ok(PreCompactHookOutcome::default())
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        if self.fatal_session_end {
            return HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal session_end"),
            });
        }
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

#[tokio::test]
async fn inv12_ce7_uniform_hook_fatal_failure_isolation_and_managed_policy() {
    let tmp = target_temp_dir();

    // A. AgentLoop 非致命 Hook 失败在 restore_idle 立即发出，绝不泄漏到后续 ConfigChange / SessionEnd
    {
        let (sampler, _, _, _t) = spawn_sampler(vec![ScriptedReply::Immediate {
            text: "ok".to_owned(),
            usage: usage(10, 5),
        }]);
        let (ev_tx, mut ev_rx) = mpsc::channel(128);
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                turn_start_err: Some(false),
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fail-isolation"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "hi"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let evs = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::HookFailed {
                    hook_point: HookPoint::TurnStart,
                    ..
                }
            )
        })
        .await;
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e.event, Event::HookFailed { .. }))
                .count(),
            1
        );
        wait_until_idle(&handle.control).await;

        // 触发 ConfigChange 与 SessionEnd：严禁再出现任何残留的 TurnStart HookFailed
        assert_eq!(
            handle
                .control
                .update_inference(
                    ConfigSource::RuntimeOverride,
                    InferencePatch {
                        temperature: Some(Some(Temperature::try_new(0.3).unwrap())),
                        ..InferencePatch::default()
                    },
                )
                .await
                .unwrap(),
            ControlDisposition::Applied
        );
        handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
        let mut tail = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            tail.push(ev);
        }
        assert!(
            !tail
                .iter()
                .any(|e| matches!(e.event, Event::HookFailed { .. })),
            "stale AgentLoop hook failures must not leak into subsequent ConfigChange/SessionEnd"
        );
    }

    // B. AgentLoop 内 Fatal Hook 必须 Fail-Closed 终止会话（SessionLoopError::HookFatal）
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                turn_start_err: Some(true),
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fatal-turn"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "boom"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, SessionLoopError::HookFatal(_)));
    }

    // C. on_config_change Fatal / on_tools_update Fatal / before_compact Fatal / on_session_end Fatal
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                fatal_config: true,
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fatal-cfg"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let ctrl_err = handle
            .control
            .update_inference(
                ConfigSource::RuntimeOverride,
                InferencePatch {
                    temperature: Some(Some(Temperature::try_new(0.5).unwrap())),
                    ..InferencePatch::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, SessionControlError::Closed));
        assert!(matches!(
            timeout(TEST_TIMEOUT, handle.join()).await.unwrap(),
            Err(SessionLoopError::HookFatal(_))
        ));
    }
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                fatal_tools: true,
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fatal-tools"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let ctrl_err = handle
            .control
            .swap_tool_registry(simple_registry("t2", "ok"), Vec::new(), Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, SessionControlError::Closed));
        assert!(matches!(
            timeout(TEST_TIMEOUT, handle.join()).await.unwrap(),
            Err(SessionLoopError::HookFatal(_))
        ));
    }
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                fatal_pre_compact: true,
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fatal-compact"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            handle.control.force_compact(None).await.unwrap(),
            ControlDisposition::Applied
        );
        assert!(matches!(
            timeout(TEST_TIMEOUT, handle.join()).await.unwrap(),
            Err(SessionLoopError::HookFatal(_))
        ));
    }
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                fatal_session_end: true,
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "hook-fatal-end"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(
            handle.close(SessionCloseReason::UserClosed, None).await,
            Err(SessionLoopError::HookFatal(_))
        ));
    }

    // D. ManagedPolicy 不可被 Hook 拦截，UserSettings 被拦截返回 NoOp；ToolsUpdate Reject 返回 NoOp
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedPointHook {
                block_config: true,
                reject_tools: true,
                ..ScriptedPointHook::default()
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "managed-policy"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(e, Event::SessionInitialized { .. })
        })
        .await;

        assert_eq!(
            handle
                .control
                .update_inference(
                    ConfigSource::UserSettings,
                    InferencePatch {
                        temperature: Some(Some(Temperature::try_new(0.7).unwrap())),
                        ..InferencePatch::default()
                    },
                )
                .await
                .unwrap(),
            ControlDisposition::NoOp
        );
        assert_eq!(
            handle
                .control
                .swap_tool_registry(simple_registry("t2", "ok"), Vec::new(), Vec::new())
                .await
                .unwrap(),
            ControlDisposition::NoOp
        );
        assert_eq!(
            handle
                .control
                .update_inference(
                    ConfigSource::ManagedPolicy,
                    InferencePatch {
                        temperature: Some(Some(Temperature::try_new(0.7).unwrap())),
                        ..InferencePatch::default()
                    },
                )
                .await
                .unwrap(),
            ControlDisposition::Applied
        );
        let evs = wait_event(&mut ev_rx, |e| {
            matches!(e, Event::SessionConfigChanged { .. })
        })
        .await;
        assert!(
            !evs.iter()
                .any(|e| matches!(e.event, Event::DynamicToolsActivated { .. }))
        );
        handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
    }
}

// ============================================================================
// INV-13 (CE-8 回归): 空白 Prompt 在 Mail 与 on_session_start 全部入口均被拦截/忽略
// ============================================================================

struct BlankStartHook;

impl AgentLoopHook for BlankStartHook {
    fn name(&self) -> &str {
        "blank_start_hook"
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        HookFuture::ok(SessionStartHookOutcome {
            action: SessionStartAction::Proceed,
            additional_context: smallvec![HookContextInjection {
                content: vec![PromptContent::text("   \t\n  ")],
                reason: SyntheticReason::SystemReminder,
                tag: None,
                dedup_key: None,
            }],
            initial_prompt: Some(user_prompt(
                PromptId::now_v7(),
                Delivery::Steering,
                "  \n\t ",
            )),
            system_message: None,
        })
    }
}

#[tokio::test]
async fn inv13_ce8_blank_prompts_blocked_at_mail_and_session_start() {
    let tmp = target_temp_dir();
    let paths = paths_in(&tmp, "blank-guard");
    let (sampler, calls, _, _t) = spawn_sampler(Vec::new());
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let mut hooks = HookChain::new();
    hooks.try_push(Box::new(BlankStartHook)).unwrap();

    let handle = Session::create(
        created_identity(&tmp),
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            simple_registry("t", "ok"),
            sampler,
            hooks,
            PermissionConfig::default(),
            V1Config::default(),
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let _ = wait_event(&mut ev_rx, |e| {
        matches!(e, Event::SessionInitialized { .. })
    })
    .await;
    wait_until_idle(&handle.control).await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "whitespace-only initial_prompt from on_session_start must NOT trigger a model turn"
    );

    // Mail push & replace 对空/空白内容均返回 EmptyContent
    for bad in [
        Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::User,
            delivery: Delivery::Steering,
            created_at: Timestamp::new(1),
            trust: TrustLevel::Human,
            content: Vec::new(),
        },
        user_prompt(PromptId::now_v7(), Delivery::Steering, " \t\n "),
    ] {
        assert_eq!(
            handle
                .mail
                .push(bad.clone(), FollowUpMode::Single)
                .await
                .unwrap_err(),
            SessionMailError::EmptyContent
        );
        assert_eq!(
            handle
                .mail
                .replace(bad, FollowUpMode::Single)
                .await
                .unwrap_err(),
            SessionMailError::EmptyContent
        );
    }

    handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    let (_, disk_ctx) = load_session(&paths).await.unwrap();
    assert!(disk_ctx.is_empty());
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(!matches!(ev.event, Event::PromptInjected { .. }));
    }
}

// ============================================================================
// INV-14: 最小观测通道容量(=1)下接收端关闭无死锁 + 瞬态事件丢弃不阻断权威事件
// ============================================================================

#[tokio::test]
async fn inv14_deadlock_freedom_min_observation_capacity_and_transient_drop() {
    let tmp = target_temp_dir();

    // A. observation = 1, event_tx = 1，流式途中丢弃 ev_rx 必须无死锁返回 EventChannelClosed
    {
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let (sampler, _, _, _t) = spawn_sampler(vec![ScriptedReply::StreamingThenComplete {
            deltas: 40,
            entered: Arc::clone(&entered),
            gate: Some(Arc::clone(&gate)),
            text: "done".to_owned(),
            usage: usage(20, 10),
        }]);
        let (ev_tx, mut ev_rx) = mpsc::channel(1);
        let mut cfg = test_config("exec", "model-v1");
        cfg.capacities = capacities(1);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "min-obs-drop"),
            cfg,
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(e, Event::SessionInitialized { .. })
        })
        .await;

        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "stream"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        // 放行前先确保 AgentLoopStarted 排空后进入采样器
        let bg_drain = tokio::spawn(async move {
            let mut rx = ev_rx;
            while let Some(ev) = rx.recv().await {
                if matches!(ev.event, Event::TurnStarted { .. }) {
                    break;
                }
            }
            drop(rx);
        });
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();
        timeout(TEST_TIMEOUT, bg_drain).await.unwrap().unwrap();
        gate.notify_one();

        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .expect("session_loop must not deadlock when event_tx closes under obs_cap=1")
            .unwrap_err();
        assert!(matches!(err, SessionLoopError::EventChannelClosed));
    }

    // B. 瞬态流式增量在 event_tx 满时通过 try_send 丢弃，而权威事件（AgentLoopFinished）经背压 100% 必达
    {
        let entered = Arc::new(Notify::new());
        let (sampler, _, _, _t) = spawn_sampler(vec![ScriptedReply::StreamingThenComplete {
            deltas: 64,
            entered: Arc::clone(&entered),
            gate: None,
            text: "stream-ok".to_owned(),
            usage: usage(20, 10),
        }]);
        let (ev_tx, mut ev_rx) = mpsc::channel(2);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "transient-backpressure"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "stream64"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let evs = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Completed,
                    ..
                }
            )
        })
        .await;
        assert!(
            evs.iter()
                .any(|e| matches!(e.event, Event::TurnFinished { .. })),
            "persistable TurnFinished must never be dropped"
        );
        handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
    }
}

// ============================================================================
// INV-15: ActiveRun Panic 恢复（ActiveTaskLost）+ PostCompact 写盘失败 Fail-Closed
// ============================================================================

struct SabotageOnPreCompactHook {
    target_context: PathBuf,
}

impl AgentLoopHook for SabotageOnPreCompactHook {
    fn name(&self) -> &str {
        "sabotage_pre_compact"
    }

    fn before_compact<'a>(
        &'a mut self,
        _ctx: PreCompactContext<'a>,
    ) -> HookFuture<'a, PreCompactHookOutcome> {
        if self.target_context.exists() {
            let _ = fs::remove_file(&self.target_context);
        }
        let _ = fs::create_dir_all(&self.target_context);
        let _ = fs::write(self.target_context.join("blocker"), b"x");
        HookFuture::ok(PreCompactHookOutcome::default())
    }
}

#[tokio::test]
async fn inv15_active_task_lost_panic_recovery_and_post_compact_storage_fail_closed() {
    let tmp = target_temp_dir();

    // A. ActiveRun panic -> ActiveTaskLost + SessionClosed(FatalError)
    {
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let mut rt = make_runtime(
            simple_registry("t", "ok"),
            sampler,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            Some(ev_tx),
        );
        rt.reconstruction_provider = Some(Arc::new(|_| panic!("injected worker panic")));
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "worker-panic"),
            test_config("exec", "model-v1"),
            rt,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            handle.control.force_compact(None).await.unwrap(),
            ControlDisposition::Applied
        );
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, SessionLoopError::ActiveTaskLost(_)));
        let evs = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::SessionClosed {
                    reason: SessionCloseReason::FatalError,
                    ..
                }
            )
        })
        .await;
        assert!(evs.iter().any(|e| matches!(
            e.event,
            Event::SessionClosed {
                reason: SessionCloseReason::FatalError,
                ..
            }
        )));
    }

    // B. AgentLoop 内触发自动压缩并在 after_compact 落盘失败 -> 必须返回纯粹 Storage（而非 HookFatal），且中止后续采样
    {
        let paths = paths_in(&tmp, "post-compact-fail-closed");
        seed_history_on_disk(&paths, created_identity(&tmp), 4);
        let summary = format!(
            "<summary>{}</summary>",
            "Summary produced right before sabotaged post-compact write. ".repeat(4)
        );
        let (sampler, calls, _, _t) = spawn_sampler(vec![
            // 自动压缩摘要采样
            ScriptedReply::Immediate {
                text: summary,
                usage: usage(40, 15),
            },
            // 若未 Fail-Closed 则会被错误调用的主采样
            ScriptedReply::Immediate {
                text: "MUST_NOT_RUN".to_owned(),
                usage: usage(10, 5),
            },
        ]);
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(SabotageOnPreCompactHook {
                target_context: paths.context.as_path().to_path_buf(),
            }))
            .unwrap();
        // 设置极小窗口迫使 Turn 0 Step 1 立刻触发阈值自动压缩
        let mut cfg = test_config("exec", "model-v1");
        cfg.active_model = test_active_model("model-v1", 5_000);
        cfg.active_model.window_spec.max_output_tokens = MaxOutputTokens::try_new(512).unwrap();
        let v1_cfg = V1Config {
            tail_retention: TailRetention::RecentTurns { max_tokens: 64 },
            trigger_percent: 5,
            output_reserve_cap: 512,
            safety_buffer_tokens: 64,
            ..V1Config::default()
        };
        let handle = Session::resume(
            paths,
            cfg,
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                v1_cfg,
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "trigger auto compact"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err, SessionLoopError::Storage(_)),
            "SessionPersistHook::after_compact write failure must report Storage (not HookFatal), got: {err:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "after_compact persistence failure must abort before primary model sampling"
        );
    }
}

// ============================================================================
// INV-16: Busy FIFO 顺序与快照隔离 + resolve_deferred 全错误边界与写失败保真
// ============================================================================

#[tokio::test]
async fn inv16_busy_fifo_snapshot_isolation_and_resolve_deferred_boundaries() {
    let tmp = target_temp_dir();

    // A. Busy 期间 SwitchModel("model-v2") -> UpdateInference(temp=0.42) 必须保持 FIFO 且隔离 Run 1 快照
    {
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let (sampler, _, mut cap, _t) = spawn_sampler(vec![
            ScriptedReply::Gated {
                entered: Arc::clone(&entered),
                gate: Arc::clone(&gate),
                text: "run1".to_owned(),
                usage: usage(20, 5),
            },
            ScriptedReply::Immediate {
                text: "run2".to_owned(),
                usage: usage(20, 5),
            },
        ]);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "busy-fifo"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "r1"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();

        // Busy 时发送 SwitchModel -> UpdateInference，同时检查 resolve_deferred 返回 DeferredBusy
        assert_eq!(
            handle
                .control
                .switch_model(
                    ConfigSource::RuntimeOverride,
                    test_active_model("model-v2", 128_000),
                )
                .await
                .unwrap(),
            ControlDisposition::Deferred
        );
        assert_eq!(
            handle
                .control
                .update_inference(
                    ConfigSource::RuntimeOverride,
                    InferencePatch {
                        max_output_tokens: Some(MaxOutputTokens::try_new(2048).unwrap()),
                        user_id: Some(Some(Arc::from("fifo-user-42"))),
                        ..InferencePatch::default()
                    },
                )
                .await
                .unwrap(),
            ControlDisposition::Deferred
        );
        assert!(matches!(
            handle
                .control
                .resolve_deferred(ToolResultItem::ok_text(
                    ToolCallId::try_new(Arc::from("x")).unwrap(),
                    "v",
                ))
                .await,
            Err(SessionControlError::DeferredBusy)
        ));

        gate.notify_one();
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Completed,
                    ..
                }
            )
        })
        .await;
        wait_until_idle(&handle.control).await;

        // Idle 无挂起单时 resolve_deferred 返回 NoDeferredCall
        assert!(matches!(
            handle
                .control
                .resolve_deferred(ToolResultItem::ok_text(
                    ToolCallId::try_new(Arc::from("x")).unwrap(),
                    "v",
                ))
                .await,
            Err(SessionControlError::NoDeferredCall)
        ));

        // 发起 Run 2，验证 Run 1 用 model-v1，Run 2 用 model-v2 且叠加了 temperature=0.42
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "r2"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Completed,
                    ..
                }
            )
        })
        .await;

        let req1 = cap.recv().await.unwrap();
        let req2 = cap.recv().await.unwrap();
        assert_eq!(req1["model"], json!("model-v1"));
        assert_eq!(req1["max_tokens"], json!(4096));
        assert!(req1.get("metadata").is_none());
        assert_eq!(req2["model"], json!("model-v2"));
        assert_eq!(
            req2["max_tokens"],
            json!(2048),
            "FIFO order must apply UpdateInference(max_output_tokens=2048) ON TOP of SwitchModel(model-v2, 4096)"
        );
        assert_eq!(
            req2["metadata"]["user_id"],
            json!("fifo-user-42"),
            "FIFO order must apply UpdateInference(user_id) ON TOP of SwitchModel(model-v2)"
        );

        handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
    }

    // B. DeferredPlaceholderNotFound + resolve_deferred 写盘失败保持磁盘挂起单完整
    {
        let paths = paths_in(&tmp, "deferred-missing-placeholder");
        let mut meta = SessionMeta::new(created_identity(&tmp));
        meta.deferred_call = Some(DeferredRecord {
            turn: TurnIndex::new(0),
            ordinal: 0,
            tool_call: ToolUse::new(
                ToolCallId::try_new(Arc::from("call_ghost")).unwrap(),
                ToolName::try_new(Arc::from("ext")).unwrap(),
                ToolInput::new(json!({})),
            ),
            placeholder: ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::from("call_ghost")).unwrap(),
                "placeholder",
            ),
        });
        // 空 context（缺少 placeholder）
        save_session_atomic(&paths, &meta, &Context::new())
            .await
            .unwrap();

        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let handle = Session::resume(
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let err = handle
            .control
            .resolve_deferred(ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::from("call_ghost")).unwrap(),
                "done",
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SessionControlError::DeferredPlaceholderNotFound { .. }
        ));
        handle
            .evict(aelita_events::SessionEvictReason::IdleTimeout)
            .await
            .unwrap();
        assert!(load_meta(&paths).await.unwrap().deferred_call.is_some());
    }
    {
        let paths = paths_in(&tmp, "deferred-storage-fail");
        let mut meta = SessionMeta::new(created_identity(&tmp));
        meta.deferred_call = Some(DeferredRecord {
            turn: TurnIndex::new(0),
            ordinal: 0,
            tool_call: ToolUse::new(
                ToolCallId::try_new(Arc::from("call_persist_fail")).unwrap(),
                ToolName::try_new(Arc::from("ext")).unwrap(),
                ToolInput::new(json!({})),
            ),
            placeholder: ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::from("call_persist_fail")).unwrap(),
                "placeholder",
            ),
        });
        let mut ctx = Context::new();
        ctx.push(user_item("u"));
        ctx.push(assistant_tool_use("call_persist_fail", "ext"));
        ctx.push(tool_result("call_persist_fail", "placeholder"));
        save_session_atomic(&paths, &meta, &ctx).await.unwrap();

        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let handle = Session::resume(
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 破坏 context.json 使 resolve_deferred 落盘失败
        fs::remove_file(paths.context.as_path()).unwrap();
        fs::create_dir_all(paths.context.as_path()).unwrap();
        fs::write(paths.context.as_path().join("blocker"), b"x").unwrap();

        let ctrl_err = handle
            .control
            .resolve_deferred(ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::from("call_persist_fail")).unwrap(),
                "real-output",
            ))
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, SessionControlError::Closed));
        assert!(matches!(
            timeout(TEST_TIMEOUT, handle.join()).await.unwrap(),
            Err(SessionLoopError::Storage(_))
        ));
        // 磁盘 meta.json 仍完整保留未决的 deferred_call（原子保护）
        assert!(load_meta(&paths).await.unwrap().deferred_call.is_some());
    }
}

// ============================================================================
// INV-17: 外部 close_token 取消（Idle & Busy）与退出后句柄 Closed 契约
// ============================================================================

struct EndCounterHook(Arc<AtomicUsize>);

impl AgentLoopHook for EndCounterHook {
    fn name(&self) -> &str {
        "end_counter"
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        self.0.fetch_add(1, Ordering::SeqCst);
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

#[tokio::test]
async fn inv17_external_close_token_idle_and_busy_and_closed_handles() {
    let tmp = target_temp_dir();

    // A. Idle 时外部取消 close_token
    {
        let token = CancellationToken::new();
        let end_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(EndCounterHook(Arc::clone(&end_calls))))
            .unwrap();
        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "token-idle"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                Some(ev_tx),
            ),
            token.clone(),
        )
        .await
        .unwrap();
        let mail = handle.mail.clone();
        let ctrl = handle.control.clone();
        let _ = wait_event(&mut ev_rx, |e| {
            matches!(e, Event::SessionInitialized { .. })
        })
        .await;

        token.cancel();
        let exit = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            exit.reason,
            SessionExitReason::Closed {
                reason: SessionCloseReason::HostShutdown,
                message: None,
            }
        );
        assert_eq!(end_calls.load(Ordering::SeqCst), 1);

        // 退出后克隆的 MailHandle 与 ControlHandle 均必须返回 Closed
        assert_eq!(
            mail.push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "late"),
                FollowUpMode::Single,
            )
            .await
            .unwrap_err(),
            SessionMailError::Closed
        );
        assert!(matches!(
            ctrl.switch_mode(ModeName::try_new(Arc::from("plan")).unwrap(), None)
                .await,
            Err(SessionControlError::Closed)
        ));
    }

    // B. Busy 时外部取消 close_token：取消在途 Run、调一次 on_session_end、正常返回 HostShutdown
    {
        let token = CancellationToken::new();
        let entered = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let end_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(EndCounterHook(Arc::clone(&end_calls))))
            .unwrap();
        let (sampler, _, _, _t) = spawn_sampler(vec![ScriptedReply::WaitForCancel {
            entered: Arc::clone(&entered),
            cancelled: Arc::clone(&cancelled),
        }]);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "token-busy"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                hooks,
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            token.clone(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "hang"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();

        token.cancel();
        timeout(TEST_TIMEOUT, cancelled.notified()).await.unwrap();
        let exit = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            exit.reason,
            SessionExitReason::Closed {
                reason: SessionCloseReason::HostShutdown,
                message: None,
            }
        );
        assert_eq!(end_calls.load(Ordering::SeqCst), 1);
    }
}

// ============================================================================
// INV-18: 并发 Session::create 内核原子防覆写 + DeferredRecord 一致性校验
// ============================================================================

#[tokio::test]
async fn inv18_concurrent_create_atomic_exclusivity_and_deferred_record_validation() {
    let tmp = target_temp_dir();

    // A. 8 个并发 Session::create 竞争同一 SessionPaths：必须且仅有 1 个成功，其余 7 个 AlreadyExists，无 .tmp 残留
    {
        let shared = paths_in(&tmp, "concurrent-create-race");
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let p = shared.clone();
            let id = created_identity(&tmp);
            let sid = id.id;
            let cfg = test_config("exec", "model-v1");
            let (sampler, _, _, _t) = spawn_sampler(Vec::new());
            let rt = make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            );
            tasks.push(tokio::spawn(async move {
                let res = Session::create(id, p, cfg, rt, CancellationToken::new()).await;
                (sid, res)
            }));
        }
        let mut winners = Vec::new();
        let mut exists_errs = 0_usize;
        for h in tasks {
            let (sid, res) = timeout(TEST_TIMEOUT, h).await.unwrap().unwrap();
            match res {
                Ok(handle) => winners.push((sid, handle)),
                Err(SessionError::Storage(SessionStorageError::AlreadyExists { .. })) => {
                    exists_errs += 1;
                }
                Err(other) => panic!("unexpected concurrent create error: {other:?}"),
            }
        }
        assert_eq!(
            winners.len(),
            1,
            "exactly one concurrent Session::create must win"
        );
        assert_eq!(exists_errs, 7);
        let (winner_id, winner_handle) = winners.pop().unwrap();
        let (disk_meta, _) = load_session(&shared).await.unwrap();
        assert_eq!(disk_meta.identity.id, winner_id);
        for entry in fs::read_dir(shared.dir.as_path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".tmp"), "orphan temp file left behind: {name}");
        }
        winner_handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
    }

    // B. DeferredRecord.tool_call.id != placeholder.tool_call_id 必须在 resume 校验期拒绝
    {
        let bad_paths = paths_in(&tmp, "mismatched-deferred-record");
        let mut meta = SessionMeta::new(created_identity(&tmp));
        meta.deferred_call = Some(DeferredRecord {
            turn: TurnIndex::new(0),
            ordinal: 0,
            tool_call: ToolUse::new(
                ToolCallId::try_new(Arc::from("call_a")).unwrap(),
                ToolName::try_new(Arc::from("ext")).unwrap(),
                ToolInput::new(json!({})),
            ),
            placeholder: ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::from("call_b")).unwrap(),
                "mismatch",
            ),
        });
        save_session_atomic(&bad_paths, &meta, &Context::new())
            .await
            .unwrap();

        let (sampler, _, _, _t) = spawn_sampler(Vec::new());
        let err = Session::resume(
            bad_paths,
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SessionError::InvalidDeferredRecord { .. }));
    }
}

// ============================================================================
// INV-19: AgentLoop 致命错误 Fail-Closed 传播 + Busy Fork 停机回收无孤儿任务
// ============================================================================

#[tokio::test]
async fn inv19_fatal_agent_loop_error_propagates_and_busy_fork_joins_before_close() {
    let tmp = target_temp_dir();

    // A. Sampler 通道关闭触发 LoopError::SamplerUnavailable（is_fatal = true）必须 Fail-Closed 终止会话
    {
        let (closed_tx, closed_rx) = mpsc::channel::<SamplerCommand>(4);
        drop(closed_rx);
        let dead_sampler = SamplerMailAddr::from_sender(closed_tx);
        let handle = Session::create(
            created_identity(&tmp),
            paths_in(&tmp, "fatal-sampler-unavailable"),
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("t", "ok"),
                dead_sampler,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "call dead sampler"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(err, SessionLoopError::AgentLoop(_)),
            "fatal LoopError::SamplerUnavailable must terminate SessionLoop with AgentLoop, got: {err:?}"
        );
    }

    // B. Busy Fork 发出后立刻 close()：session_loop 必须等在途 Fork 完成再退出，目标盘数据完整可读
    {
        let parent_paths = paths_in(&tmp, "fork-drain-parent");
        let fork_target = paths_in(&tmp, "fork-drain-child");
        let turn1_entered = Arc::new(Notify::new());
        let turn1_cancelled = Arc::new(Notify::new());
        let (sampler, _, _, _t) = spawn_sampler(vec![
            ScriptedReply::ToolUse {
                call_id: "c_commit",
                tool_name: "read_note",
                usage: usage(20, 5),
            },
            ScriptedReply::WaitForCancel {
                entered: Arc::clone(&turn1_entered),
                cancelled: Arc::clone(&turn1_cancelled),
            },
        ]);
        let handle = Session::create(
            created_identity(&tmp),
            parent_paths,
            test_config("exec", "model-v1"),
            make_runtime(
                simple_registry("read_note", "FORK_DRAIN_FACT"),
                sampler,
                HookChain::new(),
                PermissionConfig {
                    initial_mode: PermissionMode::Bypass,
                    ..PermissionConfig::default()
                },
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, "go"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, turn1_entered.notified())
            .await
            .unwrap();

        let fork_ctrl = handle.control.clone();
        let fork_target_clone = fork_target.clone();
        let fork_id = SessionId::now_v7();
        let fork_task = tokio::spawn(async move {
            fork_ctrl
                .fork(ForkRequest {
                    new_id: fork_id,
                    name: Some(Arc::from("drain-branch")),
                    target_paths: fork_target_clone,
                    range: ForkRange::Full,
                })
                .await
        });
        yield_now().await;
        let exit = timeout(
            TEST_TIMEOUT,
            handle.close(SessionCloseReason::UserClosed, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(exit.reason, SessionExitReason::Closed { .. }));

        match timeout(TEST_TIMEOUT, fork_task).await.unwrap().unwrap() {
            Ok(out_paths) => {
                assert_eq!(out_paths, fork_target);
                let (m, c) = load_session(&fork_target).await.unwrap();
                assert_eq!(m.identity.id, fork_id);
                assert!(
                    c.conversations()
                        .iter()
                        .any(|i| i.text_content().contains("FORK_DRAIN_FACT"))
                );
            }
            Err(SessionControlError::Closed) => {}
            other => panic!("unexpected fork result during close: {other:?}"),
        }
    }
}
