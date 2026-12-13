//! 复用 Manager 真实录制配置和执行器的文件工具。所有窗口只写 Cargo 测试目录。
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::ready;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_compaction::CompactionTools;
use aelita_compaction::util::token::estimate_tool_defs_tokens;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{Event, ObservationReceiver, StreamEvent, observation_channel};
use aelita_hooks::{
    BoxFuture, ChangeDecision, ConfigChangeParams, ConfigChangeSource, ContextHookAction, Hook,
    LoopStartParams, NoopHook,
};
use aelita_permission::{
    Access, AnalyzerRegistry, Decision, InputAnalyzer, PermissionConfig, PermissionEngine,
    PermissionMode, PermissionRequest, PermissionRule, PermissionSession, RuleAction, RuleLayer,
    SubagentPermissionSpec, ToolSelector,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl, ProtocolDecodeContext, ResponseDecode,
    SamplerActor, SamplerActorConfig, SamplerMailAddr, SecretToken,
};
use aelita_session::{SessionConfig, SessionRuntime};
use aelita_session_manager::{
    CreateSession, PreparedSession, SessionFactory, SessionManager, SessionRecord, SessionRouter,
};
use aelita_subagent::{
    self as agents, Authority, Catalog, Client, Completion, Driver, Error, History, Host, Limits,
    Model, Origin, Root, RootLimits, SubagentDefinition,
};
use aelita_tool_executor::{Invocation, ToolBinding, ToolSet};
use aelita_tools::{ToolExposure, ToolSource};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::Context;
use aelita_types::id::{
    ContextWindow, EndpointUrl as ModelUrl, HookName, ModelId, PromptId, SessionId, ToolName,
};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::descriptors;
use crate::host::{self, FIRST, SECOND, Sampling, capacity, now};
use crate::libraries::{self, name};

pub const GENERAL: &str = "builtin/general";
pub const EXPLORE: &str = "builtin/explore";
pub const SHORT: &str = "short-context";
pub const RESPONSES: &str = "responses";

pub fn text(record: &str) -> String {
    host::question(record).prompt.text_content()
}

pub fn config(path: AbsolutePathBuf, model: &str, sampling: Sampling) -> SessionConfig {
    // 小窗口配置使用第二个真实服务。模型、协议和凭据不变，限制应用可用的上下文。
    if sampling == Sampling::Live && model == SHORT {
        let mut limited = config(path, SECOND, sampling);
        limited.run.window.context_window = ContextWindow::try_new(22_000).unwrap();
        return limited;
    }
    if sampling == Sampling::Live && model == RESPONSES {
        let mut selected = config(path, SECOND, sampling);
        let run = &mut selected.run;
        "/v1/responses".clone_into(&mut run.path);
        run.window.protocol = ApiProtocol::OpenAiResponses;
        run.options = aelita_sampler::RequestOptions::for_protocol(ProtocolDecodeContext::new(
            run.window.protocol,
            run.window.model_id.clone(),
            ReasoningEffort::None,
        ));
        return selected;
    }
    let mut config = host::config(path, sampling);
    if sampling == Sampling::Live
        && (model == FIRST || model == config.run.window.model_id.as_str())
    {
        return config;
    }
    let id = if model == FIRST {
        let sample = host::recorded(FIRST);
        // 沿用压缩库测试的录制响应 ID 标识不同的压缩配置。
        config.run.window.compaction_hash = Some(Arc::from(
            sample.pointer("/response/id").unwrap().as_str().unwrap(),
        ));
        ModelId::try_new(Arc::from(
            sample.pointer("/request/model").unwrap().as_str().unwrap(),
        ))
        .unwrap()
    } else {
        if sampling == Sampling::Limited {
            assert_eq!(model, SECOND);
            return config;
        }
        // 第一组沿用 Manager 的真实配置，第二组切换同一协议下的端点、凭据和解码模型。
        let env: BTreeMap<_, _> =
            dotenvy::from_path_iter(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env"))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
        let base = env
            .get("AELITA_LIVE_BASE_URL2")
            .unwrap()
            .trim_end_matches('/')
            .trim_end_matches("/v1");
        let credential =
            SecretToken::try_new(env.get("AELITA_LIVE_API_KEY2").unwrap().clone()).unwrap();
        let mut endpoint = Endpoint::new(
            EndpointUrl::try_new(base.to_owned()).unwrap(),
            AuthScheme::Bearer,
            CredentialSource::Static(credential),
        );
        endpoint.force_http1 = true;
        config.run.endpoint = Arc::new(endpoint);
        config.run.options.timeouts.idle_timeout = Duration::from_secs(30);
        config.run.window.endpoint_url = ModelUrl::try_new(Arc::from(base)).unwrap();
        let id =
            ModelId::try_new(Arc::from(env.get("AELITA_LIVE_MODEL2").unwrap().as_str())).unwrap();
        assert!(
            model == SECOND || model == id.as_str(),
            "未配置的模型 {model}"
        );
        id
    };
    config.run.window.model_id = id.clone();
    config.run.options.decode = ResponseDecode::Protocol(ProtocolDecodeContext::new(
        config.run.window.protocol,
        id,
        ReasoningEffort::None,
    ));
    config
}

pub fn permission() -> PermissionSession {
    let mut analyzers = AnalyzerRegistry::default();
    agents::register_analyzers(&mut analyzers).unwrap();
    host_permission(analyzers)
}

fn host_permission(mut analyzers: AnalyzerRegistry) -> PermissionSession {
    for tool in ["file_bytes", "rust_lines", "source_lines"] {
        analyzers.register(
            ToolSource::Builtin,
            name(tool),
            Arc::new(InputAnalyzer {
                access: Access::ReadOnly,
                fields: Box::new([]),
            }),
        );
    }
    // 只批准委托操作，业务工具继续由各自的权限模式和审批链裁决。
    let rules = [
        "spawn_agent",
        "wait_agent",
        "followup_task",
        "send_message",
        "list_agents",
        "interrupt_agent",
        "continue_agent",
        "terminate_agent",
    ]
    .map(|key| PermissionRule {
        layer: RuleLayer::Managed,
        action: RuleAction::Allow,
        tool: ToolSelector::Exact(name(key)),
        target: None,
        reason: None,
    });
    PermissionSession::try_new(PermissionConfig::default(), rules, analyzers, None).unwrap()
}

pub fn roles() -> [SubagentDefinition; 3] {
    SubagentDefinition::builtins([name("file_bytes"), name("rust_lines")].into())
}

/// 读取工具同时安装规范名和别名。延迟工具只使用子会话获准的索引来源。
fn files() -> [(ToolName, ToolBinding<PathBuf>); 4] {
    let read = ToolBinding::typed::<descriptors::files::FileBytes>(
        name("file_bytes"),
        Some(Arc::from("读取指定源文件的实际字节数。")),
        descriptors::builtin("files", "size", "文件大小 字节数"),
        |input| {
            Ok(Invocation::concurrent(
                async move { Ok(descriptors::files::read(input)?) },
                libraries::number,
            ))
        },
    )
    .unwrap();
    let mut deferred = descriptors::builtin("rust", "lines", "源码 行数");
    deferred.exposure = ToolExposure::Deferred;
    let lines = ToolBinding::typed::<descriptors::rust::SourceLines>(
        name("source_lines"),
        Some(Arc::from("统计指定 Rust 源文件行数。")),
        deferred,
        |input| {
            Ok(Invocation::concurrent(
                async move { Ok(descriptors::rust::count(input)?) },
                libraries::number,
            ))
        },
    )
    .unwrap();
    [
        (name("file_bytes"), read),
        (name("rust_lines"), libraries::rust_sources()),
        (name("backup_source"), libraries::backups("backup.rs")),
        (name("source_lines"), lines),
    ]
}

pub struct Loaded {
    pub id: SessionId,
    pub assignment_id: PromptId,
    pub mode: PermissionMode,
    pub tools: Arc<ToolSet<PathBuf>>,
    pub model: ModelId,
    pub role: Arc<str>,
    pub executable: HashSet<ToolName>,
    pub requested: Vec<ToolName>,
    pub trace: mpsc::Receiver<Event>,
}

/// 宿主要求用户确认新代理第一次开始工作；确认前不交接任何输入。
pub struct StartRequest {
    pub session: SessionId,
    pub approve: oneshot::Sender<()>,
}

struct ConfirmStart {
    name: HookName,
    requests: Option<mpsc::Sender<StartRequest>>,
}

impl Hook for ConfirmStart {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_loop_start<'a>(
        &'a mut self,
        params: LoopStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            let Some(tx) = self.requests.take() else {
                return ContextHookAction::Proceed;
            };
            let (approve, answer) = oneshot::channel();
            let request = StartRequest {
                session: params.session_id,
                approve,
            };
            if tx.send(request).await.is_err() || answer.await.is_err() {
                return ContextHookAction::Abort("未获得启动授权".into());
            }
            ContextHookAction::Proceed
        })
    }
}

/// 项目配置不可替用户切换模型，用户本人可在当前会话切换。
struct UserModelChoice(HookName);

impl Hook for UserModelChoice {
    fn name(&self) -> &HookName {
        &self.0
    }

    fn on_config_change<'a>(
        &'a mut self,
        params: ConfigChangeParams<'a>,
    ) -> BoxFuture<'a, ChangeDecision> {
        let decision = if params.source == ConfigChangeSource::Project
            && params.changes.iter().any(|change| change.key == "model")
        {
            ChangeDecision::Reject("切换模型需要用户确认".into())
        } else {
            ChangeDecision::Allow
        };
        Box::pin(ready(decision))
    }
}

#[derive(Clone)]
pub struct Factory {
    pub host: Host,
    sampling: Sampling,
    sampler: SamplerMailAddr,
    loaded: mpsc::Sender<Loaded>,
    events: mpsc::Sender<(SessionId, Event)>,
    approvals: mpsc::Sender<PermissionRequest>,
    pub library: Arc<ToolSet<PathBuf>>,
    pub calls: Arc<[ToolUse]>,
    pub limit_role: Option<&'static str>,
    confirm: Option<(&'static str, mpsc::Sender<StartRequest>)>,
}

impl Factory {
    fn runtime(
        &self,
        permission: PermissionSession,
        tools: Arc<ToolSet<PathBuf>>,
        path: PathBuf,
    ) -> (SessionRuntime<PathBuf>, ObservationReceiver) {
        let (events, rx) = observation_channel(capacity(32));
        (
            SessionRuntime {
                sampler: self.sampler.clone(),
                compaction: V1CompactionStrategy::new(V1Config::default(), self.sampler.clone())
                    .unwrap(),
                hooks: Box::new(NoopHook {
                    name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
                }),
                permission,
                approvals: Some(self.approvals.clone()),
                reviewer: None,
                events,
                now,
                execution: Box::new(move |_, cancellation| {
                    let mut execution = libraries::config(Arc::clone(&tools), &path);
                    // 执行器须允许等待工具自行报告超时，避免 15 秒文件工具期限截断委托。
                    execution.timeout = Some(Lab::limits().max_wait + Duration::from_secs(1));
                    execution.cancellation = cancellation;
                    execution
                }),
            },
            rx,
        )
    }
}

impl SessionFactory for Factory {
    type Context = PathBuf;
    type Error = Error;
    async fn prepare(
        &self,
        record: &SessionRecord,
        _router: SessionRouter,
    ) -> Result<PreparedSession<PathBuf>, Error> {
        let (launch, mut observer) = self.host.prepare(record).await?;
        let mut config = config(record.context_path.clone(), &launch.model, self.sampling);
        if self.limit_role == Some(launch.role.as_ref()) {
            config.run.options.max_request_bytes =
                host::config(record.context_path.clone(), Sampling::Limited)
                    .run
                    .options
                    .max_request_bytes;
        }
        let id = record.session_id;
        let assignment_id = launch.assignment_id;
        let role = Arc::clone(&launch.role);
        let tools = launch.tool_set(self.library.registry(), files())?;
        let log = self.events.clone();
        let (audit, trace) = mpsc::channel(96);
        let runtime_tools = Arc::clone(&tools);
        let mut session =
            launch.assemble(config, tools, V1Config::default(), |permission, tools| {
                let (mut runtime, mut events) = self.runtime(
                    permission,
                    tools,
                    record.context_path.parent().unwrap().into_path_buf(),
                );
                for (_, tx) in self.confirm.iter().filter(|(key, _)| *key == role.as_ref()) {
                    runtime.hooks = Box::new(ConfirmStart {
                        name: HookName::try_new(Arc::from("confirm_start")).unwrap(),
                        requests: Some(tx.clone()),
                    });
                }
                drop(tokio::spawn(async move {
                    while let Some(event) = events.recv().await {
                        if observer.observe(&event).await.is_err() {
                            return;
                        }
                        match &event {
                            Event::ModelRequestStarted(_) => {
                                if log.send((id, event)).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                            Event::Sampler(sample) => {
                                let Ok(StreamEvent::Message(_)) = &sample.envelope.outcome else {
                                    continue;
                                };
                            }
                            Event::AgentLoopStarted(_)
                            | Event::PromptAdded(_)
                            | Event::AgentLoopFinished(_)
                            | Event::AssistantCommitted(_)
                            | Event::ToolCallPrepared(_)
                            | Event::ToolCallCompleted(_)
                            | Event::ToolPermissionDecided(_)
                            | Event::PromptRejected(_) => {}
                            _ => continue,
                        }
                        if !audit.is_closed() && audit.send(event).await.is_err() {
                            tracing::debug!("本次验收已读完子会话事件");
                        }
                    }
                    if observer.finish().await.is_err() {
                        tracing::debug!("宿主已关停");
                    }
                }));
                runtime
            })?;
        let mut executable = HashSet::new();
        // 离线权限用例用完整目录裁决录制调用。联网只允许模型发起工具调用。
        if self.sampling == Sampling::Limited {
            let history = Context::new();
            let cancel = CancellationToken::new();
            let mut engine = PermissionEngine {
                session: &mut session.runtime.permission,
                tools: self.library.registry(),
                history: &history,
                cancel: &cancel,
                approvals: session.runtime.approvals.as_ref(),
                reviewer: None,
            };
            for call in self.calls.iter() {
                let Decision::Execute(_) = engine.check(call).await? else {
                    continue;
                };
                executable.insert(call.name.clone());
            }
        }
        let loaded = Loaded {
            id,
            assignment_id,
            mode: session.config.permission_mode,
            tools: runtime_tools,
            model: session.config.run.window.model_id.clone(),
            role,
            executable,
            requested: session
                .config
                .run
                .tools
                .iter()
                .flat_map(|set| (0..set.defs.tool_len()).map(|i| set.defs.tool_at(i).name.clone()))
                .collect(),
            trace,
        };
        self.loaded.send(loaded).await.unwrap();
        Ok(session)
    }
}

pub struct Lab {
    batches: mpsc::Sender<Client>,
    pub directory: TempDir,
    pub manager: SessionManager<PathBuf>,
    pub factory: Factory,
    actor: JoinHandle<()>,
}

pub struct Reports {
    pub batches: mpsc::Receiver<Client>,
    pub approvals: mpsc::Receiver<PermissionRequest>,
    pub loaded: mpsc::Receiver<Loaded>,
    pub events: mpsc::Receiver<(SessionId, Event)>,
    pub notices: broadcast::Receiver<Completion>,
}

/// 模型测试只读取实际装入父会话的工具目录，直接调用端只供宿主接口测试使用。
pub struct InstalledParent {
    client: Client,
    pub tools: Arc<ToolSet<PathBuf>>,
}

impl Lab {
    pub fn new(sampling: Sampling) -> (Self, Driver, Reports) {
        Self::start(sampling, Self::limits(), None)
    }

    pub fn limits() -> Limits {
        Limits {
            commands: capacity(8),
            operations: NonZeroUsize::new(4).unwrap(),
            waiters: NonZeroUsize::new(4).unwrap(),
            wait_items: NonZeroUsize::new(8).unwrap(),
            max_wait: Duration::from_secs(120),
        }
    }

    pub fn start(
        sampling: Sampling,
        limits: Limits,
        limit_role: Option<&'static str>,
    ) -> (Self, Driver, Reports) {
        Self::with_confirmation(sampling, limits, limit_role, None)
    }

    pub fn with_confirmation(
        sampling: Sampling,
        limits: Limits,
        limit_role: Option<&'static str>,
        confirm: Option<(&'static str, mpsc::Sender<StartRequest>)>,
    ) -> (Self, Driver, Reports) {
        let (host, driver, notices) = agents::channel(limits, now);
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
        let (tx, loaded) = mpsc::channel(32);
        let (log, events) = mpsc::channel(64);
        let (requests, approvals) = mpsc::channel(1);
        let (batch_tx, batches) = mpsc::channel(4);
        let factory = Factory {
            host,
            sampler,
            sampling,
            loaded: tx,
            events: log,
            approvals: requests,
            library: ToolSet::build(files().map(|(_, binding)| binding)).unwrap(),
            limit_role,
            confirm,
            calls: match sampling {
                Sampling::Live => Arc::from([]),
                Sampling::Limited => include_str!(
                    "../../../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl"
                )
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
            },
        };
        let mut limits = host::limits();
        limits.commands = capacity(32);
        let manager = SessionManager::spawn(limits, factory.clone());
        (
            Self {
                directory,
                manager,
                factory,
                actor,
                batches: batch_tx,
            },
            driver,
            Reports {
                batches,
                approvals,
                loaded,
                events,
                notices,
            },
        )
    }

    pub fn path(&self, id: SessionId) -> AbsolutePathBuf {
        AbsolutePathBuf::from_absolute_path_checked(
            self.directory.path().join(format!("{id}.json")),
        )
        .unwrap()
    }

    pub fn window(&self, id: SessionId) -> Context {
        serde_json::from_slice(&fs::read(self.path(id).as_path()).unwrap()).unwrap()
    }

    /// 分支在会话 ID 确定前已选定落盘路径，从 Manager 的实际登记读取。
    pub async fn branch_window(&self, id: SessionId) -> Context {
        let info = self.manager.get(id).await.unwrap().unwrap();
        let saved = fs::read(info.record.context_path.as_path()).unwrap();
        serde_json::from_slice(&saved).unwrap()
    }

    pub fn window_spec(&self, id: SessionId, model: &str) -> aelita_compaction::ModelWindowSpec {
        config(self.path(id), model, self.factory.sampling)
            .run
            .window
    }

    pub fn root(&self, id: SessionId) -> Root {
        self.root_with_roles(id, roles())
    }

    pub fn root_with_roles(
        &self,
        id: SessionId,
        enabled: impl IntoIterator<Item = SubagentDefinition>,
    ) -> Root {
        self.root_with_models(id, enabled, [FIRST, SECOND])
    }

    pub fn root_with_models(
        &self,
        id: SessionId,
        enabled: impl IntoIterator<Item = SubagentDefinition>,
        models: [&str; 2],
    ) -> Root {
        let catalog = Catalog::new(BTreeMap::from(models.map(|key| {
            let window = self.window_spec(id, key);
            let key = match self.factory.sampling {
                Sampling::Limited => key.to_owned(),
                Sampling::Live if key == SHORT || key == RESPONSES => key.to_owned(),
                Sampling::Live => window.model_id.as_str().to_owned(),
            };
            (
                key,
                Model {
                    window,
                    description: None,
                },
            )
        })))
        .unwrap();
        let mut root = Root {
            directory: self.path(id).parent().unwrap(),
            limits: RootLimits {
                depth: 2,
                active: 4,
                sessions: 8,
                results: 16,
                answer_bytes: 16384,
                idle_timeout: Some(Duration::from_millis(50)),
                max_turns: NonZeroU32::new(4),
            },
            catalog: Arc::new(catalog),
            authority: Authority::new(
                &permission(),
                PermissionMode::Default,
                SubagentPermissionSpec::default(),
                self.factory.library.registry(),
            )
            .unwrap(),
        };
        for mut role in enabled {
            role.contexts.insert(History::Full);
            Arc::get_mut(&mut root.catalog)
                .unwrap()
                .insert(Origin::Builtin, role, self.factory.library.registry())
                .unwrap();
        }
        root
    }

    pub async fn register(&self, id: SessionId, root: Root) -> Client {
        let config = config(self.path(id), SECOND, self.factory.sampling);
        self.register_with_config(id, root, config).await
    }

    pub async fn register_with_config(
        &self,
        id: SessionId,
        root: Root,
        config: SessionConfig,
    ) -> Client {
        let (installed, mut rx) = self.start_parent(id, root, config).await;
        drop(tokio::spawn(async move {
            while rx.recv().await.is_some() { /* 宿主直接调用时持续消费根会话事件。 */
            }
        }));
        installed.client
    }

    /// 根会话只安装正式委托工具。模型可见的定义和执行器取自同一份目录。
    pub async fn start_parent(
        &self,
        id: SessionId,
        root: Root,
        mut config: SessionConfig,
    ) -> (InstalledParent, ObservationReceiver) {
        let parent = self.factory.host.register(id, root).await.unwrap();
        let client = parent.bind(&config.run.window);
        let mut analyzers = AnalyzerRegistry::default();
        let tools = ToolSet::build(agents::bind_tools(&client, &mut analyzers).unwrap()).unwrap();
        config.run.tools = definitions(&tools);
        config.run.limits.max_turns = NonZeroU32::new(8);
        let (mut runtime, rx) = self.factory.runtime(
            host_permission(analyzers),
            Arc::clone(&tools),
            self.directory.path().to_owned(),
        );
        runtime.hooks = Box::new(UserModelChoice(
            HookName::try_new(Arc::from("user_model")).unwrap(),
        ));
        // 在 Session 真正创建执行批次时绑定当前模型，不从配置投递回执推断切换结果。
        let mut execution = runtime.execution;
        let batches = self.batches.clone();
        let self_sampling = self.factory.sampling;
        let initial = config.run.window.clone();
        runtime.execution = Box::new(move |active, cancel| {
            let mut batch = execution(active, cancel);
            if active.window != initial {
                let current = parent.bind(&active.window);
                let mut analyzers = AnalyzerRegistry::default();
                batch.tools =
                    ToolSet::build(agents::bind_tools(&current, &mut analyzers).unwrap()).unwrap();
                if self_sampling == Sampling::Limited {
                    assert!(batches.try_send(current).is_ok());
                }
            }
            batch
        });
        self.manager
            .create(CreateSession {
                id,
                config,
                runtime,
            })
            .await
            .unwrap();
        (InstalledParent { client, tools }, rx)
    }

    pub async fn finish(self) {
        let report = self.manager.shutdown().await.unwrap();
        for (id, exit) in report {
            exit.unwrap_or_else(|error| panic!("会话 {id} 退出失败，{error:?}"));
        }
        self.factory.sampler.shutdown().await.unwrap();
        self.actor.await.unwrap();
    }
}

pub fn definitions(tools: &ToolSet<PathBuf>) -> Option<CompactionTools> {
    let defs: Vec<_> = tools
        .registry()
        .direct()
        .map(|t| t.spec().clone())
        .collect();
    (!defs.is_empty()).then(|| CompactionTools {
        precomputed_wire_bytes: estimate_tool_defs_tokens(Some(&defs), 1),
        defs: Arc::new(defs),
    })
}
