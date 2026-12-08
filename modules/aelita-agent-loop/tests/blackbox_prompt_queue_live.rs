//! `aelita-agent-loop` 纯黑盒真实模型测试：
//! - 仅调用 `aelita_agent_loop` 公开接口（不经过 `aelita-session`，零 Mock）；
//! - 直连 `.env` 或环境变量指定的真实 LLM 模型（`AELITA_LIVE_BASE_URL` / `AELITA_LIVE_API_KEY` / `AELITA_LIVE_MODEL`）；
//! - 所有输入均以真实用户身份（`PromptSource::User` / `TrustLevel::Human`）纯文本提示词经 `prompt_queue` 发送；
//! - `Context` 初始为空，不直接写入上下文，不使用 `SystemInjection`，不通过控制通道注入人工指令。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::let_underscore_must_use
)]
#![deny(clippy::indexing_slicing)]

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::slice;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, PromptQueueReceiver, PromptQueueSender, QueueRecord,
    prompt_queue,
};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, LoopControlReceiver, LoopControlSender, LoopDeps, LoopEnd,
    LoopIo, LoopState, RequestPath, loop_control_channel, run_agent_loop,
};
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{Event, LoopOutcome, Observation, observation_channel};
use aelita_hooks::{HookChain, StopGuard};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionConfig, PermissionEngine, PermissionRequest,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, RequestOptions,
    SamplerActor, SamplerActorConfig, SamplerMailAddr, SecretToken, TimeoutConfig,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolDescriptor,
    ToolExecError, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolSessionState,
};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{AssistantItem, Context, ConversationItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl, MaxOutputTokens, ModelId, PromptId, SessionId,
    Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const LIVE_RUN_TIMEOUT: Duration = Duration::from_secs(180);

struct LiveEndpointConfig {
    base_url: String,
    api_key: String,
    model: ModelId,
    protocol: ApiProtocol,
}

impl LiveEndpointConfig {
    fn load() -> Self {
        let mut dotenv_map = HashMap::new();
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
                    let key = k.trim().to_owned();
                    let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                    dotenv_map.insert(key, val);
                }
            }
        }

        let read_optional = |name: &str| -> Option<String> {
            match env::var(name) {
                Ok(val) if !val.trim().is_empty() => Some(val),
                Ok(_) | Err(_) => dotenv_map.get(name).cloned(),
            }
        };
        let read_required = |name: &str| -> String {
            read_optional(name)
                .unwrap_or_else(|| panic!("missing env var `{name}` (set env or workspace .env)"))
        };

        let raw_url = read_required("AELITA_LIVE_BASE_URL");
        let trimmed_url = raw_url.trim().trim_end_matches('/').trim_end_matches(':');
        let base_url = trimmed_url
            .strip_suffix("/v1")
            .unwrap_or(trimmed_url)
            .to_owned();
        let api_key = read_required("AELITA_LIVE_API_KEY");
        let model_raw = read_required("AELITA_LIVE_MODEL");
        let protocol = match read_optional("AELITA_LIVE_PROTOCOL").as_deref() {
            None | Some("chat_completions" | "openai_chat_completions") => {
                ApiProtocol::OpenAiChatCompletions
            }
            Some("responses" | "openai_responses") => ApiProtocol::OpenAiResponses,
            Some("anthropic" | "anthropic_messages") => ApiProtocol::AnthropicMessages,
            Some(other) => panic!("unsupported AELITA_LIVE_PROTOCOL: `{other}`"),
        };

        Self {
            base_url,
            api_key,
            model: ModelId::try_new(Arc::<str>::from(model_raw)).expect("valid model id"),
            protocol,
        }
    }

    fn build_active_model(&self) -> ActiveModelConfig {
        let (path, auth, headers) = match self.protocol {
            ApiProtocol::OpenAiChatCompletions => {
                ("/v1/chat/completions", AuthScheme::Bearer, Vec::new())
            }
            ApiProtocol::OpenAiResponses => ("/v1/responses", AuthScheme::Bearer, Vec::new()),
            ApiProtocol::AnthropicMessages => (
                "/v1/messages",
                AuthScheme::XApiKey,
                vec![(Arc::from("anthropic-version"), Arc::from("2023-06-01"))],
            ),
        };

        let mut endpoint = Endpoint::new(
            SamplerEndpointUrl::try_new(self.base_url.clone()).expect("valid sampler endpoint url"),
            auth,
            CredentialSource::Static(
                SecretToken::try_new(self.api_key.clone()).expect("valid api key"),
            ),
        );
        endpoint.force_http1 = true;

        let mut window_spec = ModelWindowSpec::new(
            self.model.clone(),
            self.protocol,
            EndpointUrl::try_new(Arc::<str>::from(self.base_url.as_str()))
                .expect("valid endpoint url"),
            ContextWindow::try_new(128_000).expect("valid context window"),
            MaxOutputTokens::try_new(2_048).expect("valid max output tokens"),
        );
        window_spec.native_compaction = NativeCompactionCapability::None;

        let sampler_options = RequestOptions {
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(20),
                idle_timeout: Duration::from_secs(90),
            },
            ..RequestOptions::default()
        };

        ActiveModelConfig {
            window_spec,
            tool_profile: ToolModelProfile {
                protocol: self.protocol,
                model_id: self.model.clone(),
                context_window: 128_000,
                supports_vision: false,
                supports_strict_schema: false,
                deferred_capability: NativeDeferredCapability::None,
            },
            endpoint: Arc::new(endpoint),
            request_path: RequestPath::try_new(path).expect("valid request path"),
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

struct MonotonicClock {
    last_ms: i64,
}

impl MonotonicClock {
    fn new() -> Self {
        let now_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 1,
        };
        Self { last_ms: now_ms }
    }

    fn next(&mut self) -> Timestamp {
        self.last_ms = self.last_ms.saturating_add(1);
        Timestamp::new(self.last_ms)
    }
}

fn make_user_prompt(id: PromptId, delivery: Delivery, created_at: Timestamp, text: &str) -> Prompt {
    Prompt {
        id,
        source: PromptSource::User,
        delivery,
        created_at,
        trust: TrustLevel::Human,
        content: vec![PromptContent::text(text)],
    }
}

fn push_steering(tx: &PromptQueueSender, clock: &mut MonotonicClock, text: &str) -> PromptId {
    let id = PromptId::now_v7();
    let prompt = make_user_prompt(id, Delivery::Steering, clock.next(), text);
    tx.send(QueueRecord::Push {
        prompt,
        follow_up: FollowUpMode::Single,
    })
    .expect("send steering prompt");
    id
}

fn push_followup(
    tx: &PromptQueueSender,
    clock: &mut MonotonicClock,
    mode: FollowUpMode,
    text: &str,
) -> PromptId {
    let id = PromptId::now_v7();
    let prompt = make_user_prompt(id, Delivery::FollowUp, clock.next(), text);
    tx.send(QueueRecord::Push {
        prompt,
        follow_up: mode,
    })
    .expect("send follow-up prompt");
    id
}

struct BlackboxHarness {
    session_id: SessionId,
    sampler: SamplerMailAddr,
    sampler_task: JoinHandle<()>,
    tool_runtime: DefaultToolRuntime,
    compaction: V1CompactionStrategy,
    hooks: HookChain,
    permission: PermissionEngine,
    services: Arc<ServiceMap>,
    config: AgentLoopConfig,
    context: Context,
    prompt_tx: PromptQueueSender,
    prompt_rx: PromptQueueReceiver,
    pending_queue: PromptPendingQueue,
    _control_tx: LoopControlSender,
    control_rx: LoopControlReceiver,
    active_model: ActiveModelConfig,
    tool_state: ToolSessionState,
    compaction_state: CompactionState,
    stop_guard: StopGuard,
    loop_state: LoopState,
    clock: MonotonicClock,
}

impl BlackboxHarness {
    fn new(registry: ToolRegistry, max_turns: u32) -> Self {
        let live = LiveEndpointConfig::load();
        let (sampler, sampler_task) = SamplerActor::spawn(SamplerActorConfig::default());
        let compaction = V1CompactionStrategy::new(V1Config::default(), sampler.clone());
        let permission = PermissionEngine::try_new(
            PermissionConfig::default(),
            [],
            AnalyzerRegistry::default(),
            None,
            None,
            None,
        )
        .expect("init permission engine");
        let (prompt_tx, prompt_rx) = prompt_queue();
        let (control_tx, control_rx) = loop_control_channel();
        let config = AgentLoopConfig {
            max_turns: Some(max_turns),
            ..AgentLoopConfig::default()
        };
        let stop_guard = StopGuard::new(config.max_stop_continuations);

        Self {
            session_id: SessionId::now_v7(),
            sampler,
            sampler_task,
            tool_runtime: DefaultToolRuntime::new(),
            compaction,
            hooks: HookChain::default(),
            permission,
            services: Arc::new(ServiceMap::new()),
            config,
            context: Context::new(),
            prompt_tx,
            prompt_rx,
            pending_queue: PromptPendingQueue::default(),
            _control_tx: control_tx,
            control_rx,
            active_model: live.build_active_model(),
            tool_state: ToolSessionState::new(Arc::new(registry)),
            compaction_state: CompactionState::default(),
            stop_guard,
            loop_state: LoopState::default(),
            clock: MonotonicClock::new(),
        }
    }

    async fn run_once(&mut self) -> (LoopEnd, Vec<Event>) {
        self.run_with_channels(None, None).await
    }

    async fn run_with_channels(
        &mut self,
        permission_tx: Option<&mpsc::Sender<PermissionRequest>>,
        on_event_midflight: Option<(PromptQueueSender, Prompt, FollowUpMode)>,
    ) -> (LoopEnd, Vec<Event>) {
        let (obs_tx, mut obs_rx): (Observation, _) =
            observation_channel(ChannelCapacity::try_new(1_024).expect("valid capacity"));
        let mut midflight = on_event_midflight;
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(ev) = obs_rx.recv().await {
                let trigger = matches!(
                    ev,
                    Event::ModelFirstToken { .. } | Event::ModelStreamDelta { .. }
                );
                if trigger && let Some((tx, prompt, follow_up)) = midflight.take() {
                    tx.send(QueueRecord::Push { prompt, follow_up })
                        .expect("send mid-flight prompt");
                }
                events.push(ev);
            }
            (events, midflight.is_none())
        });

        let cancel = CancellationToken::new();
        let res = timeout(
            LIVE_RUN_TIMEOUT,
            run_agent_loop(
                LoopDeps {
                    session_id: self.session_id,
                    system_prompt: None,
                    sampler: &self.sampler,
                    tool_runtime: &self.tool_runtime,
                    compaction: &self.compaction,
                    hooks: &mut self.hooks,
                    permission: &mut self.permission,
                    permission_tx,
                    observation: Some(&obs_tx),
                    services: Arc::clone(&self.services),
                    cancel: &cancel,
                    config: &self.config,
                    reconstruction_provider: None,
                },
                LoopIo {
                    context: &mut self.context,
                    prompt_rx: &mut self.prompt_rx,
                    pending_queue: &mut self.pending_queue,
                    control_rx: &mut self.control_rx,
                    active_model: &mut self.active_model,
                    tool_state: &mut self.tool_state,
                    compaction_state: &mut self.compaction_state,
                    stop_guard: &mut self.stop_guard,
                    loop_state: &mut self.loop_state,
                },
            ),
        )
        .await
        .expect("run_agent_loop timed out")
        .expect("run_agent_loop failed");

        drop(obs_tx);
        let (events, midflight_dispatched) = collector.await.expect("collector task panicked");
        assert!(
            midflight_dispatched,
            "mid-flight prompt was never dispatched during streaming"
        );
        (res, events)
    }

    async fn shutdown(self) {
        let _ = self.sampler.shutdown().await;
        let _ = self.sampler_task.await;
    }
}

fn empty_registry() -> ToolRegistry {
    ToolRegistryBuilder::new()
        .build()
        .expect("build empty registry")
}

fn iter_assistants(item: &ConversationItem) -> impl Iterator<Item = &AssistantItem> {
    let items = match item {
        ConversationItem::ResponsesOutput(hist) => hist.items.as_slice(),
        other => slice::from_ref(other),
    };
    items.iter().filter_map(|inner| match inner {
        ConversationItem::Assistant(asst) => Some(asst),
        _ => None,
    })
}

fn assistant_texts(context: &Context) -> Vec<String> {
    context
        .conversations()
        .iter()
        .flat_map(iter_assistants)
        .map(AssistantItem::text_content)
        .filter(|text| !text.trim().is_empty())
        .collect()
}

fn final_reply_text(context: &Context, state: &LoopState) -> String {
    let idx = state
        .final_output_index
        .expect("expected final_output_index on natural completion");
    let item = context
        .conversations()
        .get(idx)
        .expect("final_output_index within context bounds");
    let text = iter_assistants(item)
        .map(AssistantItem::text_content)
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!text.trim().is_empty(), "final assistant text is empty");
    text
}

fn prompt_added_records(events: &[Event]) -> Vec<(Option<TurnIndex>, PromptId, Delivery)> {
    events
        .iter()
        .filter_map(|ev| match ev {
            Event::PromptAdded {
                turn,
                prompt_id,
                delivery,
                ..
            } => Some((*turn, *prompt_id, *delivery)),
            _ => None,
        })
        .collect()
}

fn assert_all_human_prompts_from_queue(context: &Context, expected_ids: &[PromptId]) {
    let actual_ids: Vec<PromptId> = context
        .conversations()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(u) if u.synthetic_reason.is_human() => Some(u.prompt.id),
            _ => None,
        })
        .collect();
    assert_eq!(actual_ids, expected_ids, "human user items mismatch");
}

fn assert_tool_result_pairing(context: &Context) -> usize {
    let items = context.conversations();
    let mut i = 0;
    let mut total_calls = 0;
    while let Some(item) = items.get(i) {
        let call_ids: Vec<ToolCallId> = iter_assistants(item)
            .flat_map(|asst| asst.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolUse(call) => Some(call.id.clone()),
                _ => None,
            })
            .collect();
        if !call_ids.is_empty() {
            total_calls += call_ids.len();
            for (offset, expected_id) in call_ids.iter().enumerate() {
                let next = items.get(i + 1 + offset).unwrap_or_else(|| {
                    panic!("missing adjacent ToolResult for tool_call_id `{expected_id}`")
                });
                match next {
                    ConversationItem::ToolResult(res) => {
                        assert_eq!(
                            &res.tool_call_id, expected_id,
                            "ToolResult id order mismatch"
                        );
                    }
                    other => {
                        panic!("expected adjacent ToolResult for `{expected_id}`, got {other:?}")
                    }
                }
            }
            i += 1 + call_ids.len();
            continue;
        }
        i += 1;
    }
    total_calls
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn create(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("blackbox-prompt-queue-ws")
            .join(format!("{tag}-{}", SessionId::now_v7()));
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = safe_path(&self.root, rel).expect("valid relative path");
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(full, content).expect("write workspace file");
    }

    fn read(&self, rel: &str) -> String {
        let full = safe_path(&self.root, rel).expect("valid relative path");
        fs::read_to_string(full).expect("read workspace file")
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn safe_path(root: &Path, rel: &str) -> Result<PathBuf, ToolExecError> {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        return Ok(root.to_path_buf());
    }
    let path = Path::new(trimmed);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolExecError::failed(format!(
                    "path escapes workspace: `{rel}`"
                )));
            }
        }
    }
    Ok(root.join(normalized))
}

fn build_workspace_tools(root: &Path) -> ToolRegistry {
    let cfg = SchemaPrepareConfig::default();
    let list_root = root.to_path_buf();
    let list_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            ToolName::try_new(Arc::from("list_dir")).expect("valid tool name"),
            "List files and subdirectories in the workspace directory.",
            ToolKind::Read,
        ),
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative directory path (defaults to workspace root)." }
            }
        }),
        cfg,
        true,
        Arc::new(move |args, _ctx| {
            let root = list_root.clone();
            Box::pin(async move {
                let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
                let dir = safe_path(&root, rel)?;
                let mut entries = Vec::new();
                let rd = fs::read_dir(&dir)
                    .map_err(|e| ToolExecError::failed(format!("read_dir failed: {e}")))?;
                for entry in rd {
                    let entry =
                        entry.map_err(|e| ToolExecError::failed(format!("entry error: {e}")))?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let kind = match entry.file_type() {
                        Ok(ft) if ft.is_dir() => "dir",
                        _ => "file",
                    };
                    entries.push(format!("{kind}: {name}"));
                }
                entries.sort();
                Ok(ToolOutput::ok_text(entries.join("\n")))
            })
        }),
    )
    .expect("build list_dir tool");

    let read_root = root.to_path_buf();
    let read_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            ToolName::try_new(Arc::from("read_file")).expect("valid tool name"),
            "Read the UTF-8 contents of a file inside the workspace.",
            ToolKind::Read,
        ),
        json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string", "description": "Relative path to the file." }
            }
        }),
        cfg,
        true,
        Arc::new(move |args, _ctx| {
            let root = read_root.clone();
            Box::pin(async move {
                let rel = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolExecError::failed("missing `path`"))?;
                let full = safe_path(&root, rel)?;
                let content = fs::read_to_string(&full)
                    .map_err(|e| ToolExecError::failed(format!("read_file `{rel}` failed: {e}")))?;
                Ok(ToolOutput::ok_text(content))
            })
        }),
    )
    .expect("build read_file tool");

    let write_root = root.to_path_buf();
    let write_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::core(
            ToolName::try_new(Arc::from("write_file")).expect("valid tool name"),
            "Write UTF-8 text content to a file inside the workspace, replacing existing content.",
            ToolKind::Write,
        ),
        json!({
            "type": "object",
            "required": ["path", "content"],
            "properties": {
                "path": { "type": "string", "description": "Relative path to the file." },
                "content": { "type": "string", "description": "Full updated file content." }
            }
        }),
        cfg,
        false,
        Arc::new(move |args, _ctx| {
            let root = write_root.clone();
            Box::pin(async move {
                let rel = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolExecError::failed("missing `path`"))?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolExecError::failed("missing `content`"))?;
                let full = safe_path(&root, rel)?;
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| ToolExecError::failed(format!("mkdir failed: {e}")))?;
                }
                fs::write(&full, content).map_err(|e| {
                    ToolExecError::failed(format!("write_file `{rel}` failed: {e}"))
                })?;
                Ok(ToolOutput::ok_text(format!(
                    "wrote {} bytes to {rel}",
                    content.len()
                )))
            })
        }),
    )
    .expect("build write_file tool");

    let mut builder = ToolRegistryBuilder::new();
    builder.register_core_dyn(Arc::new(list_tool));
    builder.register_core_dyn(Arc::new(read_tool));
    builder.register_core_dyn(Arc::new(write_tool));
    builder.build().expect("build workspace registry")
}

// ============================================================================
// 黑盒测试用例（全部通过 `prompt_queue` 输入真实用户提示词）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_prompt_queue_ends_naturally_without_model_call() {
    let mut h = BlackboxHarness::new(empty_registry(), 4);
    let (end, events) = h.run_once().await;

    assert!(
        matches!(end, LoopEnd::Natural),
        "expected Natural, got {end:?}"
    );
    assert_eq!(h.loop_state.turn_count, 0);
    assert_eq!(h.loop_state.total_usage.total_tokens, 0);
    assert!(h.context.is_empty());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ModelRequestStarted { .. })),
        "empty queue must not call model"
    );
    assert!(matches!(
        events.first(),
        Some(Event::AgentLoopStarted { .. })
    ));
    assert!(matches!(
        events.last(),
        Some(Event::AgentLoopFinished {
            outcome: LoopOutcome::Completed,
            turn_count: 0,
            ..
        })
    ));

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_user_prompt_via_prompt_queue() {
    let mut h = BlackboxHarness::new(empty_registry(), 4);
    let p_id = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "请帮我算一下 23 乘以 17 等于多少，简短回答即可。",
    );

    let (end, events) = h.run_once().await;
    assert!(
        matches!(end, LoopEnd::Natural),
        "expected Natural, got {end:?}"
    );
    assert_eq!(h.loop_state.turn_count, 1);
    assert_eq!(h.loop_state.trigger_prompt_id, Some(p_id));
    assert!(h.pending_queue.pending.is_empty());
    assert!(h.pending_queue.consumed.contains(&p_id));
    assert_all_human_prompts_from_queue(&h.context, &[p_id]);

    let added = prompt_added_records(&events);
    assert_eq!(added.len(), 1);
    assert_eq!(
        added.first().map(|r| (r.1, r.2)),
        Some((p_id, Delivery::Steering))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ModelRequestCompleted { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::AgentLoopFinished {
            outcome: LoopOutcome::Completed,
            turn_count: 1,
            ..
        }
    )));

    let reply = final_reply_text(&h.context, &h.loop_state);
    println!("[single_user_prompt] reply: {reply}");
    assert!(
        reply.contains("391"),
        "expected 23 * 17 = 391 in model reply, got: {reply}"
    );
    assert!(
        h.loop_state.total_usage.total_tokens > 0
            || h.loop_state.total_usage.prompt_tokens > 0
            || h.loop_state.total_usage.completion_tokens > 0,
        "expected non-zero usage from real model, got {:?}",
        h.loop_state.total_usage
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_turn_conversation_across_runs_via_prompt_queue() {
    let mut h = BlackboxHarness::new(empty_registry(), 6);

    let p1 = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "记一下我们新服务的信息：服务名是 billing-api，监听端口是 8443，负责人是林澈。先简单确认收到即可。",
    );
    let (end1, _events1) = h.run_once().await;
    assert!(matches!(end1, LoopEnd::Natural), "turn 1 got {end1:?}");
    assert_eq!(h.loop_state.turn_count, 1);
    assert_eq!(h.loop_state.next_turn, TurnIndex::new(1));

    let p2 = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "刚才那个服务的负责人是谁？监听端口加上 100 之后是多少？请简要回答。",
    );
    let (end2, _events2) = h.run_once().await;
    assert!(matches!(end2, LoopEnd::Natural), "turn 2 got {end2:?}");
    assert_eq!(h.loop_state.turn_count, 1);
    assert_eq!(h.loop_state.next_turn, TurnIndex::new(2));

    assert_all_human_prompts_from_queue(&h.context, &[p1, p2]);
    let reply = final_reply_text(&h.context, &h.loop_state);
    println!("[multi_turn] turn 2 reply: {reply}");
    assert!(reply.contains("林澈"), "expected owner 林澈, got: {reply}");
    assert!(
        reply.contains("8543"),
        "expected 8443 + 100 = 8543, got: {reply}"
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_queue_replace_remove_hold_unhold_and_followup_merge() {
    let mut h = BlackboxHarness::new(empty_registry(), 8);

    // 1. Push + Replace prompt A
    let id_a = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "请计算 11 乘以 12 等于多少，只给结果。",
    );
    h.prompt_tx
        .send(QueueRecord::Replace {
            prompt: make_user_prompt(
                id_a,
                Delivery::Steering,
                h.clock.next(),
                "请计算 15 乘以 16 等于多少，简短回答。",
            ),
            follow_up: FollowUpMode::Single,
        })
        .expect("replace prompt A");

    // 2. Push + Remove prompt B
    let id_b = push_steering(&h.prompt_tx, &mut h.clock, "请计算 99 乘以 99 等于多少。");
    h.prompt_tx
        .send(QueueRecord::Remove {
            id: id_b,
            at: h.clock.next(),
        })
        .expect("remove prompt B");

    // 3. Push + Hold follow-up prompt C
    let id_c = push_followup(
        &h.prompt_tx,
        &mut h.clock,
        FollowUpMode::Single,
        "接下来请计算 7 加 8 等于多少，简短回答。",
    );
    h.prompt_tx
        .send(QueueRecord::Hold {
            id: id_c,
            at: h.clock.next(),
        })
        .expect("hold prompt C");

    let (end1, events1) = h.run_once().await;
    assert!(matches!(end1, LoopEnd::Natural), "run 1 got {end1:?}");
    assert_eq!(h.loop_state.turn_count, 1);
    assert_eq!(h.pending_queue.pending.len(), 1);
    assert_eq!(
        h.pending_queue
            .pending
            .first()
            .map(|p| (p.prompt.id, p.held)),
        Some((id_c, true))
    );
    assert!(h.pending_queue.consumed.contains(&id_a));
    assert!(!h.pending_queue.consumed.contains(&id_b));
    assert!(!h.pending_queue.consumed.contains(&id_c));

    let added1 = prompt_added_records(&events1);
    assert_eq!(added1.len(), 1);
    assert_eq!(added1.first().map(|r| r.1), Some(id_a));

    let reply_a = final_reply_text(&h.context, &h.loop_state);
    println!("[queue_ops] reply A (replaced): {reply_a}");
    assert!(
        reply_a.contains("240"),
        "expected 15*16=240, got: {reply_a}"
    );
    assert!(
        !reply_a.contains("132"),
        "old unreplaced prompt leaked: {reply_a}"
    );
    assert!(
        !reply_a.contains("9801"),
        "removed prompt leaked: {reply_a}"
    );

    // 4. Unhold C + append two adjacent Merge follow-ups D and E
    h.prompt_tx
        .send(QueueRecord::Unhold {
            id: id_c,
            at: h.clock.next(),
        })
        .expect("unhold prompt C");
    let id_d = push_followup(
        &h.prompt_tx,
        &mut h.clock,
        FollowUpMode::Merge,
        "我有两笔开支需要合计：第一笔是 40 元。",
    );
    let id_e = push_followup(
        &h.prompt_tx,
        &mut h.clock,
        FollowUpMode::Merge,
        "第二笔是 25 元，请算出这两笔开支的总和，简短回答。",
    );

    let (end2, events2) = h.run_once().await;
    assert!(matches!(end2, LoopEnd::Natural), "run 2 got {end2:?}");
    assert_eq!(
        h.loop_state.turn_count, 2,
        "expected C in one turn and merged (D+E) in the next turn"
    );
    assert!(h.pending_queue.pending.is_empty());
    assert!(h.pending_queue.consumed.contains(&id_c));
    assert!(h.pending_queue.consumed.contains(&id_d));
    assert!(h.pending_queue.consumed.contains(&id_e));
    assert!(!h.pending_queue.consumed.contains(&id_b));
    assert_all_human_prompts_from_queue(&h.context, &[id_a, id_c, id_d, id_e]);

    let added2 = prompt_added_records(&events2);
    assert_eq!(added2.len(), 3);
    assert_eq!(
        added2.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![id_c, id_d, id_e]
    );
    assert_eq!(
        added2.get(1).map(|r| r.0),
        added2.get(2).map(|r| r.0),
        "adjacent Merge follow-ups D and E must be claimed together"
    );

    let replies = assistant_texts(&h.context);
    println!("[queue_ops] all replies: {replies:?}");
    let reply_c = replies.get(1).expect("reply for prompt C");
    let reply_de = replies.get(2).expect("reply for merged prompts D+E");
    assert!(reply_c.contains("15"), "expected 7+8=15, got: {reply_c}");
    assert!(
        reply_de.contains("65"),
        "expected 40+25=65, got: {reply_de}"
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_prompt_takes_priority_over_queued_followup() {
    let mut h = BlackboxHarness::new(empty_registry(), 6);

    let fu_id = push_followup(
        &h.prompt_tx,
        &mut h.clock,
        FollowUpMode::Single,
        "请计算 6 乘以 7 等于多少，简短回答。",
    );
    let st_id = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "请先计算 9 乘以 8 等于多少，简短回答。",
    );

    let (end, events) = h.run_once().await;
    assert!(
        matches!(end, LoopEnd::Natural),
        "expected Natural, got {end:?}"
    );
    assert_eq!(h.loop_state.turn_count, 2);

    let added_ids: Vec<PromptId> = prompt_added_records(&events)
        .into_iter()
        .map(|r| r.1)
        .collect();
    assert_eq!(
        added_ids,
        vec![st_id, fu_id],
        "Steering prompt must be claimed before earlier queued FollowUp"
    );
    assert_all_human_prompts_from_queue(&h.context, &[st_id, fu_id]);

    let replies = assistant_texts(&h.context);
    println!("[priority] replies: {replies:?}");
    let first = replies.first().expect("first reply");
    let second = replies.get(1).expect("second reply");
    assert!(first.contains("72"), "expected 9*8=72 first, got: {first}");
    assert!(
        second.contains("42"),
        "expected 6*7=42 second, got: {second}"
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_flight_followup_prompt_during_real_stream() {
    let mut h = BlackboxHarness::new(empty_registry(), 6);

    let first_id = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "请用四到五句话简要介绍 TCP 三次握手的过程。",
    );
    let second_id = PromptId::now_v7();
    let second_prompt = make_user_prompt(
        second_id,
        Delivery::FollowUp,
        h.clock.next(),
        "补充一个问题：请计算 18 加 27 等于多少，简短回答。",
    );

    let tx_clone = h.prompt_tx.clone();
    let (end, events) = h
        .run_with_channels(None, Some((tx_clone, second_prompt, FollowUpMode::Single)))
        .await;

    assert!(
        matches!(end, LoopEnd::Natural),
        "expected Natural, got {end:?}"
    );
    assert_eq!(
        h.loop_state.turn_count, 2,
        "mid-flight FollowUp must continue into turn 2 inside the same run"
    );
    assert!(h.pending_queue.pending.is_empty());
    assert_all_human_prompts_from_queue(&h.context, &[first_id, second_id]);

    let added_ids: Vec<PromptId> = prompt_added_records(&events)
        .into_iter()
        .map(|r| r.1)
        .collect();
    assert_eq!(added_ids, vec![first_id, second_id]);

    let reply2 = final_reply_text(&h.context, &h.loop_state);
    println!("[mid_flight] turn 2 reply: {reply2}");
    assert!(reply2.contains("45"), "expected 18+27=45, got: {reply2}");

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_bugfix_via_natural_user_prompt_and_real_tools() {
    let ws = TempWorkspace::create("config-fix");
    ws.write(
        "README.md",
        "# order-api\n\n部署要求：\n- `service_name` 必须为 `\"order-api\"`\n- `port` 必须为 `8080`\n- `health_check` 必须为 `true`\n",
    );
    ws.write(
        "config.toml",
        "service_name = \"order-api\"\nport = 9000\nhealth_check = false\n",
    );

    let mut h = BlackboxHarness::new(build_workspace_tools(&ws.root), 10);
    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(16);
    let approver = tokio::spawn(async move {
        let mut approved_tools = Vec::new();
        while let Some(req) = perm_rx.recv().await {
            approved_tools.push(req.tool_name.as_str().to_owned());
            let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
        }
        approved_tools
    });

    let p_id = push_steering(
        &h.prompt_tx,
        &mut h.clock,
        "请检查当前项目目录里的 README.md 和 config.toml。如果 config.toml 与 README.md 的部署要求不一致，请直接修改 config.toml 使其符合要求，并在完成后简要说明修改内容。",
    );

    let (end, _events) = h.run_with_channels(Some(&perm_tx), None).await;
    drop(perm_tx);
    let approved_tools = approver.await.expect("approver task panicked");

    assert!(
        matches!(end, LoopEnd::Natural),
        "expected Natural, got {end:?}"
    );
    assert!(
        h.loop_state.turn_count >= 2,
        "expected multi-turn tool execution, got {}",
        h.loop_state.turn_count
    );
    assert_all_human_prompts_from_queue(&h.context, &[p_id]);

    let tool_calls = assert_tool_result_pairing(&h.context);
    assert!(
        tool_calls >= 2,
        "expected real tool calls, got {tool_calls}"
    );
    assert!(
        approved_tools.iter().any(|name| name == "write_file"),
        "expected real PermissionRequest approval for write_file, got {approved_tools:?}"
    );

    let updated = ws.read("config.toml");
    let reply = final_reply_text(&h.context, &h.loop_state);
    println!("[workspace_bugfix] updated config.toml:\n{updated}");
    println!("[workspace_bugfix] approved_tools: {approved_tools:?}");
    println!("[workspace_bugfix] final reply: {reply}");

    assert!(
        updated.contains("order-api"),
        "service_name lost:\n{updated}"
    );
    assert!(
        updated.contains("8080"),
        "port not updated to 8080:\n{updated}"
    );
    assert!(
        updated.contains("health_check = true"),
        "health_check not enabled:\n{updated}"
    );

    h.shutdown().await;
}
