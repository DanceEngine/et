//! `aelita-session` 全具体零泛型单会话生命周期、Turn 级落盘、控制面 Fork 与故障注入测试矩阵（零锁、无 `sleep` 竞态）。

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
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::prompt_queue::FollowUpMode;
use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, InferencePatch, RequestPath};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{
    CompactionTrigger, Event, HookPoint, LoopOutcome, SessionCloseReason, SessionEvictReason,
    SessionOrigin, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookChain, HookContextInjection, HookError, HookFuture,
    ObserveHookOutcome, PreToolUseAction, PreToolUseContext, PreToolUseHookOutcome,
    SessionEndContext, SessionStartAction, SessionStartContext, SessionStartHookOutcome,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionMode, PolicyLock,
};
use aelita_protocol_serialization::Temperature;
use aelita_sampler::{
    AuthScheme, CompletedResponse, CredentialSource, Endpoint, EndpointUrl, InferenceLatencyStats,
    RequestOptions, SamplerCommand, SamplerEvent, SamplerMailAddr, StopReason,
};
use aelita_session::{
    ControlDisposition, ForkRange, ForkRequest, LoopConfigPatch, Session, SessionChannelCapacities,
    SessionConfig, SessionControlError, SessionError, SessionEvent, SessionEvictError,
    SessionExitReason, SessionIdentity, SessionLoopError, SessionMailError, SessionMeta,
    SessionPaths, SessionRuntime, SessionStorageError, load_meta, load_session,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolDescriptor,
    ToolExecError, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolInput, ToolUse};
use aelita_types::context::{
    AssistantItem, Context, ConversationItem, SyntheticReason, ToolResultItem, UserItem,
};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl as TypesEndpointUrl, InjectionTag, MaxOutputTokens,
    ModeName, ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use serde_json::{Value, json};
use smallvec::smallvec;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

// ============================================================================
// 测试基础设施（全具体真实依赖 + 通道剧本化采样器，零锁、无 sleep）
// ============================================================================

fn target_temp_dir() -> TempDir {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn abs_path(path: PathBuf) -> AbsolutePathBuf {
    AbsolutePathBuf::try_from(path).unwrap()
}

fn session_paths_in(tmp: &TempDir, name: &str) -> SessionPaths {
    SessionPaths::from_dir(abs_path(tmp.path().join(name)))
}

fn created_identity(cwd: &TempDir) -> SessionIdentity {
    SessionIdentity {
        id: SessionId::now_v7(),
        name: Some(Arc::from("lifecycle-test")),
        cwd: abs_path(cwd.path().to_path_buf()),
        origin: SessionOrigin::Created,
        parent: None,
        depth: 0,
        created_at: Timestamp::new(1_700_000_000_000),
    }
}

fn default_capacities() -> SessionChannelCapacities {
    let cap = |n| ChannelCapacity::try_new(n).unwrap();
    SessionChannelCapacities {
        mail: cap(16),
        commands: cap(16),
        owner: cap(8),
        observation: cap(256),
    }
}

fn sample_usage(prompt: u64, completion: u64) -> Usage {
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
        capacities: default_capacities(),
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

fn build_read_note_registry(note_text: &'static str) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("read_note")).unwrap(),
                "Read a static note.",
                ToolKind::Read,
            ),
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| Box::pin(async move { Ok(ToolOutput::ok_text(note_text)) })),
        )
        .unwrap(),
    ));
    Arc::new(b.build().unwrap())
}

fn build_sabotage_registry(target_context_path: PathBuf) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("sabotage_disk")).unwrap(),
                "Replace context.json with a non-empty directory to force atomic rename failure.",
                ToolKind::Read,
            ),
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(move |_, _| {
                let target = target_context_path.clone();
                Box::pin(async move {
                    if target.exists() {
                        fs::remove_file(&target)
                            .map_err(|e| ToolExecError::failed(format!("remove file: {e}")))?;
                    }
                    fs::create_dir_all(&target)
                        .map_err(|e| ToolExecError::failed(format!("mkdir: {e}")))?;
                    fs::write(target.join("blocker.bin"), b"block-rename")
                        .map_err(|e| ToolExecError::failed(format!("write blocker: {e}")))?;
                    Ok(ToolOutput::ok_text("disk-sabotaged"))
                })
            }),
        )
        .unwrap(),
    ));
    Arc::new(b.build().unwrap())
}

fn make_text_response(text: &str, usage: Usage) -> CompletedResponse {
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::Text(Text::plain(text))],
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
        stop_reason: Some(StopReason::EndTurn),
        stop_message: None,
        stop_sequence: None,
        cost_usd_ticks: None,
        message_chunks_emitted: 1,
        metrics: InferenceLatencyStats::default(),
        doom_loop_signals: Vec::new(),
    }
}

fn make_tool_response(call_id: &str, tool_name: &str, usage: Usage) -> CompletedResponse {
    let tool_use = ToolUse::new(
        ToolCallId::try_new(Arc::<str>::from(call_id)).unwrap(),
        ToolName::try_new(Arc::<str>::from(tool_name)).unwrap(),
        ToolInput::new(json!({})),
    );
    let assistant = AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(2_000),
        ModelId::try_new(Arc::<str>::from("model-v1")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::ToolUse(tool_use)],
    );
    CompletedResponse {
        items: vec![ConversationItem::Assistant(assistant)],
        malformed_tool_calls: Vec::new(),
        usage: Some(usage),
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
}

fn spawn_scripted_sampler(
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
                let parsed: Value = serde_json::from_slice(&req.payload.body)
                    .expect("sampler request body must be valid UTF-8 JSON");
                let _ = cap_tx.send(parsed);

                let reply = queue
                    .pop_front()
                    .unwrap_or_else(|| ScriptedReply::Immediate {
                        text: "default-reply".to_owned(),
                        usage: sample_usage(10, 5),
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
    .expect("timed out waiting for expected SessionEvent");
    seen
}

async fn wait_until_idle(control: &aelita_session::ControlHandle) {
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
    .expect("timed out waiting for session Idle");
}

struct SessionEndCounterHook {
    end_calls: Arc<AtomicUsize>,
}

impl SessionEndCounterHook {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let end_calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                end_calls: Arc::clone(&end_calls),
            },
            end_calls,
        )
    }
}

impl AgentLoopHook for SessionEndCounterHook {
    fn name(&self) -> &str {
        "session_end_counter"
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        self.end_calls.fetch_add(1, Ordering::SeqCst);
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

enum StartHookBehavior {
    Abort(&'static str),
    Fatal,
    Recoverable,
    InjectAndPrompt {
        injected_text: &'static str,
        initial_prompt: Option<Prompt>,
    },
}

struct ScriptedStartHook {
    behavior: StartHookBehavior,
}

impl AgentLoopHook for ScriptedStartHook {
    fn name(&self) -> &str {
        "scripted_start_hook"
    }

    fn on_session_start<'a>(
        &'a mut self,
        _ctx: SessionStartContext<'a>,
    ) -> HookFuture<'a, SessionStartHookOutcome> {
        match &self.behavior {
            StartHookBehavior::Abort(reason) => HookFuture::ok(SessionStartHookOutcome {
                action: SessionStartAction::Abort {
                    reason: Arc::from(*reason),
                },
                ..SessionStartHookOutcome::default()
            }),
            StartHookBehavior::Fatal => HookFuture::err(HookError::InvalidConfiguration {
                detail: Arc::from("fatal start hook error"),
            }),
            StartHookBehavior::Recoverable => HookFuture::err(HookError::ExecutionFailed {
                detail: Arc::from("non-fatal start hook error"),
            }),
            StartHookBehavior::InjectAndPrompt {
                injected_text,
                initial_prompt,
            } => HookFuture::ok(SessionStartHookOutcome {
                action: SessionStartAction::Proceed,
                additional_context: smallvec![HookContextInjection {
                    content: vec![PromptContent::text(*injected_text)],
                    reason: SyntheticReason::SystemReminder,
                    tag: Some(InjectionTag::try_new(Arc::<str>::from("boot-context")).unwrap()),
                    dedup_key: None,
                }],
                initial_prompt: initial_prompt.clone(),
                system_message: None,
            }),
        }
    }
}

struct DeferToolOnceHook {
    armed: AtomicBool,
}

impl AgentLoopHook for DeferToolOnceHook {
    fn name(&self) -> &str {
        "defer_tool_once"
    }

    fn on_pre_tool_use<'a>(
        &'a mut self,
        _ctx: PreToolUseContext<'a>,
    ) -> HookFuture<'a, PreToolUseHookOutcome> {
        if self.armed.swap(false, Ordering::SeqCst) {
            HookFuture::ok(PreToolUseHookOutcome {
                action: PreToolUseAction::Defer {
                    reason: Some(Arc::from("handoff-to-host")),
                },
                ..PreToolUseHookOutcome::default()
            })
        } else {
            HookFuture::ok(PreToolUseHookOutcome::default())
        }
    }
}

// ============================================================================
// L1: create 前置校验 + on_session_start（Abort / Fatal / Recoverable / 注入 + initial_prompt）
// ============================================================================

#[tokio::test]
async fn l1_create_on_session_start_hooks_abort_fatal_and_injection() {
    let tmp = target_temp_dir();
    let registry = build_read_note_registry("ok");

    // 1. Forked origin 不能走 Session::create
    {
        let (sampler, _, _, _task) = spawn_scripted_sampler(Vec::new());
        let mut id = created_identity(&tmp);
        id.origin = SessionOrigin::Forked {
            parent_session_id: SessionId::now_v7(),
        };
        let err = Session::create(
            id,
            session_paths_in(&tmp, "bad-origin"),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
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
        assert!(matches!(err, SessionError::CreateRequiresCreatedOrigin));
    }

    // 2. on_session_start Abort：拒创建且不写盘
    {
        let paths = session_paths_in(&tmp, "start-abort");
        let (sampler, _, _, _task) = spawn_scripted_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedStartHook {
                behavior: StartHookBehavior::Abort("policy-blocked"),
            }))
            .unwrap();
        let err = Session::create(
            created_identity(&tmp),
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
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
        assert!(
            matches!(err, SessionError::StartAborted { reason } if &*reason == "policy-blocked")
        );
        assert!(!paths.meta.as_path().exists());
        assert!(!paths.context.as_path().exists());
    }

    // 3. on_session_start Fatal：拒创建且不写盘
    {
        let paths = session_paths_in(&tmp, "start-fatal");
        let (sampler, _, _, _task) = spawn_scripted_sampler(Vec::new());
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedStartHook {
                behavior: StartHookBehavior::Fatal,
            }))
            .unwrap();
        let err = Session::create(
            created_identity(&tmp),
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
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
        assert!(matches!(err, SessionError::StartHookFatal(_)));
        assert!(!paths.meta.as_path().exists());
    }

    // 4. on_session_start Recoverable：发 HookFailed 并正常启动
    {
        let paths = session_paths_in(&tmp, "start-recoverable");
        let (sampler, _, _, _task) = spawn_scripted_sampler(Vec::new());
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedStartHook {
                behavior: StartHookBehavior::Recoverable,
            }))
            .unwrap();
        let handle = Session::create(
            created_identity(&tmp),
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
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
        let evs = wait_event(&mut ev_rx, |e| {
            matches!(
                e,
                Event::HookFailed {
                    hook_point: HookPoint::SessionStart,
                    ..
                }
            )
        })
        .await;
        assert!(
            evs.iter()
                .any(|e| matches!(e.event, Event::SessionInitialized { .. }))
        );
        let _ = handle
            .close(SessionCloseReason::UserClosed, None)
            .await
            .unwrap();
    }

    // 5. on_session_start 注入上下文 + initial_prompt 自动首跑 + 重复路径 AlreadyExists
    {
        let paths = session_paths_in(&tmp, "start-inject");
        let initial_id = PromptId::now_v7();
        let (sampler, calls, mut captured, _task) =
            spawn_scripted_sampler(vec![ScriptedReply::Immediate {
                text: "boot-done".to_owned(),
                usage: sample_usage(40, 12),
            }]);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let mut hooks = HookChain::new();
        hooks
            .try_push(Box::new(ScriptedStartHook {
                behavior: StartHookBehavior::InjectAndPrompt {
                    injected_text: "INJECTED_ENV_FACT_777",
                    initial_prompt: Some(user_prompt(
                        initial_id,
                        Delivery::Steering,
                        "Confirm boot context.",
                    )),
                },
            }))
            .unwrap();

        let handle = Session::create(
            created_identity(&tmp),
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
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
                .any(|e| matches!(e.event, Event::SessionInitialized { .. }))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e.event, Event::PromptInjected { .. }))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let sent_body = captured.recv().await.unwrap().to_string();
        assert!(sent_body.contains("INJECTED_ENV_FACT_777"));

        // 重复路径 Session::create 必须被拒绝
        let (sampler2, _, _, _t2) = spawn_scripted_sampler(Vec::new());
        let dup_err = Session::create(
            created_identity(&tmp),
            paths.clone(),
            test_config("exec", "model-v1"),
            make_runtime(
                Arc::clone(&registry),
                sampler2,
                HookChain::new(),
                PermissionConfig::default(),
                V1Config::default(),
                None,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            dup_err,
            SessionError::Storage(SessionStorageError::AlreadyExists { .. })
        ));

        let exit = handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
        assert_eq!(exit.usage, sample_usage(40, 12));
    }
}

// ============================================================================
// L2: Turn 级原子落盘 — Run 尚未结束时 Turn 0 已在磁盘完整可见
// ============================================================================

#[tokio::test]
async fn l2_turn_level_atomic_persistence_updates_disk_mid_run_before_run_completes() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "turn-persist");
    let turn1_entered = Arc::new(Notify::new());
    let turn1_gate = Arc::new(Notify::new());

    let (sampler, calls, _, _task) = spawn_scripted_sampler(vec![
        ScriptedReply::ToolUse {
            call_id: "call_note_1",
            tool_name: "read_note",
            usage: sample_usage(100, 20),
        },
        ScriptedReply::Gated {
            entered: Arc::clone(&turn1_entered),
            gate: Arc::clone(&turn1_gate),
            text: "final-answer".to_owned(),
            usage: sample_usage(150, 30),
        },
    ]);

    let (ev_tx, mut ev_rx) = mpsc::channel(128);
    let handle = Session::create(
        created_identity(&tmp),
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("NOTE_SECRET_ALPHA"),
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
            user_prompt(PromptId::now_v7(), Delivery::Steering, "read the note"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();

    // 确定性暂停在 Turn 1 的采样器内部（Run 仍处于 Busy、未完成！）
    timeout(TEST_TIMEOUT, turn1_entered.notified())
        .await
        .expect("Turn 1 must enter sampler");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // 趁 Run 仍在途直接读盘：Turn 0 的 User + Assistant(ToolUse) + ToolResult + next_turn=1 + usage 必须已原子落盘！
    let (mid_meta, mid_ctx) = load_session(&paths).await.unwrap();
    assert_eq!(mid_meta.next_turn, TurnIndex::new(1));
    assert_eq!(mid_meta.usage, sample_usage(100, 20));
    assert!(
        mid_ctx
            .conversations()
            .iter()
            .any(|item| item.text_content().contains("NOTE_SECRET_ALPHA")),
        "Turn 0 tool result must already be persisted on disk while Turn 1 is in-flight"
    );

    // 放行 Turn 1 完成并关闭
    turn1_gate.notify_one();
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

    let exit = handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    assert_eq!(exit.usage, sample_usage(250, 50));

    let (final_meta, final_ctx) = load_session(&paths).await.unwrap();
    assert_eq!(final_meta.next_turn, TurnIndex::new(2));
    assert_eq!(final_meta.usage, sample_usage(250, 50));
    assert!(
        final_ctx
            .conversations()
            .iter()
            .any(|item| item.text_content().contains("final-answer"))
    );
}

// ============================================================================
// L3: Turn 末落盘失败 Fail-Closed — 立即中止 Run，绝不进入下一 Turn
// ============================================================================

#[tokio::test]
async fn l3_turn_end_persistence_failure_is_fail_closed_and_aborts_run_immediately() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "fail-closed");
    let context_path_for_sabotage = paths.context.as_path().to_path_buf();

    let (sampler, calls, _, _task) = spawn_scripted_sampler(vec![
        ScriptedReply::ToolUse {
            call_id: "call_sabotage",
            tool_name: "sabotage_disk",
            usage: sample_usage(50, 10),
        },
        ScriptedReply::Immediate {
            text: "MUST_NEVER_BE_REACHED".to_owned(),
            usage: sample_usage(10, 5),
        },
    ]);

    let handle = Session::create(
        created_identity(&tmp),
        paths,
        test_config("exec", "model-v1"),
        make_runtime(
            build_sabotage_registry(context_path_for_sabotage),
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
            user_prompt(PromptId::now_v7(), Delivery::Steering, "run sabotage"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();

    let join_res = timeout(TEST_TIMEOUT, handle.join())
        .await
        .expect("session loop must fail-closed promptly");
    assert!(
        matches!(join_res, Err(SessionLoopError::Storage(_))),
        "expected SessionLoopError::Storage, got: {join_res:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "Turn 0 persistence failure must abort loop before calling model for Turn 1"
    );
}

// ============================================================================
// L4: Busy 控制面 Fork — 不阻塞父 Run，从最新落盘双文件克隆并独立 resume
// ============================================================================

#[tokio::test]
async fn l4_busy_fork_reads_latest_committed_turn_from_disk_and_resumes_independently() {
    let tmp = target_temp_dir();
    let parent_paths = session_paths_in(&tmp, "parent-busy");
    let fork_paths = session_paths_in(&tmp, "fork-from-busy");
    let turn1_entered = Arc::new(Notify::new());
    let turn1_gate = Arc::new(Notify::new());

    let (parent_sampler, _, _, _ptask) = spawn_scripted_sampler(vec![
        ScriptedReply::ToolUse {
            call_id: "call_parent_note",
            tool_name: "read_note",
            usage: sample_usage(80, 16),
        },
        ScriptedReply::Gated {
            entered: Arc::clone(&turn1_entered),
            gate: Arc::clone(&turn1_gate),
            text: "PARENT_TURN1_ONLY".to_owned(),
            usage: sample_usage(90, 18),
        },
    ]);

    let parent = Session::create(
        created_identity(&tmp),
        parent_paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("SHARED_TURN0_FACT"),
            parent_sampler,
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
    let parent_id = parent.identity.id;

    parent
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "load fact"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();

    timeout(TEST_TIMEOUT, turn1_entered.notified())
        .await
        .expect("parent Turn 1 must be in-flight Busy");

    // 趁父会话 Busy 在途，通过控制面发起 Fork：必须立刻成功，绝不等待 Turn 1！
    let fork_id = SessionId::now_v7();
    let returned_paths = timeout(
        TEST_TIMEOUT,
        parent.control.fork(ForkRequest {
            new_id: fork_id,
            name: Some(Arc::from("branch-a")),
            target_paths: fork_paths.clone(),
            range: ForkRange::Full,
        }),
    )
    .await
    .expect("Busy fork must not block on active run")
    .unwrap();
    assert_eq!(returned_paths, fork_paths);

    // 校验 Fork 产物纯事实属性
    let (fork_meta, fork_ctx) = load_session(&fork_paths).await.unwrap();
    assert_eq!(fork_meta.identity.id, fork_id);
    assert_eq!(
        fork_meta.identity.origin,
        SessionOrigin::Forked {
            parent_session_id: parent_id
        }
    );
    assert_eq!(fork_meta.identity.parent, None);
    assert_eq!(fork_meta.identity.depth, 0);
    assert_eq!(fork_meta.usage, Usage::default());
    assert_eq!(fork_meta.next_turn, TurnIndex::new(0));
    assert!(
        fork_ctx
            .conversations()
            .iter()
            .any(|item| item.text_content().contains("SHARED_TURN0_FACT"))
    );

    // 趁父会话仍暂停在 Turn 1，直接用 Session::resume 拉起 Fork 分支并独立对话！
    let (child_sampler, _, mut child_captured, _ctask) =
        spawn_scripted_sampler(vec![ScriptedReply::Immediate {
            text: "FORK_BRANCH_REPLY".to_owned(),
            usage: sample_usage(33, 11),
        }]);
    let (child_ev_tx, mut child_ev_rx) = mpsc::channel(64);
    let child = Session::resume(
        fork_paths.clone(),
        test_config("branch-mode", "model-v1"),
        make_runtime(
            build_read_note_registry("UNUSED"),
            child_sampler,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            Some(child_ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    child
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "continue on branch"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let _ = wait_event(&mut child_ev_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    let child_req_body = child_captured.recv().await.unwrap().to_string();
    assert!(child_req_body.contains("SHARED_TURN0_FACT"));
    assert!(!child_req_body.contains("PARENT_TURN1_ONLY"));

    let child_exit = child
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    assert_eq!(child_exit.usage, sample_usage(33, 11));

    // 释放父会话 Turn 1 并关闭，校验父子历史彻底分叉隔离
    turn1_gate.notify_one();
    let parent_exit = parent
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    assert!(parent_exit.usage.total_tokens >= 96);

    let (_, final_child_ctx) = load_session(&fork_paths).await.unwrap();
    let (_, final_parent_ctx) = load_session(&parent_paths).await.unwrap();
    assert!(
        final_child_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("FORK_BRANCH_REPLY"))
    );
    assert!(
        !final_parent_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("FORK_BRANCH_REPLY"))
    );
}

// ============================================================================
// L5: Idle 控制面 Fork 截断与非法目标保护（ForkSamePaths / LastTurns / AlreadyExists / 越界）
// ============================================================================

#[tokio::test]
async fn l5_idle_fork_with_truncation_and_same_path_or_existing_target_rejected() {
    let tmp = target_temp_dir();
    let parent_paths = session_paths_in(&tmp, "idle-parent");
    let (sampler, _, _, _task) = spawn_scripted_sampler(vec![
        ScriptedReply::Immediate {
            text: "REPLY_ONE".to_owned(),
            usage: sample_usage(20, 5),
        },
        ScriptedReply::Immediate {
            text: "REPLY_TWO".to_owned(),
            usage: sample_usage(30, 6),
        },
    ]);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let handle = Session::create(
        created_identity(&tmp),
        parent_paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("ok"),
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

    for text in ["FIRST_PROMPT", "SECOND_PROMPT"] {
        handle
            .mail
            .push(
                user_prompt(PromptId::now_v7(), Delivery::Steering, text),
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
        wait_until_idle(&handle.control).await;
    }

    // 1. 同路径 Fork 必须拒绝
    let same_err = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: parent_paths.clone(),
            range: ForkRange::Full,
        })
        .await
        .unwrap_err();
    assert!(matches!(same_err, SessionControlError::ForkSamePaths));

    // 2. LastTurns(1) 截断 Fork 只保留最后一轮
    let trunc_paths = session_paths_in(&tmp, "idle-fork-last1");
    let out_paths = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: Some(Arc::from("tail-1")),
            target_paths: trunc_paths.clone(),
            range: ForkRange::LastTurns(NonZeroUsize::new(1).unwrap()),
        })
        .await
        .unwrap();
    assert_eq!(out_paths, trunc_paths);

    let (_, trunc_ctx) = load_session(&trunc_paths).await.unwrap();
    assert!(
        !trunc_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("FIRST_PROMPT"))
    );
    assert!(
        trunc_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("SECOND_PROMPT"))
    );
    assert!(
        trunc_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("REPLY_TWO"))
    );

    // 3. 复用已有目标目录必须返回 AlreadyExists
    let dup_err = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: trunc_paths,
            range: ForkRange::Full,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        dup_err,
        SessionControlError::Storage(SessionStorageError::AlreadyExists { .. })
    ));

    // 4. ContextLen 越界必须返回 Fork(InvalidForkPoint)
    let oob_err = handle
        .control
        .fork(ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: session_paths_in(&tmp, "idle-fork-oob"),
            range: ForkRange::ContextLen(999),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        oob_err,
        SessionControlError::Fork(err) if matches!(*err, SessionError::InvalidForkPoint { .. })
    ));

    let _ = handle
        .close(SessionCloseReason::UserClosed, None)
        .await
        .unwrap();
}

// ============================================================================
// L6: Mail 校验 + Hold / Unhold + Remove + Replace + Preempt 强占顺序
// ============================================================================

#[tokio::test]
async fn l6_mail_validation_hold_remove_replace_and_preempt() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "mail-ops");
    let turn0_entered = Arc::new(Notify::new());
    let turn0_gate = Arc::new(Notify::new());

    let (sampler, calls, _, _task) = spawn_scripted_sampler(vec![
        ScriptedReply::Gated {
            entered: Arc::clone(&turn0_entered),
            gate: Arc::clone(&turn0_gate),
            text: "run1-done".to_owned(),
            usage: sample_usage(20, 5),
        },
        ScriptedReply::Immediate {
            text: "for-preempt".to_owned(),
            usage: sample_usage(20, 5),
        },
        ScriptedReply::Immediate {
            text: "for-first".to_owned(),
            usage: sample_usage(20, 5),
        },
        ScriptedReply::Immediate {
            text: "for-unheld".to_owned(),
            usage: sample_usage(20, 5),
        },
    ]);
    let (ev_tx, mut ev_rx) = mpsc::channel(128);
    let handle = Session::create(
        created_identity(&tmp),
        paths,
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("ok"),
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

    // 空内容 Prompt 必须拒绝
    let empty_prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_700_000_000_000),
        trust: TrustLevel::Human,
        content: Vec::new(),
    };
    let empty_err = handle
        .mail
        .push(empty_prompt, FollowUpMode::Single)
        .await
        .unwrap_err();
    assert!(matches!(empty_err, SessionMailError::EmptyContent));

    // 启动 Gated Turn 0 进入 Busy
    handle
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "initial"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, turn0_entered.notified())
        .await
        .unwrap();

    // Busy 期间：Hold p_hold、Push+Remove p_drop、Push p_a (Replace 改写) + Push p_b + Preempt p_b
    let p_hold = PromptId::now_v7();
    handle
        .mail
        .push(
            user_prompt(p_hold, Delivery::FollowUp, "HELD_TASK"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    handle
        .mail
        .hold(p_hold, Timestamp::new(1_700_000_000_010))
        .await
        .unwrap();

    let p_drop = PromptId::now_v7();
    handle
        .mail
        .push(
            user_prompt(p_drop, Delivery::FollowUp, "MUST_BE_REMOVED"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    handle
        .mail
        .remove(p_drop, Timestamp::new(1_700_000_000_020))
        .await
        .unwrap();

    let p_a = PromptId::now_v7();
    handle
        .mail
        .push(
            user_prompt(p_a, Delivery::FollowUp, "BEFORE_REPLACE"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let mut replaced_a = user_prompt(p_a, Delivery::FollowUp, "AFTER_REPLACE");
    replaced_a.created_at = Timestamp::new(1_700_000_000_025);
    handle
        .mail
        .replace(replaced_a, FollowUpMode::Single)
        .await
        .unwrap();

    let p_b = PromptId::now_v7();
    handle
        .mail
        .push(
            user_prompt(p_b, Delivery::FollowUp, "PREEMPT_WINNER"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let disp = handle.control.preempt(p_b).await.unwrap();
    assert_eq!(disp, ControlDisposition::Forwarded);

    // Preempt 已触发中断，等待 p_b 与 p_a 消费完成（p_hold 仍被冻结，不应自动启动）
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
    wait_until_idle(&handle.control).await;
    while let Ok(ev) = ev_rx.try_recv() {
        evs.push(ev);
    }

    let added: Vec<PromptId> = evs
        .iter()
        .filter_map(|e| match e.event {
            Event::PromptAdded { prompt_id, .. } => Some(prompt_id),
            _ => None,
        })
        .collect();
    assert!(!added.contains(&p_drop), "removed prompt must not be added");
    assert!(!added.contains(&p_hold), "held prompt must stay unconsumed");
    let pos_b = added.iter().position(|id| *id == p_b).expect("p_b added");
    let pos_a = added.iter().position(|id| *id == p_a).expect("p_a added");
    assert!(pos_b < pos_a, "preempted p_b must precede p_a");

    // Unhold p_hold 应立即拉起新 Run
    let calls_before_unhold = calls.load(Ordering::SeqCst);
    handle
        .mail
        .unhold(p_hold, Timestamp::new(1_700_000_000_030))
        .await
        .unwrap();
    let evs_unhold = wait_event(&mut ev_rx, |e| {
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
        evs_unhold.iter().any(
            |e| matches!(e.event, Event::PromptAdded { prompt_id, .. } if prompt_id == p_hold)
        )
    );
    assert!(calls.load(Ordering::SeqCst) > calls_before_unhold);

    let (_, final_ctx) = load_session(&handle.paths).await.unwrap();
    assert!(
        final_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("AFTER_REPLACE"))
    );
    assert!(
        !final_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("BEFORE_REPLACE"))
    );

    let _ = handle
        .close(SessionCloseReason::UserClosed, None)
        .await
        .unwrap();
}

// ============================================================================
// L7: 控制面命令（Idle/Busy 延迟热更 + PolicyLock 前置拒绝 + mode 不污染 meta.json + ForceCompact 优先于排队 Prompt）
// ============================================================================

#[tokio::test]
async fn l7_control_commands_idle_and_busy_deferred_hot_swap_and_policy_lock() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "ctrl-hot-swap");
    let turn_entered = Arc::new(Notify::new());
    let turn_gate = Arc::new(Notify::new());

    let compact_summary = format!(
        "<summary>{}</summary>",
        "Retained fact K-42 with full operational history and architectural decisions across all prior turns. ".repeat(4)
    );
    let (sampler, _, _, _task) = spawn_scripted_sampler(vec![
        // 3 轮普通对话填厚上下文，供真实 V1CompactionStrategy 压缩
        ScriptedReply::Immediate {
            text: "Ack section 0 with detail K-42.".repeat(8),
            usage: sample_usage(40, 20),
        },
        ScriptedReply::Immediate {
            text: "Ack section 1 with detail K-42.".repeat(8),
            usage: sample_usage(40, 20),
        },
        ScriptedReply::Gated {
            entered: Arc::clone(&turn_entered),
            gate: Arc::clone(&turn_gate),
            text: "Ack section 2 with detail K-42.".repeat(8),
            usage: sample_usage(40, 20),
        },
        // 真实 V1CompactionStrategy 发出的摘要采样请求
        ScriptedReply::Immediate {
            text: compact_summary,
            usage: sample_usage(80, 30),
        },
        // 紧随压缩之后的排队 Prompt p_after
        ScriptedReply::Immediate {
            text: "after-compact-done".to_owned(),
            usage: sample_usage(30, 10),
        },
    ]);

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 64 },
        ..V1Config::default()
    };
    let handle = Session::create(
        created_identity(&tmp),
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("v1"),
            sampler,
            HookChain::new(),
            PermissionConfig {
                initial_mode: PermissionMode::Default,
                policy_lock: PolicyLock {
                    forbid_bypass: true,
                    ..PolicyLock::default()
                },
                ..PermissionConfig::default()
            },
            v1_cfg,
            Some(ev_tx),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // 1. Idle 立即生效：SwitchMode / UpdateInference / UpdateLoopConfig / SetPermissionMode / SwapToolRegistry
    assert_eq!(
        handle
            .control
            .switch_mode(
                ModeName::try_new(Arc::<str>::from("plan")).unwrap(),
                Some(Arc::from("idle switch")),
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    assert_eq!(
        handle
            .control
            .update_inference(
                ConfigSource::RuntimeOverride,
                InferencePatch {
                    temperature: Some(Some(Temperature::try_new(0.2).unwrap())),
                    ..InferencePatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    assert_eq!(
        handle
            .control
            .update_loop_config(
                ConfigSource::RuntimeOverride,
                LoopConfigPatch {
                    max_turns: Some(Some(12)),
                    ..LoopConfigPatch::default()
                },
            )
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    assert_eq!(
        handle
            .control
            .swap_tool_registry(build_read_note_registry("v2"), Vec::new(), Vec::new())
            .await
            .unwrap(),
        ControlDisposition::Applied
    );

    // 验证 SwitchMode 绝不污染 meta.json（文件中严禁出现 mode / seq 字段）
    let raw_meta_json: Value =
        serde_json::from_str(&fs::read_to_string(paths.meta.as_path()).unwrap()).unwrap();
    assert!(raw_meta_json.get("mode").is_none());
    assert!(raw_meta_json.get("seq").is_none());

    // 先跑两轮积累真实历史
    for idx in 0..2 {
        handle
            .mail
            .push(
                user_prompt(
                    PromptId::now_v7(),
                    Delivery::Steering,
                    &format!(
                        "Long history section {idx} containing K-42. {}",
                        "Detailed notes on latency, shards, and failover invariants. ".repeat(10)
                    ),
                ),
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
        wait_until_idle(&handle.control).await;
    }

    // 2. 启动第 3 轮进入 Gated Busy
    handle
        .mail
        .push(
            user_prompt(
                PromptId::now_v7(),
                Delivery::Steering,
                &format!(
                    "Long history section 2 containing K-42. {}",
                    "Additional context notes for compaction threshold. ".repeat(10)
                ),
            ),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, turn_entered.notified())
        .await
        .unwrap();

    // Busy 期间 PolicyLock 禁止的 Bypass 必须当场同步拒收
    let lock_err = handle
        .control
        .set_permission_mode(PermissionMode::Bypass)
        .await
        .unwrap_err();
    assert!(matches!(lock_err, SessionControlError::Permission(_)));

    // Busy 期间全部延迟热更 + SwitchModel + ForceCompact + 排队 Prompt p_after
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
            .set_permission_mode(PermissionMode::AcceptEdits)
            .await
            .unwrap(),
        ControlDisposition::Deferred
    );
    let audit_mode = ModeName::try_new(Arc::<str>::from("audit")).unwrap();
    assert_eq!(
        handle
            .control
            .switch_mode(audit_mode.clone(), Some(Arc::from("deferred audit")))
            .await
            .unwrap(),
        ControlDisposition::Deferred
    );
    assert_eq!(
        handle
            .control
            .force_compact(Some(Arc::from("keep K-42")))
            .await
            .unwrap(),
        ControlDisposition::Deferred
    );
    let p_after = PromptId::now_v7();
    handle
        .mail
        .push(
            user_prompt(p_after, Delivery::Steering, "continue after compact"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();

    // 中断第 3 轮，确保 p_after 未被第 3 轮顺带吃掉，从而由 SessionLoop 严格按顺序：
    // 延迟热更 -> 手动压缩（真实 V1CompactionStrategy）-> 最后消费 p_after！
    assert_eq!(
        handle
            .control
            .interrupt(TurnInterruptReason::UserAbort)
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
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

    let pos_mode = evs
        .iter()
        .position(|e| matches!(&e.event, Event::ModeChanged { current_mode, .. } if *current_mode == audit_mode))
        .expect("ModeChanged(audit)");
    let pos_cs = evs
        .iter()
        .position(|e| {
            matches!(
                e.event,
                Event::CompactionStarted {
                    trigger: CompactionTrigger::Manual,
                    ..
                }
            )
        })
        .expect("Manual CompactionStarted");
    let pos_cd = evs
        .iter()
        .position(|e| matches!(e.event, Event::CompactionCompleted { .. }))
        .expect("CompactionCompleted");
    let pos_after = evs
        .iter()
        .position(
            |e| matches!(e.event, Event::PromptAdded { prompt_id, .. } if prompt_id == p_after),
        )
        .expect("PromptAdded(p_after)");

    assert!(
        pos_mode < pos_cs && pos_cs < pos_cd && pos_cd < pos_after,
        "Expected deferred settings < manual compaction < queued prompt: mode={pos_mode}, cs={pos_cs}, cd={pos_cd}, after={pos_after}"
    );
    assert!(evs.iter().any(|e| matches!(
        &e.event,
        Event::SessionConfigChanged { changes, .. }
            if changes.iter().any(|c| c.key.as_ref() == "model_id")
    )));

    let _ = handle
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
}

// ============================================================================
// L8: Evict（Busy 归还句柄 / Idle 不触发 on_session_end）+ 冷恢复 Session::resume 续跑
// ============================================================================

#[tokio::test]
async fn l8_evict_busy_returns_handle_idle_evicts_and_cold_resume_continues() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "evict-resume");
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());

    let (sampler1, _, _, _t1) = spawn_scripted_sampler(vec![ScriptedReply::Gated {
        entered: Arc::clone(&entered),
        gate: Arc::clone(&gate),
        text: "REMEMBER_TOKEN_OMEGA".to_owned(),
        usage: sample_usage(60, 15),
    }]);
    let (end_hook, end_calls) = SessionEndCounterHook::new();
    let mut hooks1 = HookChain::new();
    hooks1.try_push(Box::new(end_hook)).unwrap();
    let (ev_tx1, mut ev_rx1) = mpsc::channel(64);

    let handle = Session::create(
        created_identity(&tmp),
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("ok"),
            sampler1,
            hooks1,
            PermissionConfig::default(),
            V1Config::default(),
            Some(ev_tx1),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    handle
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "turn 1"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();

    // 1. Busy 时 evict 必须返回 Err(Busy(handle)) 完整归还句柄且不中断 Run 1
    let handle = match handle.evict(SessionEvictReason::IdleTimeout).await {
        Err(SessionEvictError::Busy(returned)) => *returned,
        other => panic!("expected Busy(handle), got: {other:?}"),
    };

    gate.notify_one();
    let _ = wait_event(&mut ev_rx1, |e| {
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

    // 2. Idle 时 evict 成功、返回轻量 SessionExit、发 SessionEvicted、且绝不触发 on_session_end
    let exit1 = handle.evict(SessionEvictReason::IdleTimeout).await.unwrap();
    assert_eq!(exit1.paths, paths);
    assert_eq!(
        exit1.reason,
        SessionExitReason::Evicted(SessionEvictReason::IdleTimeout)
    );
    assert_eq!(exit1.usage, sample_usage(60, 15));
    assert_eq!(end_calls.load(Ordering::SeqCst), 0);
    let ev_tail = wait_event(&mut ev_rx1, |e| matches!(e, Event::SessionEvicted { .. })).await;
    assert!(
        ev_tail
            .iter()
            .any(|e| matches!(e.event, Event::SessionEvicted { .. }))
    );

    // 3. 冷恢复 Session::resume：显式传入新 mode="review"，继承上下文、usage、next_turn
    let (sampler2, _, mut captured2, _t2) =
        spawn_scripted_sampler(vec![ScriptedReply::Immediate {
            text: "resumed-reply".to_owned(),
            usage: sample_usage(70, 25),
        }]);
    let (ev_tx2, mut ev_rx2) = mpsc::channel(64);
    let resumed = Session::resume(
        exit1.paths,
        test_config("review", "model-v1"),
        make_runtime(
            build_read_note_registry("ok"),
            sampler2,
            HookChain::new(),
            PermissionConfig::default(),
            V1Config::default(),
            Some(ev_tx2),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let ev_resumed = wait_event(&mut ev_rx2, |e| matches!(e, Event::SessionResumed { .. })).await;
    assert!(ev_resumed.iter().any(|e| matches!(
        &e.event,
        Event::SessionResumed { mode, .. } if mode.as_str() == "review"
    )));

    resumed
        .mail
        .push(
            user_prompt(
                PromptId::now_v7(),
                Delivery::Steering,
                "turn 2 after resume",
            ),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let _ = wait_event(&mut ev_rx2, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let req2 = captured2.recv().await.unwrap().to_string();
    assert!(req2.contains("REMEMBER_TOKEN_OMEGA"));

    let exit2 = resumed
        .close(SessionCloseReason::Completed, None)
        .await
        .unwrap();
    assert_eq!(exit2.usage, sample_usage(130, 40));

    let final_meta = load_meta(&paths).await.unwrap();
    assert_eq!(final_meta.next_turn, TurnIndex::new(2));
    assert_eq!(final_meta.usage, sample_usage(130, 40));
}

// ============================================================================
// L9: Busy Close（取消 + on_session_end）+ event_tx None/Closed + UsageOverflow + Drop 自动取消
// ============================================================================

#[tokio::test]
async fn l9_close_cancels_busy_runs_session_end_hook_event_channel_and_usage_overflow() {
    let tmp = target_temp_dir();

    // A. Busy Close 取消在途运行并调用一次 on_session_end + 发射 SessionClosed
    {
        let entered = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let (sampler, _, _, _t) = spawn_scripted_sampler(vec![ScriptedReply::WaitForCancel {
            entered: Arc::clone(&entered),
            cancelled: Arc::clone(&cancelled),
        }]);
        let (end_hook, end_calls) = SessionEndCounterHook::new();
        let mut hooks = HookChain::new();
        hooks.try_push(Box::new(end_hook)).unwrap();
        let (ev_tx, mut ev_rx) = mpsc::channel(64);

        let handle = Session::create(
            created_identity(&tmp),
            session_paths_in(&tmp, "busy-close"),
            test_config("exec", "model-v1"),
            make_runtime(
                build_read_note_registry("ok"),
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
                user_prompt(PromptId::now_v7(), Delivery::Steering, "long run"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();

        let exit = timeout(
            TEST_TIMEOUT,
            handle.close(SessionCloseReason::UserClosed, Some(Arc::from("bye"))),
        )
        .await
        .expect("busy close must finish promptly")
        .unwrap();
        timeout(TEST_TIMEOUT, cancelled.notified()).await.unwrap();
        assert_eq!(
            exit.reason,
            SessionExitReason::Closed {
                reason: SessionCloseReason::UserClosed,
                message: Some(Arc::from("bye")),
            }
        );
        assert_eq!(end_calls.load(Ordering::SeqCst), 1);

        let mut saw_closed = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev.event, Event::SessionClosed { .. }) {
                saw_closed = true;
            }
        }
        assert!(saw_closed);
    }

    // B. event_tx: None 正常运行；event_tx: Some 且接收端关闭时 Fail-Closed EventChannelClosed
    {
        let (sampler, _, _, _t) = spawn_scripted_sampler(vec![ScriptedReply::Immediate {
            text: "silent-ok".to_owned(),
            usage: sample_usage(10, 5),
        }]);
        let handle = Session::create(
            created_identity(&tmp),
            session_paths_in(&tmp, "no-events"),
            test_config("exec", "model-v1"),
            make_runtime(
                build_read_note_registry("ok"),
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
                user_prompt(PromptId::now_v7(), Delivery::Steering, "hi"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let _ = handle
            .close(SessionCloseReason::Completed, None)
            .await
            .unwrap();
    }
    {
        let (sampler, _, _, _t) = spawn_scripted_sampler(Vec::new());
        let (ev_tx, ev_rx) = mpsc::channel(8);
        drop(ev_rx);
        let handle = Session::create(
            created_identity(&tmp),
            session_paths_in(&tmp, "closed-events"),
            test_config("exec", "model-v1"),
            make_runtime(
                build_read_note_registry("ok"),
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
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, SessionLoopError::EventChannelClosed));
    }

    // C. UsageOverflow：预置接近 u64::MAX 的持久化用量，单轮累加溢出必须 Fail-Closed
    {
        let paths = session_paths_in(&tmp, "usage-overflow");
        fs::create_dir_all(paths.dir.as_path()).unwrap();
        let mut meta = SessionMeta::new(created_identity(&tmp));
        meta.usage.prompt_tokens = u64::MAX - 5;
        meta.usage.total_tokens = u64::MAX - 5;
        fs::write(paths.meta.as_path(), serde_json::to_vec(&meta).unwrap()).unwrap();
        fs::write(
            paths.context.as_path(),
            serde_json::to_vec(&Context::new()).unwrap(),
        )
        .unwrap();

        let (sampler, _, _, _t) = spawn_scripted_sampler(vec![ScriptedReply::Immediate {
            text: "overflow".to_owned(),
            usage: sample_usage(20, 5),
        }]);
        let handle = Session::resume(
            paths,
            test_config("exec", "model-v1"),
            make_runtime(
                build_read_note_registry("ok"),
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
                user_prompt(PromptId::now_v7(), Delivery::Steering, "trigger overflow"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        let err = timeout(TEST_TIMEOUT, handle.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, SessionLoopError::UsageOverflow(_)));
    }

    // D. 直接 Drop SessionHandle 时自动取消在途运行
    {
        let entered = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let (sampler, _, _, _t) = spawn_scripted_sampler(vec![ScriptedReply::WaitForCancel {
            entered: Arc::clone(&entered),
            cancelled: Arc::clone(&cancelled),
        }]);
        let handle = Session::create(
            created_identity(&tmp),
            session_paths_in(&tmp, "drop-cancel"),
            test_config("exec", "model-v1"),
            make_runtime(
                build_read_note_registry("ok"),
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
                user_prompt(PromptId::now_v7(), Delivery::Steering, "wait forever"),
                FollowUpMode::Single,
            )
            .await
            .unwrap();
        timeout(TEST_TIMEOUT, entered.notified()).await.unwrap();
        drop(handle);
        timeout(TEST_TIMEOUT, cancelled.notified())
            .await
            .expect("dropping SessionHandle must cancel in-flight run");
    }
}

// ============================================================================
// L10: Deferred 外部工具挂起持久化 -> 跨 Evict/Resume 保持 -> 阻断自动启跑但放行 ForceCompact
// ============================================================================

#[tokio::test]
async fn l10_deferred_suspension_persists_survives_evict_and_resume() {
    let tmp = target_temp_dir();
    let paths = session_paths_in(&tmp, "deferred-persist");

    // 预置 2 轮足够长度历史，供恢复后在 Deferred 状态下验证 ForceCompact 仍被放行
    fs::create_dir_all(paths.dir.as_path()).unwrap();
    let mut seed_ctx = Context::new();
    for idx in 0..3 {
        seed_ctx.push(ConversationItem::User(UserItem::from_prompt(user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            &format!(
                "Seed history {idx}: {}",
                "Context padding for deferred compaction test. ".repeat(10)
            ),
        ))));
        seed_ctx.push(ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1_700_000_000_001 + idx),
            ModelId::try_new(Arc::<str>::from("model-v1")).unwrap(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain(format!(
                "Seed reply {idx}: acknowledged."
            )))],
        )));
    }
    let seed_meta = SessionMeta::new(created_identity(&tmp));
    fs::write(
        paths.meta.as_path(),
        serde_json::to_vec(&seed_meta).unwrap(),
    )
    .unwrap();
    fs::write(
        paths.context.as_path(),
        serde_json::to_vec(&seed_ctx).unwrap(),
    )
    .unwrap();

    // 1. 触发 PreToolUse::Defer -> LoopEnd::Deferred -> 持久化到 meta.json
    let (sampler1, calls1, _, _t1) = spawn_scripted_sampler(vec![ScriptedReply::ToolUse {
        call_id: "call_ext_defer",
        tool_name: "read_note",
        usage: sample_usage(50, 12),
    }]);
    let mut hooks1 = HookChain::new();
    hooks1
        .try_push(Box::new(DeferToolOnceHook {
            armed: AtomicBool::new(true),
        }))
        .unwrap();
    let (ev_tx1, mut ev_rx1) = mpsc::channel(64);

    let handle1 = Session::resume(
        paths.clone(),
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("never-executed-locally"),
            sampler1,
            hooks1,
            PermissionConfig {
                initial_mode: PermissionMode::Bypass,
                ..PermissionConfig::default()
            },
            V1Config::default(),
            Some(ev_tx1),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    handle1
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "invoke deferred"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    let _ = wait_event(&mut ev_rx1, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Deferred,
                ..
            }
        )
    })
    .await;
    wait_until_idle(&handle1.control).await;

    // 校验磁盘 meta.json 已持久化 deferred_call
    let meta_after_defer = load_meta(&paths).await.unwrap();
    let deferred = meta_after_defer
        .deferred_call
        .as_ref()
        .expect("deferred_call must be persisted to meta.json");
    assert_eq!(deferred.tool_call.id.as_str(), "call_ext_defer");

    // Deferred 期间投递普通 Prompt 绝不能自动启跑
    handle1
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "should stay queued"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    wait_until_idle(&handle1.control).await;
    assert_eq!(calls1.load(Ordering::SeqCst), 1);

    // 2. Evict 后冷恢复：deferred_call 保持，普通 Prompt 仍不启跑，但 ForceCompact 放行！
    let exit1 = handle1
        .evict(SessionEvictReason::IdleTimeout)
        .await
        .unwrap();
    let compact_summary = format!(
        "<summary>{}</summary>",
        "Deferred session compacted cleanly while preserving pending external tool handoff state. "
            .repeat(4)
    );
    let (sampler2, calls2, mut captured2, _t2) = spawn_scripted_sampler(vec![
        ScriptedReply::Immediate {
            text: compact_summary,
            usage: sample_usage(60, 20),
        },
        ScriptedReply::Immediate {
            text: "FINAL_AFTER_DEFERRED_RESOLVED".to_owned(),
            usage: sample_usage(45, 15),
        },
        ScriptedReply::Immediate {
            text: "FOLLOWUP_AFTER_RESUME".to_owned(),
            usage: sample_usage(25, 10),
        },
    ]);
    let (ev_tx2, mut ev_rx2) = mpsc::channel(64);
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 64 },
        ..V1Config::default()
    };

    let handle2 = Session::resume(
        exit1.paths,
        test_config("exec", "model-v1"),
        make_runtime(
            build_read_note_registry("ok"),
            sampler2,
            HookChain::new(),
            PermissionConfig::default(),
            v1_cfg,
            Some(ev_tx2),
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    // 普通 Prompt 仍被 deferred_call 阻断自动启跑
    handle2
        .mail
        .push(
            user_prompt(PromptId::now_v7(), Delivery::Steering, "still blocked"),
            FollowUpMode::Single,
        )
        .await
        .unwrap();
    wait_until_idle(&handle2.control).await;
    assert_eq!(calls2.load(Ordering::SeqCst), 0);

    // 手动 ForceCompact 在 deferred 挂起期依然被放行
    assert_eq!(
        handle2.control.force_compact(None).await.unwrap(),
        ControlDisposition::Applied
    );
    let _ = wait_event(&mut ev_rx2, |e| {
        matches!(e, Event::CompactionCompleted { .. })
    })
    .await;
    wait_until_idle(&handle2.control).await;
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    // 3. 回填错误的 tool_call_id 必须拒绝（绝不吞错），且挂起单保持不变
    let mismatch_err = handle2
        .control
        .resolve_deferred(ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::<str>::from("wrong_call_id")).unwrap(),
            "bad",
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        mismatch_err,
        SessionControlError::DeferredCallMismatch { .. }
    ));

    // 4. 回填正确结果 -> 原地替换占位、清除 deferred_call、落盘并立即续跑 AgentLoop！
    assert_eq!(
        handle2
            .control
            .resolve_deferred(ToolResultItem::ok_text(
                ToolCallId::try_new(Arc::<str>::from("call_ext_defer")).unwrap(),
                "EXTERNAL_EXEC_PAYLOAD_888",
            ))
            .await
            .unwrap(),
        ControlDisposition::Applied
    );
    let _ = wait_event(&mut ev_rx2, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    wait_until_idle(&handle2.control).await;

    // 丢弃第 1 条压缩请求后，确认续跑发给模型的请求携带了真实回填结果而非旧占位
    let _compact_req = captured2.recv().await.unwrap();
    let resumed_req = captured2.recv().await.unwrap().to_string();
    assert!(
        resumed_req.contains("EXTERNAL_EXEC_PAYLOAD_888"),
        "resumed model request must receive real resolved tool result; got: {resumed_req}"
    );

    // 5. 无挂起单时再调 resolve_deferred 必须明确返回 NoDeferredCall
    let no_defer_err = handle2
        .control
        .resolve_deferred(ToolResultItem::ok_text(
            ToolCallId::try_new(Arc::<str>::from("call_ext_defer")).unwrap(),
            "duplicate",
        ))
        .await
        .unwrap_err();
    assert!(matches!(no_defer_err, SessionControlError::NoDeferredCall));

    let _ = handle2
        .close(SessionCloseReason::UserClosed, None)
        .await
        .unwrap();
    let (final_meta, final_ctx) = load_session(&paths).await.unwrap();
    assert!(final_meta.deferred_call.is_none());
    assert!(
        final_ctx
            .conversations()
            .iter()
            .any(|i| i.text_content().contains("EXTERNAL_EXEC_PAYLOAD_888"))
    );
}
