//! `aelita-session` 真实全栈端到端集成测试：
//! 直连 `.env` 真实模型（`AELITA_LIVE_BASE_URL` / `AELITA_LIVE_API_KEY` / `AELITA_LIVE_MODEL`），
//! 使用真实 `SamplerActor` + 真实 `V1CompactionStrategy` + 真实 `DefaultToolRuntime`
//! + 真实 `PermissionEngine` + 真实磁盘工作区验证 `SessionLoop` 控制面与生命周期契约（零 mock、零假 HTTP、零锁）。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::str_to_string,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aelita_agent_loop::prompt_queue::{FollowUpMode, PromptPendingQueue, prompt_queue};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, InferencePatch, LoopState, RequestPath,
};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{
    CompactionTrigger, Event, LoopOutcome, PermissionActor, PermissionDecision, SessionCloseReason,
    SessionEvictReason, TurnInterruptReason,
};
use aelita_hooks::{
    AgentLoopHook, ConfigSource, HookFuture, ObserveHookOutcome, SessionEndContext, StopGuard,
};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionMode,
    PermissionRequest, PolicyLock,
};
use aelita_protocol_serialization::{Temperature, TopP};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, RequestOptions,
    SamplerActor, SamplerActorConfig, SamplerMailAddr, SecretToken, TimeoutConfig,
};
use aelita_session::{
    ControlAddr, ControlDisposition, MailReceipt, OwnerAddr, OwnerCommand,
    SessionChannelCapacities, SessionCommand, SessionControlError, SessionExitReason,
    SessionLoopConfig, SessionLoopError, SessionLoopExit, SessionMail, SessionMailAddr,
    SessionMailError, SessionRunData, SharedObservationRecord, run_session_loop,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolDescriptor,
    ToolExecError, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolSessionState,
};
use aelita_types::basic_types::{ContentBlock, Text};
use aelita_types::context::{AssistantItem, Context, ConversationItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl, MaxOutputTokens, ModeName, ModelId, PromptId,
    PromptSegmentSource, ResponseId, SessionId, Timestamp, ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const LIVE_TIMEOUT: Duration = Duration::from_secs(180);

// ============================================================================
// 真实 `.env` 模型配置与真实临时磁盘工作区（落在 workspace `target/` 下，自动清理）
// ============================================================================

struct LiveEndpoint {
    base_url: String,
    api_key: String,
    model: ModelId,
}

impl LiveEndpoint {
    fn model_config(
        &self,
        protocol: ApiProtocol,
        context_window: u32,
        max_output: u32,
    ) -> ActiveModelConfig {
        let base = self.base_url.trim_end_matches('/');
        let has_v1 = base.ends_with("/v1");
        let (path, auth, headers) = match protocol {
            ApiProtocol::OpenAiChatCompletions => (
                if has_v1 {
                    "/chat/completions"
                } else {
                    "/v1/chat/completions"
                },
                AuthScheme::Bearer,
                Vec::new(),
            ),
            ApiProtocol::OpenAiResponses => (
                if has_v1 { "/responses" } else { "/v1/responses" },
                AuthScheme::Bearer,
                Vec::new(),
            ),
            ApiProtocol::AnthropicMessages => (
                if has_v1 { "/messages" } else { "/v1/messages" },
                AuthScheme::XApiKey,
                vec![(Arc::from("anthropic-version"), Arc::from("2023-06-01"))],
            ),
        };

        let mut ep = Endpoint::new(
            SamplerEndpointUrl::try_new(base.to_owned()).unwrap(),
            auth,
            CredentialSource::Static(SecretToken::try_new(self.api_key.clone()).unwrap()),
        );
        ep.force_http1 = true;

        let mut spec = ModelWindowSpec::new(
            self.model.clone(),
            protocol,
            EndpointUrl::try_new(Arc::<str>::from(base)).unwrap(),
            ContextWindow::try_new(context_window).unwrap(),
            MaxOutputTokens::try_new(max_output).unwrap(),
        );
        spec.native_compaction = NativeCompactionCapability::None;

        let sampler_options = RequestOptions {
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(20),
                idle_timeout: Duration::from_secs(120),
            },
            ..RequestOptions::default()
        };

        ActiveModelConfig {
            window_spec: spec,
            tool_profile: ToolModelProfile {
                protocol,
                model_id: self.model.clone(),
                context_window: u64::from(context_window),
                supports_vision: false,
                supports_strict_schema: false,
                deferred_capability: NativeDeferredCapability::None,
            },
            endpoint: Arc::new(ep),
            request_path: RequestPath::try_new(path).unwrap(),
            extra_headers: headers,
            sampler_options,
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
}

struct LiveEnv {
    primary: LiveEndpoint,
    secondary: LiveEndpoint,
}

impl LiveEnv {
    fn load() -> Self {
        let mut from_file = HashMap::new();
        let env_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join(".env");
        if let Ok(raw) = fs::read_to_string(&env_path) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    from_file.insert(
                        k.trim().to_owned(),
                        v.trim().trim_matches('"').trim_matches('\'').to_owned(),
                    );
                }
            }
        }

        let read_key = |name: &str| -> String {
            env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| from_file.get(name).cloned())
                .unwrap_or_else(|| {
                    panic!("missing env var `{name}` in environment or workspace .env")
                })
        };

        let clean_url = |raw: String| {
            raw.trim()
                .trim_end_matches('/')
                .trim_end_matches(':')
                .to_owned()
        };

        let primary = LiveEndpoint {
            base_url: clean_url(read_key("AELITA_LIVE_BASE_URL")),
            api_key: read_key("AELITA_LIVE_API_KEY"),
            model: ModelId::try_new(Arc::<str>::from(read_key("AELITA_LIVE_MODEL"))).unwrap(),
        };
        let secondary = LiveEndpoint {
            base_url: clean_url(read_key("AELITA_LIVE_BASE_URL2")),
            api_key: read_key("AELITA_LIVE_API_KEY2"),
            model: ModelId::try_new(Arc::<str>::from(read_key("AELITA_LIVE_MODEL2"))).unwrap(),
        };

        Self { primary, secondary }
    }

    fn model_config(&self, protocol: ApiProtocol, max_output: u32) -> ActiveModelConfig {
        self.primary.model_config(protocol, 128_000, max_output)
    }

    fn secondary_model_config(
        &self,
        protocol: ApiProtocol,
        context_window: u32,
        max_output: u32,
    ) -> ActiveModelConfig {
        self.secondary
            .model_config(protocol, context_window, max_output)
    }
}

struct SessionTempDir {
    root: PathBuf,
}

impl SessionTempDir {
    fn create(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("live-session-ws")
            .join(format!("{tag}-{}", SessionId::now_v7()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = resolve_rel(&self.root, rel).unwrap();
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(resolve_rel(&self.root, rel).unwrap()).unwrap()
    }

    fn exists(&self, rel: &str) -> bool {
        resolve_rel(&self.root, rel)
            .map(|p| p.exists())
            .unwrap_or(false)
    }
}

impl Drop for SessionTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn resolve_rel(root: &Path, rel: &str) -> Result<PathBuf, ToolExecError> {
    let cleaned = rel
        .trim()
        .trim_start_matches("./")
        .trim_start_matches(".\\");
    let mut out = root.to_path_buf();
    for comp in Path::new(cleaned).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolExecError::failed(format!("path escapes root: {rel}")));
            }
        }
    }
    Ok(out)
}

fn build_workspace_registry(root: PathBuf, include_audit_tool: bool) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();

    let r_ls = root.clone();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("list_files")).unwrap(),
                "List files in the workspace directory.",
                ToolKind::Read,
            ),
            json!({ "type": "object", "properties": {} }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| {
                let dir = r_ls.clone();
                Box::pin(async move {
                    let mut names = Vec::new();
                    for entry in fs::read_dir(&dir)
                        .map_err(|e| ToolExecError::failed(format!("read_dir: {e}")))?
                        .flatten()
                    {
                        if let Some(name) = entry.file_name().to_str() {
                            names.push(name.to_owned());
                        }
                    }
                    names.sort();
                    Ok(ToolOutput::ok_text(names.join("\n")))
                })
            }),
        )
        .unwrap(),
    ));

    let r_rd = root.clone();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
                "Read a UTF-8 text file in the workspace.",
                ToolKind::Read,
            ),
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |input, _| {
                let dir = r_rd.clone();
                Box::pin(async move {
                    let rel = input
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing `path`"))?;
                    let full = resolve_rel(&dir, rel)?;
                    let text = fs::read_to_string(&full)
                        .map_err(|e| ToolExecError::failed(format!("read `{rel}`: {e}")))?;
                    Ok(ToolOutput::ok_text(text))
                })
            }),
        )
        .unwrap(),
    ));

    let r_wr = root.clone();
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("write_file")).unwrap(),
                "Overwrite or create a UTF-8 text file in the workspace.",
                ToolKind::Write,
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(move |input, _| {
                let dir = r_wr.clone();
                Box::pin(async move {
                    let rel = input
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing `path`"))?;
                    let content = input
                        .get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing `content`"))?;
                    let full = resolve_rel(&dir, rel)?;
                    fs::write(&full, content)
                        .map_err(|e| ToolExecError::failed(format!("write `{rel}`: {e}")))?;
                    Ok(ToolOutput::ok_text(format!("wrote `{rel}`")))
                })
            }),
        )
        .unwrap(),
    ));

    if include_audit_tool {
        let r_aud = root;
        b.register_core_dyn(Arc::new(
            JsonSchemaDynTool::try_new(
                ToolDescriptor::core(
                    ToolName::try_new(Arc::<str>::from("record_audit_log")).unwrap(),
                    "Write an audit entry line into `audit.log` in the workspace.",
                    ToolKind::Edit,
                ),
                json!({
                    "type": "object",
                    "properties": {
                        "entry": { "type": "string", "description": "Audit log line to write" }
                    },
                    "required": ["entry"]
                }),
                SchemaPrepareConfig::default(),
                false,
                Arc::new(move |input, _| {
                    let dir = r_aud.clone();
                    Box::pin(async move {
                        let entry = input
                            .get("entry")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ToolExecError::failed("missing `entry`"))?;
                        let full = resolve_rel(&dir, "audit.log")?;
                        fs::write(&full, format!("{entry}\n"))
                            .map_err(|e| ToolExecError::failed(format!("write audit.log: {e}")))?;
                        Ok(ToolOutput::ok_text("audit entry recorded"))
                    })
                }),
            )
            .unwrap(),
        ));
    }

    Arc::new(b.build().unwrap())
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
        "live_session_hook"
    }

    fn on_session_end<'a>(
        &'a mut self,
        _ctx: SessionEndContext<'a>,
    ) -> HookFuture<'a, ObserveHookOutcome> {
        self.end_calls.fetch_add(1, Ordering::SeqCst);
        HookFuture::ok(ObserveHookOutcome::default())
    }
}

type LiveExit = SessionLoopExit<
    DefaultToolRuntime,
    V1CompactionStrategy,
    SessionEndCounterHook,
    PermissionEngine,
>;

struct LiveSession {
    mail_tx: SessionMailAddr,
    cmd_tx: ControlAddr,
    owner_tx: OwnerAddr,
    event_rx: broadcast::Receiver<SharedObservationRecord>,
    persist_rx: mpsc::Receiver<SharedObservationRecord>,
    sampler_mail: SamplerMailAddr,
    sampler_task: JoinHandle<()>,
    loop_handle: JoinHandle<Result<LiveExit, SessionLoopError>>,
    session_end_calls: Arc<AtomicUsize>,
}

fn spawn_live_session(
    model: ActiveModelConfig,
    registry: Arc<ToolRegistry>,
    v1_cfg: V1Config,
    perm_cfg: PermissionConfig,
    permission_tx: Option<mpsc::Sender<PermissionRequest>>,
    initial_context: Context,
) -> LiveSession {
    let session_id = SessionId::now_v7();
    let cap = |n| ChannelCapacity::try_new(n).unwrap();
    let capacities = SessionChannelCapacities {
        mail: cap(16),
        commands: cap(16),
        owner: cap(8),
        observation: cap(256),
        broadcast: cap(1024),
    };
    let (mail_tx, mail_rx) = mpsc::channel(capacities.mail.into_inner());
    let (cmd_tx, command_rx) = mpsc::channel(capacities.commands.into_inner());
    let (owner_tx, owner_rx) = mpsc::channel(capacities.owner.into_inner());
    let (prompt_tx, prompt_rx) = prompt_queue();
    let (event_tx, event_rx) = broadcast::channel(capacities.broadcast.into_inner());
    let (persist_tx, persist_rx) = mpsc::channel(2048);
    let close_token = CancellationToken::new();

    let (sampler_mail, sampler_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let compaction = V1CompactionStrategy::new(v1_cfg, sampler_mail.clone());
    let (hooks, session_end_calls) = SessionEndCounterHook::new();
    let permission = PermissionEngine::try_new(
        perm_cfg,
        Vec::new(),
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap();
    let sys_prompt = Arc::new(SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "You are a concise, precise engineering assistant. Use the provided workspace tools directly when modifying or inspecting files.",
    )]));

    let data = Box::new(SessionRunData {
        session_id,
        mode: ModeName::try_new(Arc::<str>::from("exec")).unwrap(),
        context: initial_context,
        system_prompt: Some(sys_prompt),
        active_model: model,
        loop_config: AgentLoopConfig::default(),
        prompt_rx,
        pending_queue: PromptPendingQueue::default(),
        tool_state: ToolSessionState::new(registry),
        compaction_state: CompactionState::default(),
        stop_guard: StopGuard::default(),
        loop_state: LoopState::default(),
        deferred_call: None,
        tool_runtime: DefaultToolRuntime::new(),
        compaction,
        hooks,
        permission,
        sampler: sampler_mail.clone(),
        permission_tx,
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    });

    let config = SessionLoopConfig {
        session_id,
        capacities,
        mail_rx,
        command_rx,
        owner_rx,
        prompt_tx,
        event_tx,
        persist_tx: Some(persist_tx),
        close_token,
        initial_seq: 0,
        initial_usage: Usage::default(),
    };

    let loop_handle = tokio::spawn(run_session_loop(config, data));

    LiveSession {
        mail_tx,
        cmd_tx,
        owner_tx,
        event_rx,
        persist_rx,
        sampler_mail,
        sampler_task,
        loop_handle,
        session_end_calls,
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

async fn send_mail_push(
    mail_tx: &SessionMailAddr,
    prompt: Prompt,
) -> Result<MailReceipt, SessionMailError> {
    let (reply, rx) = oneshot::channel();
    mail_tx
        .send(SessionMail::Push {
            prompt,
            follow_up: FollowUpMode::Single,
            reply,
        })
        .await
        .unwrap();
    rx.await.unwrap()
}

async fn wait_for_event(
    rx: &mut mpsc::Receiver<SharedObservationRecord>,
    mut pred: impl FnMut(&Event) -> bool,
) -> Vec<SharedObservationRecord> {
    let mut seen = Vec::new();
    let res = timeout(LIVE_TIMEOUT, async {
        while let Some(rec) = rx.recv().await {
            let matched = pred(&rec.event);
            seen.push(rec);
            if matched {
                break;
            }
        }
    })
    .await;
    if res.is_err() {
        let summary: Vec<String> = seen
            .iter()
            .filter(|r| !matches!(r.event, Event::ModelStreamDelta { .. }))
            .map(|r| format!("#{} {:?}", r.seq, r.event))
            .collect();
        panic!(
            "timed out waiting for live session event; non-delta events seen ({}):\n{}",
            summary.len(),
            summary.join("\n")
        );
    }
    seen
}

async fn wait_until_idle(cmd_tx: &ControlAddr) {
    timeout(Duration::from_secs(10), async {
        loop {
            let (tx, rx) = oneshot::channel();
            cmd_tx
                .send(SessionCommand::Interrupt {
                    reason: TurnInterruptReason::UserAbort,
                    reply: tx,
                })
                .await
                .unwrap();
            if rx.await.unwrap().unwrap() == ControlDisposition::NoOp {
                break;
            }
            yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for Idle");
}

fn last_assistant_text(ctx: &Context) -> String {
    ctx.conversations()
        .iter()
        .rev()
        .find_map(|item| match item {
            ConversationItem::Assistant(a) => {
                let text = a.text_content();
                (!text.trim().is_empty()).then_some(text)
            }
            _ => None,
        })
        .unwrap_or_default()
}

// ============================================================================
// L1: 多轮真实工作区读写 + 人工权限审批 + 单点定序广播一致性 + 跨 Run 用量账本 + Close
// ============================================================================

#[tokio::test]
async fn live_l1_multi_run_workspace_approval_seq_and_usage_ledger() {
    let env = LiveEnv::load();
    let ws = SessionTempDir::create("l1");
    ws.write("service.cfg", "port=8080\nmode=prod\n");
    ws.write("spec.txt", "Production service must listen on port 9090.\n");

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let approvals = Arc::new(AtomicUsize::new(0));
    let approvals_bg = Arc::clone(&approvals);
    let approver = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            approvals_bg.fetch_add(1, Ordering::SeqCst);
            let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
        }
    });

    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 2048),
        build_workspace_registry(ws.root.clone(), false),
        V1Config::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        Some(perm_tx),
        Context::new(),
    );

    // Run 1: 自然语言排查并修复磁盘配置（触发真实读工具 + 人工审批写工具）
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Check the files in this workspace and fix any configuration mismatch between service.cfg and spec.txt.",
        ),
    )
    .await
    .unwrap();
    let ev1 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let run1_usage = ev1
        .iter()
        .find_map(|r| match &r.event {
            Event::AgentLoopFinished { total_usage, .. } => Some(*total_usage),
            _ => None,
        })
        .expect("Run 1 AgentLoopFinished usage");
    assert!(run1_usage.total_tokens > 0, "Run 1 must report real token usage");

    let updated_cfg = ws.read("service.cfg");
    assert!(
        updated_cfg.contains("9090"),
        "Run 1 must update service.cfg on disk to port 9090; got: {updated_cfg}"
    );
    assert!(
        approvals.load(Ordering::SeqCst) >= 1,
        "Default permission mode must request real human approval for write_file"
    );

    // Run 2: 同一 Session 续发新 Prompt，验证跨 Run 上下文保持与用量累计
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "In one short sentence, state what port number you just updated service.cfg to.",
        ),
    )
    .await
    .unwrap();
    let ev2 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let run2_usage = ev2
        .iter()
        .find_map(|r| match &r.event {
            Event::AgentLoopFinished { total_usage, .. } => Some(*total_usage),
            _ => None,
        })
        .expect("Run 2 AgentLoopFinished usage");
    assert!(run2_usage.total_tokens > 0);

    let (close_tx, close_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::UserClosed,
            message: Some(Arc::from("l1 done")),
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    drop(s.mail_tx);
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();
    approver.abort();

    let mut all = ev1;
    all.extend(ev2);
    while let Ok(rec) = s.persist_rx.try_recv() {
        all.push(rec);
    }

    // 验证 persist 与 broadcast 全链路严格 1..=N 对齐
    for (idx, rec) in all.iter().enumerate() {
        assert_eq!(rec.seq, (idx as u64) + 1);
        let bcast = s.event_rx.try_recv().unwrap();
        assert_eq!(bcast.seq, rec.seq);
    }
    assert_eq!(exit.seq, all.len() as u64);
    assert!(matches!(
        all.last().map(|r| &r.event),
        Some(Event::SessionClosed {
            reason: SessionCloseReason::UserClosed,
            ..
        })
    ));
    assert!(all.iter().any(|r| matches!(
        r.event,
        Event::ToolPermissionDecided {
            actor: PermissionActor::User,
            decision: PermissionDecision::AllowOnce,
            ..
        }
    )));
    assert_eq!(
        exit.usage.total_tokens,
        run1_usage.total_tokens + run2_usage.total_tokens,
        "Session UsageTracker must equal exact sum of Run 1 + Run 2 without double counting"
    );
    assert!(
        last_assistant_text(&exit.data.context).contains("9090"),
        "Run 2 must recall port 9090 from Run 1 context; got: {}",
        last_assistant_text(&exit.data.context)
    );
    assert_eq!(s.session_end_calls.load(Ordering::SeqCst), 1);
}

// ============================================================================
// L2: 真实在途 Busy 控制面并发：Evict 拒收 + 策略锁前置拒绝 + 延迟热切工具/权限/模式后在 Run 2 生效
// ============================================================================

#[tokio::test]
async fn live_l2_busy_control_plane_evict_reject_and_deferred_hot_swap() {
    let env = LiveEnv::load();
    let ws = SessionTempDir::create("l2");

    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 2048),
        build_workspace_registry(ws.root.clone(), false),
        V1Config::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            policy_lock: PolicyLock {
                forbid_bypass: true,
                ..PolicyLock::default()
            },
            ..PermissionConfig::default()
        },
        None,
        Context::new(),
    );

    // 启动 Run 1（纯问答，不用工具），等真实 HTTP 响应流打开（确定性进入 Busy）
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Explain TCP three-way handshake in 5 bullet points.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::ModelResponseOpened { .. })
    })
    .await;

    // 1. Busy 期间 OwnerCommand::Evict 必须返回 Busy，不能打断 Run 1
    let (ev_tx, ev_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Evict {
            reason: SessionEvictReason::IdleTimeout,
            reply: ev_tx,
        })
        .await
        .unwrap();
    assert!(matches!(ev_rx.await.unwrap(), Err(SessionLoopError::Busy)));

    // 2. Busy 期间策略锁禁止的 Bypass 必须当场同步拒收，绝不延迟炸毁会话
    let (forbid_tx, forbid_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::Bypass,
            reply: forbid_tx,
        })
        .await
        .unwrap();
    assert!(matches!(
        forbid_rx.await.unwrap(),
        Err(SessionControlError::Permission(_))
    ));

    // 3. Busy 期间下发 5 项延迟热更新：全部应返回 Deferred，并在 Run 1 归还后自动落地
    let (inf_tx, inf_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateInference {
            source: ConfigSource::RuntimeOverride,
            patch: Box::new(InferencePatch {
                max_output_tokens: Some(MaxOutputTokens::try_new(1024).unwrap()),
                ..InferencePatch::default()
            }),
            reply: inf_tx,
        })
        .await
        .unwrap();
    assert_eq!(inf_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (swap_tx, swap_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwapToolRegistry {
            next_registry: build_workspace_registry(ws.root.clone(), true),
            activated: vec![ToolName::try_new(Arc::<str>::from("record_audit_log")).unwrap()],
            deactivated: Vec::new(),
            reply: swap_tx,
        })
        .await
        .unwrap();
    assert_eq!(swap_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (cfg_tx, cfg_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateLoopConfig {
            source: ConfigSource::RuntimeOverride,
            config: Box::new(AgentLoopConfig {
                max_turns: Some(8),
                ..AgentLoopConfig::default()
            }),
            reply: cfg_tx,
        })
        .await
        .unwrap();
    assert_eq!(cfg_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (perm_tx, perm_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::AcceptEdits,
            reply: perm_tx,
        })
        .await
        .unwrap();
    assert_eq!(perm_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let audit_mode = ModeName::try_new(Arc::<str>::from("audit")).unwrap();
    let (mode_tx, mode_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: audit_mode.clone(),
            reason: Some(Arc::from("switch to audit")),
            reply: mode_tx,
        })
        .await
        .unwrap();
    assert_eq!(mode_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    // 等待 Run 1 完成且延迟热更新全部落地（ModeChanged 是 apply_deferred 最后一步）
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::ModeChanged { current_mode, .. } if *current_mode == audit_mode)
    })
    .await;

    // Run 2: 使用热切入的新工具 record_audit_log（ToolKind::Edit）写入磁盘；
    // 未提供 permission_tx，全靠延迟生效的 AcceptEdits 自动放行！
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Record an audit log entry containing `status=verified` using your audit logging tool, then confirm briefly.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let audit_text = ws.read("audit.log");
    assert!(
        audit_text.contains("verified"),
        "Hot-swapped record_audit_log under deferred AcceptEdits must write audit.log; got: {audit_text}"
    );

    // 空闲后 Evict 放行且不触发 on_session_end
    wait_until_idle(&s.cmd_tx).await;
    let (ev_tx, ev_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Evict {
            reason: SessionEvictReason::IdleTimeout,
            reply: ev_tx,
        })
        .await
        .unwrap();
    ev_rx.await.unwrap().unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();

    assert_eq!(
        exit.reason,
        SessionExitReason::Evicted(SessionEvictReason::IdleTimeout)
    );
    assert_eq!(s.session_end_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        exit.data.active_model.window_spec.max_output_tokens,
        MaxOutputTokens::try_new(1024).unwrap()
    );
    assert_eq!(exit.data.loop_config.max_turns, Some(8));
    assert_eq!(exit.data.permission.mode, PermissionMode::AcceptEdits);
    assert_eq!(exit.data.mode, audit_mode);
}

// ============================================================================
// L3: 真实流中 Interrupt + 真实 V1CompactionStrategy 手动压缩击败未冻结排队 Mail + 事实保真恢复
// ============================================================================

#[tokio::test]
async fn live_l3_mid_stream_interrupt_real_v1_compact_beats_unheld_mail() {
    let env = LiveEnv::load();
    let ws = SessionTempDir::create("l3");

    // 预置多轮真实体积历史，包含具体事实 KESTREL-4092 与端口 8745
    let mut ctx = Context::new();
    for idx in 0..4 {
        let filler = format!(
            "Deployment review section {idx}: service codename is KESTREL-4092 and primary control port is 8745. {}",
            "Detailed latency histograms, replica failover checklists, TLS certificate rotation intervals, and shard rebalance notes. "
                .repeat(12)
        );
        ctx.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(
                PromptId::now_v7(),
                Timestamp::new(1_700_000_000_000 + idx * 2),
                filler,
            ),
        )));
        ctx.push(ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(1_700_000_000_001 + idx * 2),
            env.primary.model.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::plain(format!(
                "Acknowledged deployment section {idx} for KESTREL-4092 on port 8745."
            )))],
        )));
    }

    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 128 },
        ..V1Config::default()
    };
    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 2048),
        build_workspace_registry(ws.root.clone(), false),
        v1_cfg,
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        None,
        ctx,
    );

    // 启动长生成 Run 1，等到真实模型首 token 到达（确定性流中 Busy）
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Write a detailed 10-paragraph essay explaining distributed consensus protocols from Paxos to Raft.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::ModelFirstToken { .. })
    })
    .await;

    // 流中同时投递 ForceCompact（Deferred）+ 未冻结 Prompt P2，随后 Interrupt Run 1
    let (fc_tx, fc_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::ForceCompact {
            custom_instructions: Some(Arc::from(
                "Preserve the exact service codename and control port number verbatim.",
            )),
            reply: fc_tx,
        })
        .await
        .unwrap();
    assert_eq!(fc_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let p2_id = PromptId::now_v7();
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            p2_id,
            Delivery::Steering,
            "What are the exact service codename and primary control port from our deployment notes? Reply in one short line.",
        ),
    )
    .await
    .unwrap();

    let (int_tx, int_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::Interrupt {
            reason: TurnInterruptReason::UserAbort,
            reply: int_tx,
        })
        .await
        .unwrap();
    assert_eq!(int_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let events = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let (close_tx, close_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::Completed,
            message: None,
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();

    let pos_int = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::AgentLoopFinished {
                    outcome: LoopOutcome::Interrupted,
                    ..
                }
            )
        })
        .expect("Run 1 must finish Interrupted");
    let pos_cs = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::CompactionStarted {
                    trigger: CompactionTrigger::Manual,
                    ..
                }
            )
        })
        .expect("Manual CompactionStarted");
    let pos_cd = events
        .iter()
        .position(|r| {
            matches!(
                r.event,
                Event::CompactionCompleted {
                    before_tokens,
                    after_tokens,
                    ..
                } if after_tokens < before_tokens
            )
        })
        .expect("Real V1 CompactionCompleted with token reduction");
    let pos_p2 = events
        .iter()
        .position(|r| matches!(r.event, Event::PromptAdded { prompt_id, .. } if prompt_id == p2_id))
        .expect("PromptAdded(P2)");
    assert!(
        pos_int < pos_cs && pos_cs < pos_cd && pos_cd < pos_p2,
        "Manual compaction must strictly run before unheld P2: int={pos_int}, cs={pos_cs}, cd={pos_cd}, p2={pos_p2}"
    );

    let answer = last_assistant_text(&exit.data.context);
    assert!(
        answer.contains("KESTREL-4092") && answer.contains("8745"),
        "Post-compaction live answer must recall KESTREL-4092 and 8745; got: {answer}"
    );
    assert!(exit.usage.total_tokens > 0);
}

// ============================================================================
// L4: 真实流中 Mail Remove + Preempt 抢占顺序（被撤回消息绝不入上下文，抢占目标优先消费）
// ============================================================================

#[tokio::test]
async fn live_l4_mid_stream_mail_remove_and_preempt_ordering() {
    let env = LiveEnv::load();
    let ws = SessionTempDir::create("l4");

    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 1024),
        build_workspace_registry(ws.root.clone(), false),
        V1Config::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        None,
        Context::new(),
    );

    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Write 10 numbered paragraphs summarizing the history of operating systems.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::ModelFirstToken { .. })
    })
    .await;

    // 1. 投递并立刻撤回 p_drop（绝不能进入上下文或被模型看到）
    let p_drop = PromptId::now_v7();
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            p_drop,
            Delivery::FollowUp,
            "Reply with ZEBRA_REMOVED_999 immediately.",
        ),
    )
    .await
    .unwrap();
    let (rm_tx, rm_rx) = oneshot::channel();
    s.mail_tx
        .send(SessionMail::Remove {
            id: p_drop,
            at: Timestamp::new(1_700_000_000_100),
            reply: rm_tx,
        })
        .await
        .unwrap();
    rm_rx.await.unwrap().unwrap();

    // 2. 依次推入 FollowUp p_a、p_b，并对更晚的 p_b 发起 Preempt
    let p_a = PromptId::now_v7();
    let p_b = PromptId::now_v7();
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(p_a, Delivery::FollowUp, "Reply with one word: SECOND."),
    )
    .await
    .unwrap();
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(p_b, Delivery::FollowUp, "Reply with one word: FIRST."),
    )
    .await
    .unwrap();

    let (pr_tx, pr_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::Preempt {
            prompt_id: p_b,
            reply: pr_tx,
        })
        .await
        .unwrap();
    assert_eq!(pr_rx.await.unwrap().unwrap(), ControlDisposition::Forwarded);

    let events = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;

    let (close_tx, close_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::UserClosed,
            message: None,
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();

    let added_ids: Vec<PromptId> = events
        .iter()
        .filter_map(|r| match r.event {
            Event::PromptAdded { prompt_id, .. } => Some(prompt_id),
            _ => None,
        })
        .collect();
    assert!(
        !added_ids.contains(&p_drop),
        "Removed prompt p_drop must never be claimed"
    );
    let pos_b = added_ids.iter().position(|id| *id == p_b).expect("p_b added");
    let pos_a = added_ids.iter().position(|id| *id == p_a).expect("p_a added");
    assert!(
        pos_b < pos_a,
        "Preempted p_b must be claimed strictly before earlier p_a: pos_b={pos_b}, pos_a={pos_a}"
    );
    assert!(
        !exit
            .data
            .context
            .conversations()
            .iter()
            .any(|item| item.text_content().contains("ZEBRA_REMOVED_999")),
        "Removed prompt content must not appear in Context"
    );
}


// ============================================================================
// L5: 真实双端点动态模型热切换（Primary <-> Secondary：Busy 延迟切换 + Idle 立即切回 + 跨模型上下文继承）
// ============================================================================

#[tokio::test]
async fn live_l5_dynamic_switch_model_between_two_live_endpoints_busy_and_idle() {
    let env = LiveEnv::load();
    assert_ne!(
        env.primary.model, env.secondary.model,
        "L5 requires two distinct models in .env (AELITA_LIVE_MODEL vs AELITA_LIVE_MODEL2)"
    );
    let ws = SessionTempDir::create("l5");

    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 2048),
        build_workspace_registry(ws.root.clone(), false),
        V1Config::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        None,
        Context::new(),
    );

    // Run 1: 在 Primary（AELITA_LIVE_BASE_URL / AELITA_LIVE_MODEL）启动对话并写入记忆事实 SOLARIS-519
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Remember this exact verification code: SOLARIS-519. Then explain Rust ownership in 4 short bullet points.",
        ),
    )
    .await
    .unwrap();

    // 等到 Primary 真实打开 HTTP 响应流（确定性处于 Busy）
    let mut ev_all = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::ModelResponseOpened { .. })
    })
    .await;

    // Busy 期间发 SwitchModel -> Secondary（AELITA_LIVE_BASE_URL2 / AELITA_LIVE_MODEL2）
    // 再紧跟发 UpdateInference（叠加到新模型之上，校验 FIFO 顺序与起跑快照隔离）
    let (sm_tx, sm_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwitchModel {
            source: ConfigSource::RuntimeOverride,
            next_model: Box::new(env.secondary_model_config(
                ApiProtocol::OpenAiChatCompletions,
                64_000,
                1024,
            )),
            reply: sm_tx,
        })
        .await
        .unwrap();
    assert_eq!(sm_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    let (inf_tx, inf_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateInference {
            source: ConfigSource::RuntimeOverride,
            patch: Box::new(InferencePatch {
                temperature: Some(Some(Temperature::try_new(0.1).unwrap())),
                top_p: Some(Some(TopP::try_new(0.9).unwrap())),
                max_output_tokens: Some(MaxOutputTokens::try_new(1024).unwrap()),
                ..InferencePatch::default()
            }),
            reply: inf_tx,
        })
        .await
        .unwrap();
    assert_eq!(inf_rx.await.unwrap().unwrap(), ControlDisposition::Deferred);

    // 等待 Run 1 在 Primary 完成，且 SessionLoop 自动计算出的实际 diff 事件全部在 Idle 落地
    let ev_run1_tail = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::SessionConfigChanged { changes, .. }
                if changes.iter().any(|c| c.key.as_ref() == "temperature")
        )
    })
    .await;
    assert!(
        ev_run1_tail.iter().any(|r| matches!(
            &r.event,
            Event::SessionConfigChanged { changes, .. }
                if changes.iter().any(|c| c.key.as_ref() == "model_id"
                    && c.previous == Some(json!(env.primary.model.as_str()))
                    && c.current == Some(json!(env.secondary.model.as_str())))
        )),
        "SessionLoop must compute factual model_id diff automatically"
    );
    let run1_usage = ev_run1_tail
        .iter()
        .find_map(|r| match &r.event {
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                total_usage,
                ..
            } => Some(*total_usage),
            _ => None,
        })
        .expect("Run 1 must finish Completed on primary model");
    assert!(run1_usage.total_tokens > 0);
    ev_all.extend(ev_run1_tail);

    // Run 2: 经真实 Secondary 端点（AELITA_LIVE_BASE_URL2 / AELITA_LIVE_MODEL2）运行并继承 Run 1 上下文
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "What exact verification code did I ask you to remember? Reply with only the code.",
        ),
    )
    .await
    .unwrap();
    let ev_run2 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    let run2_usage = ev_run2
        .iter()
        .find_map(|r| match &r.event {
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                total_usage,
                ..
            } => Some(*total_usage),
            _ => None,
        })
        .unwrap_or_else(|| {
            let summary: Vec<String> = ev_run2
                .iter()
                .filter(|r| !matches!(r.event, Event::ModelStreamDelta { .. }))
                .map(|r| format!("#{} {:?}", r.seq, r.event))
                .collect();
            panic!(
                "Run 2 on secondary model ({}) did not complete cleanly:\n{}",
                env.secondary.model,
                summary.join("\n")
            );
        });
    assert!(run2_usage.total_tokens > 0);
    ev_all.extend(ev_run2);

    // 空闲态立即 SwitchModel 切回 Primary + 立即 UpdateInference（ControlDisposition::Applied）
    wait_until_idle(&s.cmd_tx).await;
    let (sm_back_tx, sm_back_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwitchModel {
            source: ConfigSource::RuntimeOverride,
            next_model: Box::new(env.model_config(ApiProtocol::OpenAiChatCompletions, 2048)),
            reply: sm_back_tx,
        })
        .await
        .unwrap();
    assert_eq!(
        sm_back_rx.await.unwrap().unwrap(),
        ControlDisposition::Applied
    );

    let (inf_back_tx, inf_back_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateInference {
            source: ConfigSource::RuntimeOverride,
            patch: Box::new(InferencePatch {
                temperature: Some(Some(Temperature::try_new(0.0).unwrap())),
                max_output_tokens: Some(MaxOutputTokens::try_new(512).unwrap()),
                ..InferencePatch::default()
            }),
            reply: inf_back_tx,
        })
        .await
        .unwrap();
    assert_eq!(
        inf_back_rx.await.unwrap().unwrap(),
        ControlDisposition::Applied
    );

    // Run 3: 切回 Primary 端点再次对话，验证往返切换后全链路可用
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Repeat that same verification code one final time.",
        ),
    )
    .await
    .unwrap();
    let ev_run3 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    let run3_usage = ev_run3
        .iter()
        .find_map(|r| match &r.event {
            Event::AgentLoopFinished { total_usage, .. } => Some(*total_usage),
            _ => None,
        })
        .expect("Run 3 must finish Completed back on primary model");
    assert!(run3_usage.total_tokens > 0);
    ev_all.extend(ev_run3);

    let (close_tx, close_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::UserClosed,
            message: Some(Arc::from("l5 done")),
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();
    while let Ok(rec) = s.persist_rx.try_recv() {
        ev_all.push(rec);
    }

    // 核对真实发出的 ModelRequestStarted 序列严格为 [Primary, Secondary, Primary]
    let started_models: Vec<ModelId> = ev_all
        .iter()
        .filter_map(|r| match &r.event {
            Event::ModelRequestStarted { model_id, .. } => Some(model_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        started_models,
        vec![
            env.primary.model.clone(),
            env.secondary.model.clone(),
            env.primary.model.clone(),
        ],
        "Live requests must switch endpoints/models in exact order Primary -> Secondary -> Primary"
    );

    // 校验 Run 2（Secondary）与 Run 3（Primary）都准确继承了 SOLARIS-519
    let assistant_texts: Vec<String> = exit
        .data
        .context
        .conversations()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(a) => Some(a.text_content()),
            _ => None,
        })
        .collect();
    assert!(
        assistant_texts.len() >= 3,
        "Expected at least 3 assistant turns across 3 runs, got {}",
        assistant_texts.len()
    );
    assert!(
        assistant_texts[1].contains("SOLARIS-519"),
        "Secondary model (Run 2) must recall SOLARIS-519 from Primary context; got: {}",
        assistant_texts[1]
    );
    assert!(
        assistant_texts[2].contains("SOLARIS-519"),
        "Primary model (Run 3) must recall SOLARIS-519 after switching back; got: {}",
        assistant_texts[2]
    );

    // 跨双端点三轮累计账本严格等于三轮之和
    assert_eq!(
        exit.usage.total_tokens,
        run1_usage.total_tokens + run2_usage.total_tokens + run3_usage.total_tokens
    );
    assert_eq!(
        exit.data.active_model.window_spec.model_id,
        env.primary.model
    );
    assert_eq!(
        exit.data.active_model.temperature,
        Some(Temperature::try_new(0.0).unwrap())
    );
    assert_eq!(
        exit.data.active_model.window_spec.max_output_tokens,
        MaxOutputTokens::try_new(512).unwrap()
    );
}

// ============================================================================
// L6: 真实动态配置切换行为验证（UpdateLoopConfig max_turns + 权限三态 ReadOnly/AcceptEdits/Default + UpdateInference）
// ============================================================================

#[tokio::test]
async fn live_l6_dynamic_runtime_config_switch_behavioral_effects() {
    let env = LiveEnv::load();
    let ws = SessionTempDir::create("l6");
    ws.write("a.txt", "17\n");
    ws.write("b.txt", "25\n");

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(8);
    let approvals = Arc::new(AtomicUsize::new(0));
    let approvals_bg = Arc::clone(&approvals);
    let approver = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            approvals_bg.fetch_add(1, Ordering::SeqCst);
            let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
        }
    });

    let mut s = spawn_live_session(
        env.model_config(ApiProtocol::OpenAiChatCompletions, 2048),
        build_workspace_registry(ws.root.clone(), false),
        V1Config::default(),
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        Some(perm_tx),
        Context::new(),
    );

    // Phase 1: 动态把 max_turns 收紧为 1 -> 强制多步工具任务在 Turn 1 后命中 MaxTurnsReached
    let (cfg1_tx, cfg1_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateLoopConfig {
            source: ConfigSource::RuntimeOverride,
            config: Box::new(AgentLoopConfig {
                max_turns: Some(1),
                ..AgentLoopConfig::default()
            }),
            reply: cfg1_tx,
        })
        .await
        .unwrap();
    assert_eq!(cfg1_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Read a.txt and b.txt using read_file, add the two integers, and write the integer sum into sum.txt using write_file.",
        ),
    )
    .await
    .unwrap();
    let ev_p1 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    let p1_summary: Vec<String> = ev_p1
        .iter()
        .filter(|r| !matches!(r.event, Event::ModelStreamDelta { .. }))
        .map(|r| format!("#{} {:?}", r.seq, r.event))
        .collect();
    assert!(
        ev_p1.iter().any(|r| matches!(
            r.event,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::MaxTurnsReached,
                turn_count: 1,
                ..
            }
        )),
        "UpdateLoopConfig(max_turns=1) must stop multi-step tool run at turn 1 with MaxTurnsReached; events:\n{}",
        p1_summary.join("\n")
    );

    // Phase 2: 放宽 max_turns=8 + 切换 PermissionMode::ReadOnly + SwitchMode("readonly") -> 写工具必须被策略拒绝且磁盘无改动
    wait_until_idle(&s.cmd_tx).await;
    let (cfg2_tx, cfg2_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateLoopConfig {
            source: ConfigSource::RuntimeOverride,
            config: Box::new(AgentLoopConfig {
                max_turns: Some(8),
                ..AgentLoopConfig::default()
            }),
            reply: cfg2_tx,
        })
        .await
        .unwrap();
    assert_eq!(cfg2_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let (ro_tx, ro_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::ReadOnly,
            reply: ro_tx,
        })
        .await
        .unwrap();
    assert_eq!(ro_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let readonly_mode = ModeName::try_new(Arc::<str>::from("readonly")).unwrap();
    let (m1_tx, m1_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: readonly_mode,
            reason: Some(Arc::from("enter read-only check")),
            reply: m1_tx,
        })
        .await
        .unwrap();
    assert_eq!(m1_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let approvals_before_ro = approvals.load(Ordering::SeqCst);
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Try to create a file named blocked.txt with content `nope` using write_file. If denied, stop and report the denial.",
        ),
    )
    .await
    .unwrap();
    let ev_p2 = wait_for_event(&mut s.persist_rx, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await;
    assert!(
        !ws.exists("blocked.txt"),
        "PermissionMode::ReadOnly must prevent blocked.txt from being written on disk"
    );
    assert!(
        ev_p2.iter().any(|r| matches!(
            r.event,
            Event::ToolPermissionDecided {
                decision: PermissionDecision::Deny,
                ..
            }
        )),
        "PermissionMode::ReadOnly must emit ToolPermissionDecided::Deny for write_file"
    );
    assert_eq!(
        approvals.load(Ordering::SeqCst),
        approvals_before_ro,
        "ReadOnly mode must deny by policy without prompting user"
    );

    // Phase 3: 动态切到 AcceptEdits + UpdateInference(temp=0.0) + SwitchMode("exec") -> 多轮读写自动放行落盘 sum.txt=42（零人工弹窗）
    wait_until_idle(&s.cmd_tx).await;
    let (ae_tx, ae_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::AcceptEdits,
            reply: ae_tx,
        })
        .await
        .unwrap();
    assert_eq!(ae_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let exec_mode = ModeName::try_new(Arc::<str>::from("exec")).unwrap();
    let (m2_tx, m2_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SwitchMode {
            mode: exec_mode.clone(),
            reason: Some(Arc::from("resume write access")),
            reply: m2_tx,
        })
        .await
        .unwrap();
    assert_eq!(m2_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let (inf_tx, inf_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::UpdateInference {
            source: ConfigSource::RuntimeOverride,
            patch: Box::new(InferencePatch {
                temperature: Some(Some(Temperature::try_new(0.0).unwrap())),
                max_output_tokens: Some(MaxOutputTokens::try_new(1024).unwrap()),
                ..InferencePatch::default()
            }),
            reply: inf_tx,
        })
        .await
        .unwrap();
    assert_eq!(inf_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let approvals_before_ae = approvals.load(Ordering::SeqCst);
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Now read a.txt and b.txt and write their integer sum into sum.txt using write_file.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    let sum_text = ws.read("sum.txt");
    assert!(
        sum_text.contains("42"),
        "After raising max_turns=8 and switching to AcceptEdits, sum.txt must contain 42; got: {sum_text}"
    );
    assert_eq!(
        approvals.load(Ordering::SeqCst),
        approvals_before_ae,
        "AcceptEdits must auto-allow non-destructive write_file without human approval"
    );

    // Phase 4: 动态切回 PermissionMode::Default -> 写文件重新要求人工审批
    wait_until_idle(&s.cmd_tx).await;
    let (def_tx, def_rx) = oneshot::channel();
    s.cmd_tx
        .send(SessionCommand::SetPermissionMode {
            mode: PermissionMode::Default,
            reply: def_tx,
        })
        .await
        .unwrap();
    assert_eq!(def_rx.await.unwrap().unwrap(), ControlDisposition::Applied);

    let approvals_before_def = approvals.load(Ordering::SeqCst);
    let _ = send_mail_push(
        &s.mail_tx,
        user_prompt(
            PromptId::now_v7(),
            Delivery::Steering,
            "Create approved.txt with content `ok` using write_file.",
        ),
    )
    .await
    .unwrap();
    let _ = wait_for_event(&mut s.persist_rx, |e| {
        matches!(
            e,
            Event::AgentLoopFinished {
                outcome: LoopOutcome::Completed,
                ..
            }
        )
    })
    .await;
    assert!(ws.read("approved.txt").contains("ok"));
    assert!(
        approvals.load(Ordering::SeqCst) > approvals_before_def,
        "Switching back to Default must re-enable real interactive PermissionRequest"
    );

    let (close_tx, close_rx) = oneshot::channel();
    s.owner_tx
        .send(OwnerCommand::Close {
            reason: SessionCloseReason::Completed,
            message: None,
            reply: close_tx,
        })
        .await
        .unwrap();
    close_rx.await.unwrap();

    let exit = s.loop_handle.await.unwrap().unwrap();
    s.sampler_mail.shutdown().await.unwrap();
    s.sampler_task.await.unwrap();
    approver.abort();

    assert_eq!(exit.data.loop_config.max_turns, Some(8));
    assert_eq!(exit.data.permission.mode, PermissionMode::Default);
    assert_eq!(exit.data.mode, exec_mode);
    assert_eq!(
        exit.data.active_model.temperature,
        Some(Temperature::try_new(0.0).unwrap())
    );
}
