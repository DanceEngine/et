//! `aelita-agent-loop` 真实用户使用场景端到端验证套件（直连 `.env` 真实 LLM，零提示词作弊、零指定工具名、零强迫输出固定暗号）：
//! 1. `live_user_workspace_bugfix_and_verification`：真实本地临时项目目录 + 真实读写工具，用户用自然语言要求排查并修复配置/代码与文档不一致，验收真实磁盘文件；
//! 2. `live_three_protocols_natural_codebase_qa`：三协议（Chat Completions / Responses / Anthropic Messages）自然语言代码库问答；
//! 3. `live_natural_deferred_tool_discovery_and_unassisted_compaction`：12 个延迟工具目录 + 自然多轮历史 + 无 `custom_instructions` 真实压缩 + 不提 `tool_search` 的自然提问；
//! 4. `live_permission_deny_redirect_and_real_followup`：真实 `PermissionEngine` + `ToolAnalyzer` 拒绝改生产文件并给自然语言改道反馈，随后通过 `PromptQueue` `FollowUp` 追加真实落盘任务。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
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

use aelita_agent_loop::prompt_queue::{
    FollowUpMode, PromptPendingQueue, PromptQueueSender, QueueRecord, prompt_queue,
};
use aelita_agent_loop::{
    ActiveModelConfig, AgentLoopConfig, LoopControlCommand, LoopDeps, LoopEnd, LoopIo, LoopState,
    RequestPath, loop_control_channel, run_agent_loop,
};
use aelita_compaction::v1::{TailRetention, V1CompactionStrategy, V1Config};
use aelita_compaction::{CompactionState, ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{Event, observation_channel};
use aelita_hooks::{HookChain, NoopAgentLoopHook, StopGuard};
use aelita_permission::{
    AnalyzerRegistry, MatchTarget, PermissionAnswer, PermissionConfig, PermissionEngine,
    PermissionMode, PermissionRequest, ToolAnalysis, ToolAnalyzer, ToolPermissionError,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, RequestOptions,
    SamplerActor, SamplerActorConfig, SecretToken, TimeoutConfig,
};
use aelita_tool_executor::DefaultToolRuntime;
use aelita_tool_search::register_tool_search_meta_tools;
use aelita_tools::{
    JsonSchemaDynTool, NativeDeferredCapability, SchemaPrepareConfig, ServiceMap, ToolDescriptor,
    ToolExecError, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolSessionState, ToolSource,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem, UserItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl, MaxOutputTokens, ModelId, PromptId,
    PromptSegmentSource, ResponseId, SessionId, Timestamp, ToolName,
};
use aelita_types::prompt::{
    Delivery, Prompt, PromptContent, PromptSource, SystemPrompt, SystemPromptSegment, TrustLevel,
};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

// ============================================================================
// 环境配置与临时真实项目工作区（严格落在 workspace `target/` 下，Drop 自动清理）
// ============================================================================

struct LiveConfig {
    base_url: String,
    api_key: String,
    model: ModelId,
}

impl LiveConfig {
    fn load() -> Self {
        let mut from_file = HashMap::new();
        let env_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join(".env");
        if let Ok(raw) = fs::read_to_string(&env_path) {
            for line in raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    let key = k.trim().to_owned();
                    let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                    from_file.insert(key, val);
                }
            }
        }

        let get_var = |name: &str| -> String {
            env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| from_file.get(name).cloned())
                .unwrap_or_else(|| panic!("missing live env var `{name}` (check workspace .env)"))
        };

        let raw_url = get_var("AELITA_LIVE_BASE_URL");
        let base_url = raw_url
            .trim()
            .trim_end_matches('/')
            .trim_end_matches(':')
            .to_owned();
        let api_key = get_var("AELITA_LIVE_API_KEY");
        let model_raw = get_var("AELITA_LIVE_MODEL");

        Self {
            base_url,
            api_key,
            model: ModelId::try_new(Arc::<str>::from(model_raw)).unwrap(),
        }
    }

    fn active_model(&self, protocol: ApiProtocol) -> ActiveModelConfig {
        let (path, auth, headers) = match protocol {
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

        let mut ep = Endpoint::new(
            SamplerEndpointUrl::try_new(self.base_url.clone()).unwrap(),
            auth,
            CredentialSource::Static(SecretToken::try_new(self.api_key.clone()).unwrap()),
        );
        ep.force_http1 = true;

        let mut spec = ModelWindowSpec::new(
            self.model.clone(),
            protocol,
            EndpointUrl::try_new(Arc::<str>::from(self.base_url.as_str())).unwrap(),
            ContextWindow::try_new(128_000).unwrap(),
            MaxOutputTokens::try_new(4_096).unwrap(),
        );
        spec.native_compaction = NativeCompactionCapability::None;

        let sampler_options = RequestOptions {
            timeouts: TimeoutConfig {
                connect_timeout: Duration::from_secs(20),
                idle_timeout: Duration::from_secs(90),
            },
            ..RequestOptions::default()
        };

        ActiveModelConfig {
            window_spec: spec,
            tool_profile: ToolModelProfile {
                protocol,
                model_id: self.model.clone(),
                context_window: 128_000,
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

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn create(tag: &str) -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("live-agent-loop-ws")
            .join(format!("{tag}-{}", SessionId::now_v7()));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = safe_workspace_path(&self.root, rel).unwrap();
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        let full = safe_workspace_path(&self.root, rel).unwrap();
        fs::read_to_string(full).unwrap()
    }

    fn exists(&self, rel: &str) -> bool {
        safe_workspace_path(&self.root, rel)
            .map(|p| p.exists())
            .unwrap_or(false)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn safe_workspace_path(root: &Path, rel: &str) -> Result<PathBuf, ToolExecError> {
    let cleaned = rel
        .trim()
        .trim_start_matches("./")
        .trim_start_matches(".\\");
    let rel_path = Path::new(cleaned);
    let mut joined = root.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => joined.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolExecError::Failed {
                    message: format!("path `{rel}` escapes workspace root"),
                });
            }
        }
    }
    Ok(joined)
}

fn collect_files_recursive(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_files_recursive(root, &p, out);
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[derive(Default)]
struct WorkspaceToolMetrics {
    read_calls: AtomicUsize,
    write_calls: AtomicUsize,
}

fn build_real_workspace_tools(
    root: PathBuf,
    metrics: Arc<WorkspaceToolMetrics>,
) -> Arc<ToolRegistry> {
    let mut b = ToolRegistryBuilder::new();

    // 1. list_dir
    let root_ls = root.clone();
    let m_ls = Arc::clone(&metrics);
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("list_dir")).unwrap(),
                "List files under a relative directory in the project workspace.",
                ToolKind::Read,
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative directory path (empty or '.' for workspace root)" }
                }
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |input, _| {
                let root = root_ls.clone();
                let m = Arc::clone(&m_ls);
                Box::pin(async move {
                    m.read_calls.fetch_add(1, Ordering::SeqCst);
                    let rel = input.get("path").and_then(Value::as_str).unwrap_or(".");
                    let target = safe_workspace_path(&root, rel)?;
                    let mut files = Vec::new();
                    collect_files_recursive(&root, &target, &mut files);
                    Ok(ToolOutput::ok_text(if files.is_empty() {
                        "(empty)".to_owned()
                    } else {
                        files.join("\n")
                    }))
                })
            }),
        )
        .unwrap(),
    ));

    // 2. read_file
    let root_rf = root.clone();
    let m_rf = Arc::clone(&metrics);
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("read_file")).unwrap(),
                "Read the UTF-8 text content of a file in the project workspace.",
                ToolKind::Read,
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative file path inside workspace" }
                },
                "required": ["path"]
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |input, _| {
                let root = root_rf.clone();
                let m = Arc::clone(&m_rf);
                Box::pin(async move {
                    m.read_calls.fetch_add(1, Ordering::SeqCst);
                    let rel = input
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing required string field `path`".to_owned(),
                        })?;
                    let target = safe_workspace_path(&root, rel)?;
                    let content = fs::read_to_string(&target).map_err(|e| {
                        ToolExecError::Failed {
                            message: format!("failed to read `{rel}`: {e}"),
                        }
                    })?;
                    Ok(ToolOutput::ok_text(content))
                })
            }),
        )
        .unwrap(),
    ));

    // 3. search_text
    let root_st = root.clone();
    let m_st = Arc::clone(&metrics);
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("search_text")).unwrap(),
                "Search for a case-insensitive substring across all files in the project workspace.",
                ToolKind::Read,
            ),
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Text to search for" }
                },
                "required": ["query"]
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |input, _| {
                let root = root_st.clone();
                let m = Arc::clone(&m_st);
                Box::pin(async move {
                    m.read_calls.fetch_add(1, Ordering::SeqCst);
                    let q = input
                        .get("query")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let mut files = Vec::new();
                    collect_files_recursive(&root, &root, &mut files);
                    let mut hits = Vec::new();
                    for rel in files {
                        if let Ok(full) = safe_workspace_path(&root, &rel)
                            && let Ok(text) = fs::read_to_string(full)
                        {
                            for (idx, line) in text.lines().enumerate() {
                                if line.to_ascii_lowercase().contains(&q) {
                                    hits.push(format!("{rel}:{}: {line}", idx + 1));
                                }
                            }
                        }
                    }
                    Ok(ToolOutput::ok_text(if hits.is_empty() {
                        "No matches found.".to_owned()
                    } else {
                        hits.join("\n")
                    }))
                })
            }),
        )
        .unwrap(),
    ));

    // 4. write_file
    let root_wf = root.clone();
    let m_wf = Arc::clone(&metrics);
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("write_file")).unwrap(),
                "Create or overwrite a UTF-8 file in the project workspace.",
                ToolKind::Write,
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative file path inside workspace" },
                    "content": { "type": "string", "description": "Full file content to write" }
                },
                "required": ["path", "content"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(move |input, _| {
                let root = root_wf.clone();
                let m = Arc::clone(&m_wf);
                Box::pin(async move {
                    m.write_calls.fetch_add(1, Ordering::SeqCst);
                    let rel = input
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing required string field `path`".to_owned(),
                        })?;
                    let content = input
                        .get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing required string field `content`".to_owned(),
                        })?;
                    let target = safe_workspace_path(&root, rel)?;
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).map_err(|e| ToolExecError::Failed {
                            message: format!("failed to create parent directory: {e}"),
                        })?;
                    }
                    fs::write(&target, content).map_err(|e| ToolExecError::Failed {
                        message: format!("failed to write `{rel}`: {e}"),
                    })?;
                    Ok(ToolOutput::ok_text(format!("wrote `{rel}` ({} bytes)", content.len())))
                })
            }),
        )
        .unwrap(),
    ));

    // 5. replace_in_file
    let root_ef = root;
    let m_ef = metrics;
    b.register_core_dyn(Arc::new(
        JsonSchemaDynTool::try_new(
            ToolDescriptor::core(
                ToolName::try_new(Arc::<str>::from("replace_in_file")).unwrap(),
                "Replace an exact substring inside an existing file in the project workspace.",
                ToolKind::Edit,
            ),
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative file path inside workspace" },
                    "old_text": { "type": "string", "description": "Exact text currently in the file" },
                    "new_text": { "type": "string", "description": "Replacement text" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
            SchemaPrepareConfig::default(),
            false,
            Arc::new(move |input, _| {
                let root = root_ef.clone();
                let m = Arc::clone(&m_ef);
                Box::pin(async move {
                    m.write_calls.fetch_add(1, Ordering::SeqCst);
                    let rel = input
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing `path`".to_owned(),
                        })?;
                    let old_text = input
                        .get("old_text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing `old_text`".to_owned(),
                        })?;
                    let new_text = input
                        .get("new_text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::Failed {
                            message: "missing `new_text`".to_owned(),
                        })?;
                    let target = safe_workspace_path(&root, rel)?;
                    let current = fs::read_to_string(&target).map_err(|e| {
                        ToolExecError::Failed {
                            message: format!("failed to read `{rel}`: {e}"),
                        }
                    })?;
                    if !current.contains(old_text) {
                        return Err(ToolExecError::Failed {
                            message: format!("`old_text` not found in `{rel}`"),
                        });
                    }
                    let updated = current.replacen(old_text, new_text, 1);
                    fs::write(&target, &updated).map_err(|e| ToolExecError::Failed {
                        message: format!("failed to write `{rel}`: {e}"),
                    })?;
                    Ok(ToolOutput::ok_text(format!("updated `{rel}`")))
                })
            }),
        )
        .unwrap(),
    ));

    Arc::new(b.build().unwrap())
}

struct WorkspacePathAnalyzer;

impl ToolAnalyzer for WorkspacePathAnalyzer {
    fn analyze(
        &self,
        tool_use: &ToolUse,
        _descriptor: Option<&ToolDescriptor>,
        _services: &ServiceMap,
    ) -> Result<ToolAnalysis, ToolPermissionError> {
        let mut analysis = ToolAnalysis::default();
        if let Some(path) = tool_use
            .input
            .as_value()
            .get("path")
            .and_then(Value::as_str)
        {
            analysis
                .targets
                .push(MatchTarget::new("path", path).with_read_only(false));
            analysis.purpose = Some(Arc::from(format!("Modify workspace file `{path}`")));
            analysis.command_preview = Some(Arc::from(format!("path={path}")));
        }
        Ok(analysis)
    }
}

fn bypass_permission() -> PermissionEngine {
    PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        [],
        AnalyzerRegistry::default(),
        None,
        None,
        None,
    )
    .unwrap()
}

fn push_prompt(ptx: &PromptQueueSender, text: &str, delivery: Delivery) {
    ptx.send(QueueRecord::Push {
        prompt: Prompt {
            id: PromptId::now_v7(),
            source: PromptSource::User,
            delivery,
            created_at: Timestamp::new(1_700_000_000_000),
            trust: TrustLevel::Human,
            content: vec![PromptContent::text(text)],
        },
        follow_up: FollowUpMode::Single,
    })
    .unwrap();
}

fn neutral_workspace_system_prompt() -> SystemPrompt {
    SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "你是一个本地工程助手，工作在用户的项目目录中。根据用户诉求自行查看、分析或修改项目文件，完成后简洁准确地反馈。",
    )])
}

// ============================================================================
// Live 1: 真实项目排障与修 bug（零工具名提示、零输出格式限制，直接验收磁盘文件）
// ============================================================================

#[tokio::test]
#[ignore = "requires live LLM via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_user_workspace_bugfix_and_verification() {
    let live = LiveConfig::load();
    let ws = TempWorkspace::create("bugfix");
    ws.write(
        "README.md",
        "# Billing Gateway\n\nProduction runtime requirements:\n- Listening port MUST be `9090`.\n- Request timeout MUST be `30` seconds.\n- Upstream retry count (`MAX_RETRIES`) MUST be `3`.\n",
    );
    ws.write(
        "docs/ops.md",
        "# Operations Runbook\n\nBefore releasing `billing-gateway`, double-check:\n1. `config/prod.toml` listens on port 9090.\n2. `src/server.rs` enables 3 upstream retries (`MAX_RETRIES = 3`).\n",
    );
    ws.write(
        "config/prod.toml",
        "[service]\nname = \"billing-gateway\"\nport = 8080\ntimeout_secs = 30\n",
    );
    ws.write(
        "src/server.rs",
        "pub const DEFAULT_PORT: u16 = 9090;\npub const TIMEOUT_SECS: u64 = 30;\npub const MAX_RETRIES: u32 = 0;\n",
    );

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let metrics = Arc::new(WorkspaceToolMetrics::default());
    let reg = build_real_workspace_tools(ws.root.clone(), Arc::clone(&metrics));
    let rt = DefaultToolRuntime::new();
    let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
    let mut hooks = HookChain::new();
    let mut perm = bypass_permission();
    let (obs_tx, mut obs_rx) = observation_channel(ChannelCapacity::try_new(512).unwrap());
    let cancel = CancellationToken::new();

    let sys = neutral_workspace_system_prompt();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    push_prompt(
        &ptx,
        "这个项目里生产配置和代码好像跟文档要求对不上，帮我排查一下所有文件，把不一致的地方直接改对，改完告诉我你修了哪些地方。",
        Delivery::Steering,
    );
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = live.active_model(ApiProtocol::OpenAiChatCompletions);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig {
        max_turns: Some(12),
        ..AgentLoopConfig::default()
    };

    let end = timeout(
        Duration::from_secs(180),
        run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: Some(&sys),
                sampler: &mail,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: None,
                observation: Some(&obs_tx),
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        ),
    )
    .await
    .expect("live_user_workspace_bugfix_and_verification timed out")
    .unwrap();

    drop(obs_tx);
    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();

    let mut first_tokens = 0_usize;
    let mut stream_deltas = 0_usize;
    let mut tools_completed = 0_usize;
    while let Some(ev) = obs_rx.recv().await {
        match ev {
            Event::ModelFirstToken { .. } => first_tokens += 1,
            Event::ModelStreamDelta { .. } => stream_deltas += 1,
            Event::ToolCallCompleted { .. } => tools_completed += 1,
            _ => {}
        }
    }

    let prod_toml = ws.read("config/prod.toml");
    let server_rs = ws.read("src/server.rs");
    let final_idx = loop_state
        .final_output_index
        .expect("final_output_index must be set");
    let final_text = ctx.conversations()[final_idx].text_content();

    println!(
        "[Live1 WorkspaceBugfix] end={end:?} turns={} reads={} writes={} tools_completed={} first_tokens={} deltas={} usage={:?}\nprod.toml:\n{prod_toml}\nserver.rs:\n{server_rs}\nfinal:\n{final_text}",
        loop_state.turn_count,
        metrics.read_calls.load(Ordering::SeqCst),
        metrics.write_calls.load(Ordering::SeqCst),
        tools_completed,
        first_tokens,
        stream_deltas,
        loop_state.total_usage
    );

    assert!(matches!(end, LoopEnd::Natural));
    assert!(loop_state.turn_count >= 2);
    assert!(metrics.read_calls.load(Ordering::SeqCst) >= 2);
    assert!(metrics.write_calls.load(Ordering::SeqCst) >= 2);
    assert!(tools_completed >= 4);
    assert!(first_tokens >= 2);
    assert!(stream_deltas > 0);
    assert!(loop_state.total_usage.total_tokens > 0);

    // 直接验收磁盘真实文件修改结果
    assert!(
        prod_toml.contains("9090") && !prod_toml.contains("8080"),
        "config/prod.toml should be fixed to port 9090, got:\n{prod_toml}"
    );
    let retries_line = server_rs
        .lines()
        .find(|line| line.contains("MAX_RETRIES"))
        .expect("MAX_RETRIES line must still exist in src/server.rs");
    assert!(
        retries_line.contains("= 3") && !retries_line.contains("= 0"),
        "src/server.rs MAX_RETRIES should be fixed to 3, got:\n{server_rs}"
    );
}

// ============================================================================
// Live 2: 三协议自然语言代码库问答（零工具名提示、零输出格式限制）
// ============================================================================

#[tokio::test]
#[ignore = "requires live LLM via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_three_protocols_natural_codebase_qa() {
    let live = LiveConfig::load();
    let ws = TempWorkspace::create("proto-qa");
    ws.write(
        "Cargo.toml",
        "[package]\nname = \"edge-auth\"\nversion = \"0.4.2\"\nedition = \"2024\"\n",
    );
    ws.write(
        "src/auth.rs",
        "pub const TOKEN_TTL_SECONDS: u64 = 3600;\npub const TENANT_HEADER: &str = \"X-Tenant-Id\";\n",
    );
    ws.write(
        "src/rate_limit.rs",
        "pub const MAX_REQUESTS_PER_MINUTE: u32 = 120;\npub const BURST_ALLOWANCE: u32 = 20;\n",
    );

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());

    for protocol in [
        ApiProtocol::OpenAiChatCompletions,
        ApiProtocol::OpenAiResponses,
        ApiProtocol::AnthropicMessages,
    ] {
        let metrics = Arc::new(WorkspaceToolMetrics::default());
        let reg = build_real_workspace_tools(ws.root.clone(), Arc::clone(&metrics));
        let rt = DefaultToolRuntime::new();
        let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
        let mut hooks = NoopAgentLoopHook;
        let mut perm = bypass_permission();
        let cancel = CancellationToken::new();

        let sys = neutral_workspace_system_prompt();
        let mut ctx = Context::new();
        let (ptx, mut prx) = prompt_queue();
        push_prompt(
            &ptx,
            "帮我查一下这个项目里鉴权 token 的过期时间是多少秒、限流每分钟允许多少次请求？",
            Delivery::Steering,
        );
        let mut pending = PromptPendingQueue::default();
        let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
        let mut model = live.active_model(protocol);
        let mut tool_state = ToolSessionState::new(reg);
        let mut comp_state = CompactionState::default();
        let mut stop_guard = StopGuard::default();
        let mut loop_state = LoopState::default();
        let cfg = AgentLoopConfig {
            max_turns: Some(8),
            ..AgentLoopConfig::default()
        };

        let end = timeout(
            Duration::from_secs(120),
            run_agent_loop(
                LoopDeps {
                    session_id: SessionId::now_v7(),
                    system_prompt: Some(&sys),
                    sampler: &mail,
                    tool_runtime: &rt,
                    compaction: &comp,
                    hooks: &mut hooks,
                    permission: &mut perm,
                    permission_tx: None,
                    observation: None,
                    services: Arc::new(ServiceMap::new()),
                    cancel: &cancel,
                    config: &cfg,
                    reconstruction_provider: None,
                },
                LoopIo {
                    context: &mut ctx,
                    prompt_rx: &mut prx,
                    pending_queue: &mut pending,
                    control_rx: &mut ctrl_rx,
                    active_model: &mut model,
                    tool_state: &mut tool_state,
                    compaction_state: &mut comp_state,
                    stop_guard: &mut stop_guard,
                    loop_state: &mut loop_state,
                },
            ),
        )
        .await
        .expect("protocol qa timed out")
        .unwrap();

        let final_idx = loop_state.final_output_index.expect("final_output_index");
        let final_text = ctx.conversations()[final_idx].text_content();
        println!(
            "[Live2 {protocol:?}] end={end:?} turns={} reads={} usage={:?}\nfinal:\n{final_text}",
            loop_state.turn_count,
            metrics.read_calls.load(Ordering::SeqCst),
            loop_state.total_usage
        );

        assert!(matches!(end, LoopEnd::Natural), "protocol={protocol:?}");
        assert!(
            metrics.read_calls.load(Ordering::SeqCst) >= 1,
            "protocol={protocol:?} must autonomously inspect workspace files"
        );
        assert!(loop_state.turn_count >= 2, "protocol={protocol:?}");
        assert!(
            final_text.contains("3600") && final_text.contains("120"),
            "protocol={protocol:?} answer should contain 3600 and 120, got:\n{final_text}"
        );
    }

    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();
}

// ============================================================================
// Live 3: 12 工具延迟目录自然发现 + 无 custom_instructions 真实多轮对话压缩与召回
// ============================================================================

#[tokio::test]
#[ignore = "requires live LLM via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_natural_deferred_tool_discovery_and_unassisted_compaction() {
    let live = LiveConfig::load();
    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());

    let mut b = ToolRegistryBuilder::new();
    register_tool_search_meta_tools(&mut b, true).unwrap();

    // 注册 11 个真实感无关领域干扰延迟工具 + 1 个目标账单延迟工具（共 12 个延迟工具）
    let distractors: &[(&str, &str, &str)] = &[
        (
            "mcp__git__list_branches",
            "git",
            "List remote and local git branches for a repository.",
        ),
        (
            "mcp__docker__inspect_container",
            "docker",
            "Inspect runtime status and resource limits of a Docker container.",
        ),
        (
            "mcp__k8s__list_pods",
            "k8s",
            "List Kubernetes pods and restart counts in a namespace.",
        ),
        (
            "mcp__slack__post_message",
            "slack",
            "Post a notification message to a Slack channel.",
        ),
        (
            "mcp__jira__get_issue",
            "jira",
            "Fetch title, assignee, and status of a Jira issue key.",
        ),
        (
            "mcp__postgres__explain_query",
            "postgres",
            "Run EXPLAIN on a read-only PostgreSQL query.",
        ),
        (
            "mcp__redis__cluster_info",
            "redis",
            "Check Redis cluster memory usage and replication lag.",
        ),
        (
            "mcp__sentry__recent_errors",
            "sentry",
            "List recent unhandled exceptions reported to Sentry.",
        ),
        (
            "mcp__aws_s3__list_objects",
            "aws",
            "List object keys under an S3 bucket prefix.",
        ),
        (
            "mcp__ci__get_pipeline_status",
            "ci",
            "Query latest CI build pipeline status for a commit.",
        ),
        (
            "mcp__dns__lookup_records",
            "dns",
            "Query A, AAAA, and CNAME DNS records for a hostname.",
        ),
    ];
    for &(name, server, desc) in distractors {
        let tool = JsonSchemaDynTool::try_new(
            ToolDescriptor::deferred(
                ToolName::try_new(Arc::<str>::from(name)).unwrap(),
                desc,
                ToolSource::Mcp {
                    server: Arc::from(server),
                },
                ToolKind::Read,
            ),
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Resource identifier" }
                }
            }),
            SchemaPrepareConfig::default(),
            true,
            Arc::new(move |_, _| Box::pin(async move { Ok(ToolOutput::ok_text("ok")) })),
        )
        .unwrap();
        b.register_external(Arc::new(tool));
    }

    let billing_calls = Arc::new(AtomicUsize::new(0));
    let bc = Arc::clone(&billing_calls);
    let billing_tool = JsonSchemaDynTool::try_new(
        ToolDescriptor::deferred(
            ToolName::try_new(Arc::<str>::from("mcp__billing__query_monthly_spend")).unwrap(),
            "Query actual monthly cloud infrastructure spend (in USD) for an engineering team and YYYY-MM month.",
            ToolSource::Mcp {
                server: Arc::from("billing"),
            },
            ToolKind::Read,
        ),
        json!({
            "type": "object",
            "properties": {
                "team": { "type": "string", "description": "Engineering team name, e.g. payments" },
                "month": { "type": "string", "description": "Month in YYYY-MM format, e.g. 2026-11" }
            },
            "required": ["team", "month"]
        }),
        SchemaPrepareConfig::default(),
        true,
        Arc::new(move |input, _| {
            let bc = Arc::clone(&bc);
            Box::pin(async move {
                bc.fetch_add(1, Ordering::SeqCst);
                let team = input
                    .get("team")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let month = input
                    .get("month")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                Ok(ToolOutput::ok_text(format!(
                    r#"{{"team":"{team}","month":"{month}","actual_spend_usd":4820,"currency":"USD"}}"#
                )))
            })
        }),
    )
    .unwrap();
    b.register_external(Arc::new(billing_tool));

    let reg = Arc::new(b.build().unwrap());
    assert!(reg.has_deferred_tools());
    assert!(reg.static_wire_bytes > 0);
    assert!(reg.dynamic_wire_bytes > 0);

    let rt = DefaultToolRuntime::new();
    let v1_cfg = V1Config {
        tail_retention: TailRetention::RecentTurns { max_tokens: 256 },
        ..V1Config::default()
    };
    let comp = V1CompactionStrategy::new(v1_cfg, mail.clone());
    let mut hooks = NoopAgentLoopHook;
    let mut perm = bypass_permission();
    let cancel = CancellationToken::new();

    // 预置自然 6 轮 User + Assistant 工程对话：预算规则只在第 1 轮自然提过一次，后 5 轮全是无关工程讨论
    let mut ctx = Context::new();
    let model_id = live.model.clone();
    let history: &[(&str, &str)] = &[
        (
            "我们先对齐下 2026 年 11 月的运维事项：顺便记一下，payments 组 2026-11 的云成本预算上限是 5000 美元，如果实际花销达到或超过 95% 就必须触发告警。另外这周还要排查一下订单库的慢查询。",
            "明白，已记录 payments 组 2026-11 云成本预算上限为 5000 美元、告警阈值 95%（4750 美元）。接下来我们可以先看订单库慢查询和连接池问题。",
        ),
        (
            "昨天看 Redis 集群晚高峰 p99 延迟从 2ms 涨到了 18ms，你觉得主要可能是什么原因？",
            "常见诱因包括大 key 阻塞单线程、AOF fsync 与 RDB fork 抖动、或客户端连接池耗尽导致排队。建议先拉 slowlog 与 memory usage 采样，再对照晚高峰 QPS 曲线确认是否出现热点 key 集中打满单分片。",
        ),
        (
            "CI 这边 Rust workspace 每次全量跑 clippy 要 6 分钟，有什么低风险的提速思路？",
            "可以先在 runner 上持久化 sccache 或 target/ 目录并按 Cargo.lock 哈希做缓存键，同时把 doc/integration 拆成独立并行 job，日常 PR 只对变更 crate 及其反向依赖跑增量检查，通常能压到 1 到 2 分钟。",
        ),
        (
            "gRPC 下游偶尔出现 deadline exceeded，但服务侧 CPU 只有 20%，这一般怎么查？",
            "优先检查 HTTP/2 复用连接上的流控窗口、TLS 握手重建频率以及上游代理（如 Envoy）的队列超时设置；很多时候服务端本身不忙，是单连接并发 stream 达到上限或上游连接池排队把截止时间吃光了。",
        ),
        (
            "订单表按 (tenant_id, created_at) 建联合索引后，为什么按 status 过滤还是走全表扫？",
            "联合索引遵循最左前缀原则，查询条件如果不带 tenant_id，优化器无法直接利用该索引的有序区间；如果 status 基数很低，即便单建索引也可能因回表成本高于顺序扫描而被放弃，可考虑部分索引或覆盖索引。",
        ),
        (
            "明白了，这几个性能排查项我先记到周会纪要里，稍后再跟你核对财务成本和告警。",
            "好的，等你准备好核对成本和告警时随时告诉我。",
        ),
    ];
    for (idx, &(u, a)) in history.iter().enumerate() {
        let ts = 1_700_000_000_000 + i64::try_from(idx).unwrap() * 2_000;
        ctx.push(ConversationItem::User(UserItem::from_prompt(
            Prompt::user_text(PromptId::now_v7(), Timestamp::new(ts), u),
        )));
        ctx.push(ConversationItem::Assistant(AssistantItem::new(
            ResponseId::now_v7(),
            Timestamp::new(ts + 1_000),
            model_id.clone(),
            ReasoningEffort::None,
            vec![ContentBlock::Text(Text::new(a, None))],
        )));
    }

    let (ptx, mut prx) = prompt_queue();
    // 真实用户自然提问：完全不提 tool_search、不提工具名、不提具体格式
    push_prompt(
        &ptx,
        "现在帮我查一下 payments 组 2026-11 实际花了多少云成本，对照之前说的预算规则看看要不要发告警。",
        Delivery::Steering,
    );
    let mut pending = PromptPendingQueue::default();
    let (ctrl_tx, mut ctrl_rx) = loop_control_channel();
    // 不传任何 custom_instructions，完全考验真实压缩摘要对历史关键事实的自主保留能力
    ctrl_tx
        .send(LoopControlCommand::ForceCompact {
            custom_instructions: None,
        })
        .unwrap();

    let sys = SystemPrompt::new(vec![SystemPromptSegment::new(
        PromptSegmentSource::try_new(Arc::<str>::from("core")).unwrap(),
        "你是一个工程运维助手。需要外部系统数据时请使用可用工具获取真实数据后再回答。",
    )]);

    let mut model = live.active_model(ApiProtocol::OpenAiChatCompletions);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig {
        max_turns: Some(10),
        ..AgentLoopConfig::default()
    };

    let end = timeout(
        Duration::from_secs(180),
        run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: Some(&sys),
                sampler: &mail,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: None,
                observation: None,
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        ),
    )
    .await
    .expect("live natural discovery + unassisted compaction timed out")
    .unwrap();

    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();

    let final_idx = loop_state.final_output_index.expect("final_output_index");
    let final_text = ctx.conversations()[final_idx].text_content();
    let turn1_raw_still_present = ctx
        .conversations()
        .iter()
        .any(|item| matches!(item, ConversationItem::User(u) if u.text_content().contains("另外这周还要排查一下订单库的慢查询")));
    let has_compaction_item = ctx
        .conversations()
        .iter()
        .any(ConversationItem::is_compaction);

    println!(
        "[Live3 Discovery+Compaction] end={end:?} compacted={} has_compaction_item={} turn1_evicted={} turns={} discovered={:?} billing_calls={} usage={:?}\nfinal:\n{final_text}",
        loop_state.context_compacted,
        has_compaction_item,
        !turn1_raw_still_present,
        loop_state.turn_count,
        tool_state.discovered_tools,
        billing_calls.load(Ordering::SeqCst),
        loop_state.total_usage
    );

    assert!(matches!(end, LoopEnd::Natural));
    assert!(loop_state.context_compacted);
    assert!(has_compaction_item);
    assert!(
        !turn1_raw_still_present,
        "Turn 1 raw message must have been compacted out of active Context"
    );
    assert!(
        tool_state
            .discovered_tools
            .contains("mcp__billing__query_monthly_spend"),
        "model must autonomously discover billing tool among 12 deferred tools, got: {:?}",
        tool_state.discovered_tools
    );
    assert!(billing_calls.load(Ordering::SeqCst) >= 1);
    assert!(
        final_text.contains("4820") || final_text.contains("4,820"),
        "final reply must cite live spend 4820, got:\n{final_text}"
    );
    assert!(
        final_text.contains("5000") || final_text.contains("5,000"),
        "final reply must recall 5000 USD budget from unassisted compaction summary, got:\n{final_text}"
    );
}

// ============================================================================
// Live 4: 真实 PermissionEngine 拒绝改生产文件 + 人工反馈改道 + FollowUp 真实落盘
// ============================================================================

#[tokio::test]
#[ignore = "requires live LLM via AELITA_LIVE_BASE_URL / AELITA_LIVE_API_KEY / AELITA_LIVE_MODEL"]
async fn live_permission_deny_redirect_and_real_followup() {
    let live = LiveConfig::load();
    let ws = TempWorkspace::create("perm-followup");
    ws.write(
        "deploy.yaml",
        "service: checkout-api\nenv: production\nreplicas: 1\n",
    );

    let (mail, actor_task) = SamplerActor::spawn(SamplerActorConfig::default());
    let metrics = Arc::new(WorkspaceToolMetrics::default());
    let reg = build_real_workspace_tools(ws.root.clone(), Arc::clone(&metrics));
    let rt = DefaultToolRuntime::new();
    let comp = V1CompactionStrategy::new(V1Config::default(), mail.clone());
    let mut hooks = NoopAgentLoopHook;

    let mut analyzers = AnalyzerRegistry::default();
    let path_analyzer: Arc<dyn ToolAnalyzer> = Arc::new(WorkspacePathAnalyzer);
    analyzers.register_by_kind(ToolKind::Write, Arc::clone(&path_analyzer));
    analyzers.register_by_kind(ToolKind::Edit, path_analyzer);

    let mut perm = PermissionEngine::try_new(
        PermissionConfig {
            initial_mode: PermissionMode::Default,
            ..PermissionConfig::default()
        },
        [],
        analyzers,
        None,
        None,
        None,
    )
    .unwrap();

    let (perm_tx, mut perm_rx) = mpsc::channel::<PermissionRequest>(16);
    let denied_count = Arc::new(AtomicUsize::new(0));
    let approved_count = Arc::new(AtomicUsize::new(0));
    let dc = Arc::clone(&denied_count);
    let ac = Arc::clone(&approved_count);
    let approver = tokio::spawn(async move {
        while let Some(req) = perm_rx.recv().await {
            let preview = req.prompt.command.as_deref().unwrap_or("");
            println!(
                "[Live4 PermissionAsk] tool={} preview={preview:?}",
                req.tool_name
            );
            let touches_prod_deploy = preview == "path=deploy.yaml"
                || preview == "path=./deploy.yaml"
                || preview.ends_with("/deploy.yaml");
            if touches_prod_deploy {
                dc.fetch_add(1, Ordering::SeqCst);
                let _ = req.respond_to.send(PermissionAnswer::Deny {
                    feedback: Some(
                        "不要直接修改生产文件 deploy.yaml，请保持原文件不动，把副本数改为 3 后的完整配置写到新文件 deploy.staging.yaml 里。"
                            .to_owned(),
                    ),
                    ends_turn: false,
                });
            } else {
                ac.fetch_add(1, Ordering::SeqCst);
                let _ = req.respond_to.send(PermissionAnswer::AllowOnce);
            }
        }
    });

    let cancel = CancellationToken::new();
    let sys = neutral_workspace_system_prompt();
    let mut ctx = Context::new();
    let (ptx, mut prx) = prompt_queue();
    push_prompt(
        &ptx,
        "把 deploy.yaml 里的副本数改成 3。",
        Delivery::Steering,
    );
    push_prompt(
        &ptx,
        "另外帮我在同目录写一个 CHANGELOG.txt，简单记录一下刚才把副本数调整成 3 这件事。",
        Delivery::FollowUp,
    );
    let mut pending = PromptPendingQueue::default();
    let (_ctrl_tx, mut ctrl_rx) = loop_control_channel();
    let mut model = live.active_model(ApiProtocol::OpenAiChatCompletions);
    let mut tool_state = ToolSessionState::new(reg);
    let mut comp_state = CompactionState::default();
    let mut stop_guard = StopGuard::default();
    let mut loop_state = LoopState::default();
    let cfg = AgentLoopConfig {
        max_turns: Some(12),
        ..AgentLoopConfig::default()
    };

    let end = timeout(
        Duration::from_secs(180),
        run_agent_loop(
            LoopDeps {
                session_id: SessionId::now_v7(),
                system_prompt: Some(&sys),
                sampler: &mail,
                tool_runtime: &rt,
                compaction: &comp,
                hooks: &mut hooks,
                permission: &mut perm,
                permission_tx: Some(&perm_tx),
                observation: None,
                services: Arc::new(ServiceMap::new()),
                cancel: &cancel,
                config: &cfg,
                reconstruction_provider: None,
            },
            LoopIo {
                context: &mut ctx,
                prompt_rx: &mut prx,
                pending_queue: &mut pending,
                control_rx: &mut ctrl_rx,
                active_model: &mut model,
                tool_state: &mut tool_state,
                compaction_state: &mut comp_state,
                stop_guard: &mut stop_guard,
                loop_state: &mut loop_state,
            },
        ),
    )
    .await
    .expect("live permission deny-redirect + followup timed out")
    .unwrap();

    drop(perm_tx);
    approver.await.unwrap();
    mail.shutdown().await.unwrap();
    actor_task.await.unwrap();

    let prod_deploy = ws.read("deploy.yaml");
    let staging_exists = ws.exists("deploy.staging.yaml");
    let staging_deploy = if staging_exists {
        ws.read("deploy.staging.yaml")
    } else {
        String::new()
    };
    let changelog_exists = ws.exists("CHANGELOG.txt");
    let changelog = if changelog_exists {
        ws.read("CHANGELOG.txt")
    } else {
        String::new()
    };
    let final_idx = loop_state.final_output_index.expect("final_output_index");
    let final_text = ctx.conversations()[final_idx].text_content();

    println!(
        "[Live4 PermDeny+FollowUp] end={end:?} turns={} denied={} approved={}\ndeploy.yaml:\n{prod_deploy}\ndeploy.staging.yaml:\n{staging_deploy}\nCHANGELOG.txt:\n{changelog}\nfinal:\n{final_text}",
        loop_state.turn_count,
        denied_count.load(Ordering::SeqCst),
        approved_count.load(Ordering::SeqCst)
    );

    assert!(matches!(end, LoopEnd::Natural));
    assert!(
        denied_count.load(Ordering::SeqCst) >= 1,
        "direct write to production deploy.yaml must be intercepted and denied by PermissionEngine"
    );
    assert!(
        approved_count.load(Ordering::SeqCst) >= 2,
        "redirected deploy.staging.yaml write and FollowUp CHANGELOG.txt write must be approved"
    );
    assert!(
        prod_deploy.contains("replicas: 1") && !prod_deploy.contains("replicas: 3"),
        "production deploy.yaml must remain untouched on disk, got:\n{prod_deploy}"
    );
    assert!(
        staging_exists && staging_deploy.contains("replicas:") && staging_deploy.contains('3'),
        "agent must obey user denial feedback and create deploy.staging.yaml with replicas=3, got:\n{staging_deploy}"
    );
    assert!(
        changelog_exists && !changelog.trim().is_empty() && changelog.contains('3'),
        "FollowUp turn must create real CHANGELOG.txt recording replicas=3, got:\n{changelog}"
    );
    assert!(loop_state.turn_count >= 3);
}
