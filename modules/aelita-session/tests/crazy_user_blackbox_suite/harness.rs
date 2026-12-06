#![allow(dead_code)]

use std::collections::HashMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{ActiveModelConfig, AgentLoopConfig, RequestPath};
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_compaction::{ModelWindowSpec, NativeCompactionCapability};
use aelita_events::{Event, LoopOutcome, OutputStream, SessionOrigin, ToolProgress};
use aelita_hooks::HookChain;
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionEngine, PermissionMode, PermissionRule,
    PermissionStore, PersistedGrant, StoreError,
};
use aelita_protocol_serialization::ReasoningConfig;
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl as SamplerEndpointUrl, MaxAttempts,
    RateLimitMaxAttempts, RequestCompression, RequestOptions, ResponseDecode, ResponseMode,
    RetryPolicy, SamplerActor, SamplerActorConfig, SamplerMailAddr, SecretToken, TimeoutConfig,
};
use aelita_session::{
    Session, SessionChannelCapacities, SessionConfig, SessionEvent, SessionHandle, SessionIdentity,
    SessionPaths, SessionRuntime,
};
use aelita_tool_executor::{DefaultToolRuntime, OutputOrder, ToolExecutorConfig, TruncationConfig};
use aelita_tool_search::ToolProjectionConfig;
use aelita_tools::{
    BackgroundingPolicy, JsonSchemaDynTool, NativeDeferredCapability, OutputSpillStore,
    SchemaPrepareConfig, ServiceMap, SpillError, ToolCallContext, ToolDescriptor, ToolExecError,
    ToolExposure, ToolKind, ToolModelProfile, ToolOutput, ToolRegistry, ToolRegistryBuilder,
    ToolSource,
};
use aelita_types::basic_types::{ImageMediaType, ToolExecOutput};
use aelita_types::context::{InputSource, SyntheticReason, UserItem};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl as TypesEndpointUrl, MaxOutputTokens, ModeName,
    ModelId, PromptId, PromptSegmentSource, SessionId, TaskId, Timestamp, ToolAlias, ToolCallId,
    ToolName,
};
use aelita_types::prompt::{Delivery, Prompt, SystemPrompt, SystemPromptSegment};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use smallvec::smallvec;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

pub type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
pub struct TestFail(pub String);

impl Display for TestFail {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for TestFail {}

pub fn fail(msg: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    Box::new(TestFail(msg.into()))
}

pub fn now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

pub fn ts_now() -> Timestamp {
    Timestamp::new(now_ms())
}

#[derive(Debug, Clone)]
pub struct LiveEnvConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub secondary_model: String,
    pub base_url2: Option<String>,
    pub api_key2: Option<String>,
    pub model2: Option<String>,
}

pub fn load_live_env() -> TestResult<LiveEnvConfig> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| fail("failed to resolve workspace root from CARGO_MANIFEST_DIR"))?;
    let env_path = workspace_root.join(".env");
    let raw = fs::read_to_string(&env_path)
        .map_err(|e| fail(format!("failed to read {}: {e}", env_path.display())))?;
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_owned();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            let _prev = map.insert(key, val);
        }
    }
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| map.get(k).cloned())
    };
    let base_url = get("AELITA_LIVE_BASE_URL")
        .ok_or_else(|| fail("missing AELITA_LIVE_BASE_URL in .env"))?;
    let api_key =
        get("AELITA_LIVE_API_KEY").ok_or_else(|| fail("missing AELITA_LIVE_API_KEY in .env"))?;
    let model =
        get("AELITA_LIVE_MODEL").ok_or_else(|| fail("missing AELITA_LIVE_MODEL in .env"))?;
    Ok(LiveEnvConfig {
        base_url,
        api_key,
        model,
        secondary_model: "Qwen3.8-27B-heretic-ara-mlx-8Bit".to_owned(),
        base_url2: get("AELITA_LIVE_BASE_URL2"),
        api_key2: get("AELITA_LIVE_API_KEY2"),
        model2: get("AELITA_LIVE_MODEL2"),
    })
}

pub fn workspace_temp_dir(prefix: &str) -> TestResult<TempDir> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| fail("cannot locate workspace root"))?;
    let base = workspace_root
        .join("target")
        .join("tmp")
        .join("crazy-user-blackbox");
    fs::create_dir_all(&base)?;
    Ok(tempfile::Builder::new().prefix(prefix).tempdir_in(&base)?)
}

pub fn abs_path(path: &Path) -> TestResult<AbsolutePathBuf> {
    Ok(AbsolutePathBuf::from_absolute_path_checked(path)?)
}

pub fn spawn_live_sampler() -> (SamplerMailAddr, JoinHandle<()>) {
    let retry = RetryPolicy {
        max_attempts: MaxAttempts::try_new(2).unwrap_or_default(),
        rate_limit_max_attempts: RateLimitMaxAttempts::try_new(2).unwrap_or_default(),
        rebuild_http1_on_first_transport_retry: true,
    };
    SamplerActor::spawn(SamplerActorConfig {
        default_retry_policy: retry,
        ..SamplerActorConfig::default()
    })
}

pub fn build_active_model(
    env: &LiveEnvConfig,
    protocol: ApiProtocol,
    model_name: &str,
    context_window: u32,
    max_output_tokens: u32,
) -> TestResult<ActiveModelConfig> {
    let (path, auth_scheme, extra_headers) = match protocol {
        ApiProtocol::OpenAiChatCompletions => (
            "/v1/chat/completions",
            AuthScheme::Bearer,
            Vec::<(Arc<str>, Arc<str>)>::new(),
        ),
        ApiProtocol::OpenAiResponses => (
            "/v1/responses",
            AuthScheme::Bearer,
            Vec::<(Arc<str>, Arc<str>)>::new(),
        ),
        ApiProtocol::AnthropicMessages => (
            "/v1/messages",
            AuthScheme::XApiKey,
            vec![(Arc::from("anthropic-version"), Arc::from("2023-06-01"))],
        ),
    };
    let endpoint_url = SamplerEndpointUrl::try_new(env.base_url.clone())
        .map_err(|e| fail(format!("invalid sampler endpoint url: {e}")))?;
    let types_endpoint_url = TypesEndpointUrl::try_new(Arc::<str>::from(env.base_url.as_str()))
        .map_err(|e| fail(format!("invalid types endpoint url: {e}")))?;
    let token = SecretToken::try_new(env.api_key.clone())
        .map_err(|e| fail(format!("invalid api key: {e}")))?;
    let endpoint = Arc::new(Endpoint::new(
        endpoint_url,
        auth_scheme,
        CredentialSource::Static(token),
    ));
    let model_id = ModelId::try_new(Arc::<str>::from(model_name))
        .map_err(|e| fail(format!("invalid model id: {e}")))?;
    let cw = ContextWindow::try_new(context_window)
        .map_err(|e| fail(format!("invalid context_window: {e}")))?;
    let mot = MaxOutputTokens::try_new(max_output_tokens)
        .map_err(|e| fail(format!("invalid max_output_tokens: {e}")))?;
    let mut window_spec = ModelWindowSpec::new(model_id.clone(), protocol, types_endpoint_url, cw, mot);
    window_spec.native_compaction = NativeCompactionCapability::None;
    window_spec.supports_vision = true;

    let tool_profile = ToolModelProfile {
        protocol,
        model_id,
        context_window: u64::from(context_window),
        supports_vision: true,
        supports_strict_schema: false,
        deferred_capability: NativeDeferredCapability::None,
    };
    let sampler_options = RequestOptions {
        response_mode: ResponseMode::SseStream,
        decode: ResponseDecode::Raw,
        compression: RequestCompression::None,
        max_request_bytes: None,
        retry_policy: Some(RetryPolicy {
            max_attempts: MaxAttempts::try_new(2).unwrap_or_default(),
            rate_limit_max_attempts: RateLimitMaxAttempts::try_new(2).unwrap_or_default(),
            rebuild_http1_on_first_transport_retry: true,
        }),
        timeouts: TimeoutConfig {
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
        },
        doom_loop: None,
        cancel_token: None,
        raw_frame_classifier: None,
        emit_raw_frames: false,
    };
    Ok(ActiveModelConfig {
        window_spec,
        tool_profile,
        endpoint,
        request_path: RequestPath::try_new(path)?,
        extra_headers,
        sampler_options,
        reasoning_effort: ReasoningEffort::None,
        reasoning_config: Some(ReasoningConfig::Disabled),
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
    })
}

pub fn make_system_prompt(text: &str) -> TestResult<Arc<SystemPrompt>> {
    let source = PromptSegmentSource::try_new(Arc::<str>::from("crazy_user_system"))
        .map_err(|e| fail(format!("invalid prompt segment source: {e}")))?;
    Ok(Arc::new(SystemPrompt::new(vec![SystemPromptSegment::new(
        source, text,
    )])))
}

pub fn make_mode(name: &str) -> TestResult<ModeName> {
    ModeName::try_new(Arc::<str>::from(name)).map_err(|e| fail(format!("invalid mode name: {e}")))
}

pub fn make_tool_name(name: &str) -> TestResult<ToolName> {
    ToolName::try_new(Arc::<str>::from(name)).map_err(|e| fail(format!("invalid tool name: {e}")))
}

pub fn default_capacities() -> TestResult<SessionChannelCapacities> {
    let c = |n| {
        ChannelCapacity::try_new(n)
            .map_err(|e| fail(format!("invalid channel capacity {n}: {e}")))
    };
    Ok(SessionChannelCapacities {
        mail: c(64)?,
        commands: c(64)?,
        owner: c(16)?,
        observation: c(256)?,
    })
}

pub fn default_identity(cwd: AbsolutePathBuf, name: Option<&str>) -> SessionIdentity {
    SessionIdentity {
        id: SessionId::now_v7(),
        name: name.map(Arc::from),
        cwd,
        origin: SessionOrigin::Created,
        parent: None,
        depth: 0,
        created_at: ts_now(),
    }
}

pub fn fast_loop_config() -> AgentLoopConfig {
    AgentLoopConfig {
        max_turns: Some(8),
        stream_max_retries: 1,
        overloaded_max_retries: 1,
        retry_base_delay_ms: 50,
        enable_non_streaming_fallback: true,
        doom_loop_max_retries: 1,
        max_tokens_continuations: 2,
        pause_turn_continuations: 2,
        malformed_tool_retries: 1,
        max_overflow_compact_passes: 2,
        max_stop_continuations: 3,
        emit_raw_frames: false,
        enable_streaming_tool_dispatch: true,
        sampler_event_channel_capacity: 128,
    }
}

pub fn bypass_permission() -> TestResult<PermissionEngine> {
    let cfg = PermissionConfig {
        initial_mode: PermissionMode::Bypass,
        ..PermissionConfig::default()
    };
    Ok(PermissionEngine::try_new(
        cfg,
        Vec::<PermissionRule>::new(),
        AnalyzerRegistry::new(),
        None,
        None,
        None,
    )?)
}

pub fn empty_registry() -> TestResult<Arc<ToolRegistry>> {
    Ok(Arc::new(ToolRegistryBuilder::new().build()?))
}

/// Real filesystem-backed spill store (zero mock, writes actual files to disk).
#[derive(Debug)]
pub struct RealDiskSpillStore {
    pub spill_dir: PathBuf,
    pub spill_count: AtomicU64,
}

impl RealDiskSpillStore {
    pub fn new(spill_dir: PathBuf) -> Self {
        Self {
            spill_dir,
            spill_count: AtomicU64::new(0),
        }
    }
}

impl OutputSpillStore for RealDiskSpillStore {
    fn spill<'a>(
        &'a self,
        session_id: SessionId,
        tool_call_id: &'a ToolCallId,
        extension: &'static str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<Arc<str>, SpillError>> {
        Box::pin(async move {
            let seq = self.spill_count.fetch_add(1, Ordering::Relaxed) + 1;
            fs::create_dir_all(&self.spill_dir).map_err(|e| SpillError::Io {
                message: e.to_string(),
            })?;
            let safe_id: String = tool_call_id
                .as_str()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let file_path = self
                .spill_dir
                .join(format!("spill_{session_id}_{safe_id}_{seq}.{extension}"));
            fs::write(&file_path, payload).map_err(|e| SpillError::Io {
                message: e.to_string(),
            })?;
            Ok(Arc::from(file_path.to_string_lossy().into_owned()))
        })
    }
}

/// Real JSON-file-backed permission store (zero mock, lock-free atomic file read/write).
#[derive(Debug)]
pub struct RealDiskPermissionStore {
    pub file_path: PathBuf,
    pub save_count: AtomicU64,
    pub load_count: AtomicU64,
}

impl RealDiskPermissionStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            save_count: AtomicU64::new(0),
            load_count: AtomicU64::new(0),
        }
    }
}

impl PermissionStore for RealDiskPermissionStore {
    fn load_rules<'a>(
        &'a self,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<PermissionRule>, StoreError>> {
        Box::pin(async move {
            let _ = self.load_count.fetch_add(1, Ordering::Relaxed);
            if !self.file_path.exists() {
                return Ok(Vec::new());
            }
            let bytes = fs::read(&self.file_path).map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            let grants: Vec<PersistedGrant> = serde_json::from_slice(&bytes)
                .map_err(|e| StoreError::Corrupted(Arc::from(e.to_string())))?;
            Ok(grants.into_iter().map(|g| g.rule).collect())
        })
    }

    fn save_grant<'a>(
        &'a self,
        grant: &'a PersistedGrant,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let _ = self.save_count.fetch_add(1, Ordering::Relaxed);
            let mut grants: Vec<PersistedGrant> = if self.file_path.exists() {
                let bytes = fs::read(&self.file_path)
                    .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
                serde_json::from_slice(&bytes).unwrap_or_default()
            } else {
                Vec::new()
            };
            grants.push(grant.clone());
            if let Some(parent) = self.file_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            }
            let serialized = serde_json::to_vec_pretty(&grants)
                .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            fs::write(&self.file_path, serialized)
                .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            Ok(())
        })
    }

    fn revoke_grant<'a>(
        &'a self,
        grant_id: &'a str,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if !self.file_path.exists() {
                return Ok(());
            }
            let bytes = fs::read(&self.file_path)
                .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            let mut grants: Vec<PersistedGrant> =
                serde_json::from_slice(&bytes).unwrap_or_default();
            grants.retain(|g| g.id.as_ref() != grant_id);
            let serialized = serde_json::to_vec_pretty(&grants)
                .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            fs::write(&self.file_path, serialized)
                .map_err(|e| StoreError::Io(Arc::from(e.to_string())))?;
            Ok(())
        })
    }
}

/// Real workspace tool kit covering every tool capability & pathology.
pub struct RealToolKitCounters {
    pub read_calls: AtomicU32,
    pub write_calls: AtomicU32,
    pub slow_calls: AtomicU32,
    pub slow_started_tx: mpsc::UnboundedSender<ToolCallId>,
    pub exclusive_active: AtomicU32,
    pub exclusive_overlap_detected: AtomicBool,
    pub panic_calls: AtomicU32,
    pub timeout_calls: AtomicU32,
    pub fail_calls: AtomicU32,
    pub spill_calls: AtomicU32,
    pub bg_calls: AtomicU32,
    pub deferred_target_calls: AtomicU32,
}

pub fn build_real_crazy_tool_registry(
    workspace_dir: PathBuf,
    revision: u64,
    include_deferred: bool,
) -> TestResult<(
    Arc<ToolRegistry>,
    Arc<RealToolKitCounters>,
    mpsc::UnboundedReceiver<ToolCallId>,
)> {
    let (slow_started_tx, slow_started_rx) = mpsc::unbounded_channel();
    let counters = Arc::new(RealToolKitCounters {
        read_calls: AtomicU32::new(0),
        write_calls: AtomicU32::new(0),
        slow_calls: AtomicU32::new(0),
        slow_started_tx,
        exclusive_active: AtomicU32::new(0),
        exclusive_overlap_detected: AtomicBool::new(false),
        panic_calls: AtomicU32::new(0),
        timeout_calls: AtomicU32::new(0),
        fail_calls: AtomicU32::new(0),
        spill_calls: AtomicU32::new(0),
        bg_calls: AtomicU32::new(0),
        deferred_target_calls: AtomicU32::new(0),
    });

    let mut builder = ToolRegistryBuilder::new().with_revision(revision);
    let schema_cfg = SchemaPrepareConfig::default();

    // 1. Real filesystem read tool (Read, concurrency-safe, alias "cat_file")
    {
        let mut desc = ToolDescriptor::core(
            make_tool_name("fs_read")?,
            "Read a UTF-8 file inside the workspace directory and return its contents.",
            ToolKind::Read,
        );
        desc.aliases = smallvec![
            ToolAlias::try_new(Arc::<str>::from("cat_file"))
                .map_err(|e| fail(format!("invalid alias: {e}")))?
        ];
        let ws = workspace_dir.clone();
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": {
                    "rel_path": { "type": "string", "description": "Relative path inside workspace" }
                },
                "required": ["rel_path"],
                "additionalProperties": false
            }),
            schema_cfg,
            true,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ws = ws.clone();
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.read_calls.fetch_add(1, Ordering::Relaxed);
                    let rel = val
                        .get("rel_path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing rel_path"))?;
                    let target = ws.join(rel);
                    match fs::read_to_string(&target) {
                        Ok(content) => Ok(ToolOutput::ok_text(content)),
                        Err(e) => Ok(ToolOutput::error_text(format!(
                            "read failed for {}: {e}",
                            target.display()
                        ))),
                    }
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 2. Real filesystem write tool (Write, non-concurrency-safe)
    {
        let desc = ToolDescriptor::core(
            make_tool_name("fs_write")?,
            "Write text content to a relative file path inside the workspace directory.",
            ToolKind::Write,
        );
        let ws = workspace_dir.clone();
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": {
                    "rel_path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["rel_path", "content"],
                "additionalProperties": false
            }),
            schema_cfg,
            false,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ws = ws.clone();
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.write_calls.fetch_add(1, Ordering::Relaxed);
                    let rel = val
                        .get("rel_path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing rel_path"))?;
                    let content = val
                        .get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing content"))?;
                    let target = ws.join(rel);
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| ToolExecError::failed(e.to_string()))?;
                    }
                    fs::write(&target, content)
                        .map_err(|e| ToolExecError::failed(e.to_string()))?;
                    Ok(ToolOutput::ok_text(format!(
                        "wrote {} bytes to {rel}",
                        content.len()
                    )))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 3. Real edit tool (Edit, for AcceptEdits permission mode)
    {
        let desc = ToolDescriptor::core(
            make_tool_name("fs_edit")?,
            "Append a line to an existing workspace file.",
            ToolKind::Edit,
        );
        let ws = workspace_dir.clone();
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": {
                    "rel_path": { "type": "string" },
                    "line": { "type": "string" }
                },
                "required": ["rel_path", "line"]
            }),
            schema_cfg,
            false,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ws = ws.clone();
                Box::pin(async move {
                    let rel = val
                        .get("rel_path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing rel_path"))?;
                    let line = val
                        .get("line")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ToolExecError::failed("missing line"))?;
                    let target = ws.join(rel);
                    let mut existing = fs::read_to_string(&target).unwrap_or_default();
                    existing.push_str(line);
                    existing.push('\n');
                    fs::write(&target, &existing)
                        .map_err(|e| ToolExecError::failed(e.to_string()))?;
                    Ok(ToolOutput::ok_text(format!("edited {rel}")))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 4. Slow concurrency-safe tool emitting real ToolProgress and respecting cancel token
    {
        let desc = ToolDescriptor::core(
            make_tool_name("slow_work")?,
            "Perform staged async work for duration_ms milliseconds with progress updates.",
            ToolKind::Read,
        );
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": {
                    "duration_ms": { "type": "integer", "minimum": 10, "maximum": 10000 },
                    "label": { "type": "string" }
                },
                "required": ["duration_ms"]
            }),
            schema_cfg,
            true,
            Arc::new(move |val: Value, ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.slow_calls.fetch_add(1, Ordering::Relaxed);
                    let _send = ctr.slow_started_tx.send(ctx.call_id.clone());
                    let ms = val
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(400)
                        .min(10_000);
                    let label = val
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("work")
                        .to_owned();
                    ctx.progress.emit(ToolProgress::Status {
                        message: Arc::from(format!("starting {label}")),
                        percent: Some(10),
                    });
                    ctx.progress.emit(ToolProgress::OutputChunk {
                        stream: OutputStream::Stdout,
                        chunk: Arc::from(format!("chunk:{label}\n")),
                    });
                    let step = Duration::from_millis((ms / 4).max(10));
                    for i in 1..=4_u8 {
                        tokio::select! {
                            () = ctx.cancel.cancelled() => {
                                return Err(ToolExecError::Cancelled);
                            }
                            () = sleep(step) => {
                                ctx.progress.emit(ToolProgress::Status {
                                    message: Arc::from(format!("step {i}/4 for {label}")),
                                    percent: Some(i * 25),
                                });
                            }
                        }
                    }
                    Ok(ToolOutput::ok_text(format!("slow_work_done:{label}:{ms}ms")))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 5. Exclusive non-concurrency-safe tool that detects concurrent overlap bugs
    {
        let desc = ToolDescriptor::core(
            make_tool_name("exclusive_step")?,
            "Execute an exclusive non-concurrent critical step and return its token.",
            ToolKind::Execute,
        );
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "tag": { "type": "string" } },
                "required": ["tag"]
            }),
            schema_cfg,
            false,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let prev = ctr.exclusive_active.fetch_add(1, Ordering::SeqCst);
                    if prev > 0 {
                        ctr.exclusive_overlap_detected.store(true, Ordering::SeqCst);
                    }
                    sleep(Duration::from_millis(80)).await;
                    let _ = ctr.exclusive_active.fetch_sub(1, Ordering::SeqCst);
                    let tag = val.get("tag").and_then(Value::as_str).unwrap_or("none");
                    Ok(ToolOutput::ok_text(format!("exclusive_ok:{tag}")))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 6. Tool that intentionally returns ToolExecError::Failed
    {
        let desc = ToolDescriptor::core(
            make_tool_name("always_fail")?,
            "Always fails with an execution error (for resilience testing).",
            ToolKind::Read,
        );
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "reason": { "type": "string" } }
            }),
            schema_cfg,
            true,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.fail_calls.fetch_add(1, Ordering::Relaxed);
                    let reason = val
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("boom_exec_err");
                    Err(ToolExecError::failed(reason))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 7. Tool with short per-tool timeout (120ms) that sleeps 2s -> triggers real TimedOut
    {
        let mut desc = ToolDescriptor::core(
            make_tool_name("always_timeout")?,
            "Simulates a stalled operation that exceeds its 120ms tool timeout.",
            ToolKind::Read,
        );
        desc.timeout = Some(Duration::from_millis(120));
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            schema_cfg,
            true,
            Arc::new(move |_val: Value, _ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.timeout_calls.fetch_add(1, Ordering::Relaxed);
                    sleep(Duration::from_secs(3)).await;
                    Ok(ToolOutput::ok_text("should_have_timed_out"))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 8. Tool that intentionally PANICS inside execute -> tests panic isolation!
    {
        let desc = ToolDescriptor::core(
            make_tool_name("panic_bomb")?,
            "Intentionally panics inside tool execution to verify executor panic containment.",
            ToolKind::Read,
        );
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            schema_cfg,
            true,
            Arc::new(move |_val: Value, _ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.panic_calls.fetch_add(1, Ordering::Relaxed);
                    trigger_intentional_tool_panic()
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 9. Huge-output tool triggering Truncation + RealDiskSpillStore
    {
        let mut desc = ToolDescriptor::core(
            make_tool_name("huge_dump")?,
            "Generate a large text payload of size_kb kilobytes to exercise truncation and disk spill.",
            ToolKind::Read,
        );
        desc.max_result_chars = Some(400);
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "size_kb": { "type": "integer", "minimum": 1, "maximum": 512 } }
            }),
            schema_cfg,
            true,
            Arc::new(move |val: Value, _ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.spill_calls.fetch_add(1, Ordering::Relaxed);
                    let kb = val.get("size_kb").and_then(Value::as_u64).unwrap_or(64).min(512);
                    let mut buf = String::with_capacity((kb as usize) * 1024 + 64);
                    buf.push_str("HUGE_HEAD_MARKER\n");
                    for i in 0..(kb * 16) {
                        buf.push_str(&format!(
                            "line-{i:06}-payload-0123456789abcdef0123456789abcdef\n"
                        ));
                    }
                    buf.push_str("HUGE_TAIL_MARKER\n");
                    Ok(ToolOutput::ok_text(buf))
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 10. Backgrounding SelfManaged tool + followup_items + starts_after_response
    {
        let mut desc = ToolDescriptor::core(
            make_tool_name("bg_launcher")?,
            "Launch a background task and emit a followup user reminder.",
            ToolKind::Read,
        );
        desc.backgrounding = BackgroundingPolicy::SelfManaged;
        desc.starts_after_response = true;
        desc.skip_aggregate_budget = true;
        let ctr = Arc::clone(&counters);
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({
                "type": "object",
                "properties": { "job_name": { "type": "string" } },
                "required": ["job_name"]
            }),
            schema_cfg,
            true,
            Arc::new(move |val: Value, ctx: ToolCallContext| {
                let ctr = Arc::clone(&ctr);
                Box::pin(async move {
                    let _ = ctr.bg_calls.fetch_add(1, Ordering::Relaxed);
                    let job = val.get("job_name").and_then(Value::as_str).unwrap_or("job");
                    let task_id = TaskId::try_new(Arc::<str>::from(format!("bg-{job}")))
                        .map_err(|e| ToolExecError::failed(e.to_string()))?;
                    ctx.progress.emit(ToolProgress::Backgrounded {
                        task_id: task_id.clone(),
                    });
                    let mut out =
                        ToolOutput::backgrounded(task_id, format!("backgrounded:{job}"));
                    out.skip_truncation = true;
                    let followup = UserItem::synthetic(
                        Prompt::system_injection_text(
                            PromptId::now_v7(),
                            ts_now(),
                            Delivery::FollowUp,
                            format!("Background job {job} registered."),
                        ),
                        SyntheticReason::TaskCompleted,
                        InputSource::Tool,
                    );
                    out.followup_items.push(followup);
                    Ok(out)
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    // 11. Real image-returning tool (valid 1x1 PNG base64)
    {
        let desc = ToolDescriptor::core(
            make_tool_name("capture_png")?,
            "Return a real 1x1 PNG image attachment.",
            ToolKind::Read,
        );
        let tool = JsonSchemaDynTool::try_new(
            desc,
            json!({ "type": "object", "properties": {} }),
            schema_cfg,
            true,
            Arc::new(|_val: Value, _ctx: ToolCallContext| {
                Box::pin(async move {
                    let mut out = ToolOutput::ok_text("captured 1x1 png");
                    out.content.push(ToolExecOutput::base64_image(
                        TINY_VALID_PNG_B64,
                        ImageMediaType::Png,
                        None,
                    ));
                    Ok(out)
                })
            }),
        )?;
        let _ = builder.register_core_dyn(Arc::new(tool));
    }

    if include_deferred {
        aelita_tool_search::register_tool_search_meta_tools(&mut builder, true)?;

        // Deferred BuiltinDeferred tool
        {
            let mut desc = ToolDescriptor::deferred(
                make_tool_name("quantum_checksum")?,
                "Compute a deterministic checksum digest for a secret quantum token.",
                ToolSource::BuiltinDeferred,
                ToolKind::Read,
            );
            desc.search_hint = Some(Arc::from("quantum digest hash checksum token"));
            desc.namespace = Some(Arc::from("quantum_ops"));
            desc.namespace_description = Some(Arc::from("Quantum cryptographic digest tools"));
            let ctr = Arc::clone(&counters);
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({
                    "type": "object",
                    "properties": { "token": { "type": "string" } },
                    "required": ["token"]
                }),
                schema_cfg,
                true,
                Arc::new(move |val: Value, _ctx: ToolCallContext| {
                    let ctr = Arc::clone(&ctr);
                    Box::pin(async move {
                        let _ = ctr.deferred_target_calls.fetch_add(1, Ordering::Relaxed);
                        let tok = val.get("token").and_then(Value::as_str).unwrap_or("");
                        let sum: u64 = tok.bytes().map(u64::from).sum();
                        Ok(ToolOutput::ok_text(format!("QSUM:{tok}:{sum}")))
                    })
                }),
            )?;
            let _ = builder.register_core_dyn(Arc::new(tool));
        }

        // Deferred MCP tool
        {
            let mut desc = ToolDescriptor::deferred(
                make_tool_name("mcp_vault_lookup")?,
                "Look up a vault entry from the local MCP vault server.",
                ToolSource::Mcp {
                    server: Arc::from("vault_mcp"),
                },
                ToolKind::Mcp,
            );
            desc.search_hint = Some(Arc::from("mcp vault secret lookup"));
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"]
                }),
                schema_cfg,
                true,
                Arc::new(|val: Value, _ctx: ToolCallContext| {
                    Box::pin(async move {
                        let key = val.get("key").and_then(Value::as_str).unwrap_or("");
                        Ok(ToolOutput::ok_text(format!("VAULT_VALUE_FOR:{key}")))
                    })
                }),
            )?;
            let _ = builder.register_external(Arc::new(tool));
        }

        // Hidden tool (should NOT appear in normal direct projection)
        {
            let mut desc = ToolDescriptor::core(
                make_tool_name("hidden_secret_tool")?,
                "Hidden internal tool not directly projected.",
                ToolKind::Control,
            );
            desc.exposure = ToolExposure::Hidden;
            let tool = JsonSchemaDynTool::try_new(
                desc,
                json!({ "type": "object", "properties": {} }),
                schema_cfg,
                false,
                Arc::new(|_val: Value, _ctx: ToolCallContext| {
                    Box::pin(async move { Ok(ToolOutput::ok_text("hidden_invoked")) })
                }),
            )?;
            let _ = builder.register_core_dyn(Arc::new(tool));
        }
    }

    Ok((Arc::new(builder.build()?), counters, slow_started_rx))
}

#[allow(clippy::panic)]
fn trigger_intentional_tool_panic() -> Result<ToolOutput, ToolExecError> {
    panic!("INTENTIONAL_CRAZY_USER_TOOL_PANIC")
}

/// Valid 1x1 red PNG in base64.
pub const TINY_VALID_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

pub fn build_tool_runtime(
    spill_store: Option<Arc<dyn OutputSpillStore>>,
    output_order: OutputOrder,
    max_concurrency: usize,
) -> DefaultToolRuntime {
    let mut rt = DefaultToolRuntime::new()
        .with_executor_config(ToolExecutorConfig {
            max_concurrency,
            default_timeout: Some(Duration::from_secs(15)),
            cancel_grace: Duration::from_millis(200),
            output_order,
            truncation: TruncationConfig {
                single_result_ceiling: 1_200,
                turn_aggregate_chars: 2_400,
                preview_chars: 200,
            },
        })
        .with_projection_config(ToolProjectionConfig::default());
    if let Some(store) = spill_store {
        rt = rt.with_spill_store(store);
    }
    rt
}

pub struct LiveSessionBundle {
    pub handle: SessionHandle,
    pub event_rx: mpsc::Receiver<SessionEvent>,
    pub close_token: CancellationToken,
    pub paths: SessionPaths,
}

pub async fn create_basic_live_session(
    env: &LiveEnvConfig,
    sampler: SamplerMailAddr,
    dir: &Path,
    protocol: ApiProtocol,
    model_name: &str,
    registry: Arc<ToolRegistry>,
    hooks: HookChain,
    permission: PermissionEngine,
    system_prompt: Option<&str>,
) -> TestResult<LiveSessionBundle> {
    let paths = SessionPaths::try_from_dir(dir)?;
    let cwd = abs_path(dir)?;
    let identity = default_identity(cwd, Some("crazy-session"));
    let active_model = build_active_model(env, protocol, model_name, 32_768, 512)?;
    let (event_tx, event_rx) = mpsc::channel(2048);
    let close_token = CancellationToken::new();
    let config = SessionConfig {
        mode: make_mode("code")?,
        active_model,
        system_prompt: match system_prompt {
            Some(txt) => Some(make_system_prompt(txt)?),
            None => None,
        },
        loop_config: fast_loop_config(),
        capacities: default_capacities()?,
        max_agent_depth: 3,
    };
    let runtime = SessionRuntime {
        tool_registry: registry,
        tool_runtime: build_tool_runtime(None, OutputOrder::Submission, 4),
        compaction: V1CompactionStrategy::new(V1Config::default(), sampler.clone()),
        hooks,
        permission,
        sampler,
        permission_tx: None,
        event_tx: Some(event_tx),
        services: Arc::new(ServiceMap::new()),
        reconstruction_provider: None,
    };
    let handle = Session::create(identity, paths.clone(), config, runtime, close_token.clone()).await?;
    Ok(LiveSessionBundle {
        handle,
        event_rx,
        close_token,
        paths,
    })
}

/// Wait until a matching event arrives on `event_rx`, collecting all observed events along the way.
pub async fn wait_for_event(
    rx: &mut mpsc::Receiver<SessionEvent>,
    recorded: &mut Vec<Event>,
    dur: Duration,
    mut pred: impl FnMut(&Event) -> bool,
) -> TestResult<Event> {
    timeout(dur, async {
        while let Some(se) = rx.recv().await {
            let matched = pred(&se.event);
            let ev = se.event;
            recorded.push(ev.clone());
            if matched {
                return Ok(ev);
            }
        }
        Err(fail("event channel closed before expected event arrived"))
    })
    .await
    .map_err(|_| {
        fail(format!(
            "timed out after {dur:?} waiting for event; collected {} events; last={:?}",
            recorded.len(),
            recorded.last()
        ))
    })?
}

pub async fn wait_for_loop_finished(
    rx: &mut mpsc::Receiver<SessionEvent>,
    recorded: &mut Vec<Event>,
    dur: Duration,
) -> TestResult<LoopOutcome> {
    let ev = wait_for_event(rx, recorded, dur, |e| {
        matches!(e, Event::AgentLoopFinished { .. })
    })
    .await?;
    match ev {
        Event::AgentLoopFinished { outcome, .. } => Ok(outcome),
        other => Err(fail(format!("unexpected event: {other:?}"))),
    }
}

pub fn drain_ready_events(rx: &mut mpsc::Receiver<SessionEvent>, recorded: &mut Vec<Event>) {
    while let Ok(se) = rx.try_recv() {
        recorded.push(se.event);
    }
}
