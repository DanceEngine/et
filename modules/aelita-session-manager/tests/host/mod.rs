//! 真实宿主从协议库已有录制提取输入，所有窗口位于 Cargo 的临时测试目录。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{FollowUpMode, LoopLimits, QueuedPrompt};
use aelita_compaction::ModelWindowSpec;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{AgentLoopFinished, Event, ObservationReceiver, observation_channel};
use aelita_hooks::NoopHook;
use aelita_permission::{
    AnalyzerRegistry, PermissionConfig, PermissionMode, PermissionRule, PermissionSession,
};
use aelita_sampler::{
    AuthScheme, CredentialSource, Endpoint, EndpointUrl, MaxRequestBytes, ProtocolDecodeContext,
    RequestOptions, SamplerActor, SamplerActorConfig, SamplerMailAddr, SecretToken,
};
use aelita_session::{AnswerBoundary, RunConfig, SessionConfig, SessionMode, SessionRuntime};
use aelita_session_manager::{
    CreateSession, ManagerLimits, PreparedSession, SessionFactory, SessionManager, SessionRecord,
    SessionRouter,
};
use aelita_tool_executor::{ExecutionConfig, OutputLimits, ToolSet};
use aelita_types::context::Context;
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl as ModelUrl, HookName, MaxOutputTokens, ModeName,
    ModelId, PromptId, SessionId, Timestamp,
};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::{ApiProtocol, ReasoningEffort};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const CHAT: &str = "/v1/chat/completions";
pub const WAIT: Duration = Duration::from_secs(15);
pub const FIRST: &str = "moderation_unary_clean";
pub const SECOND: &str = "annotations_unary";

pub fn now() -> Timestamp {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    Timestamp::new(elapsed.as_millis().try_into().unwrap())
}

pub fn recorded(name: &str) -> Value {
    let data: Vec<Value> = serde_json::from_str(include_str!(
        "../../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    data.into_iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
        .unwrap()
}

pub fn question(name: &str) -> QueuedPrompt {
    let sample = recorded(name);
    let text = sample
        .pointer("/request/messages/0/content")
        .unwrap()
        .as_str()
        .unwrap();
    QueuedPrompt {
        prompt: Prompt::user_text(PromptId::now_v7(), now(), text),
        follow_up: FollowUpMode::Single,
    }
}

pub fn capacity(value: usize) -> ChannelCapacity {
    ChannelCapacity::try_new(value).unwrap()
}

pub fn limits() -> ManagerLimits {
    ManagerLimits {
        commands: capacity(8),
        wake: capacity(8),
        pending_total: capacity(4),
        pending_per_session: capacity(2),
    }
}

/// 本地用例验证真实采样器在网络请求前执行的大小限制，联网用例访问宿主配置的模型。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    Limited,
    Live,
}

pub fn config(path: AbsolutePathBuf, sampling: Sampling) -> SessionConfig {
    let (base, model, credential) = match sampling {
        Sampling::Limited => {
            let sample = recorded(SECOND);
            (
                sample
                    .get("uri")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .strip_suffix(CHAT)
                    .unwrap()
                    .to_owned(),
                sample
                    .pointer("/request/model")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
                CredentialSource::None,
            )
        }
        Sampling::Live => {
            let env: HashMap<_, _> =
                dotenvy::from_path_iter(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.env"))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
            let token =
                SecretToken::try_new(env.get("AELITA_LIVE_API_KEY").unwrap().clone()).unwrap();
            (
                env.get("AELITA_LIVE_BASE_URL")
                    .unwrap()
                    .trim_end_matches('/')
                    .trim_end_matches("/v1")
                    .to_owned(),
                env.get("AELITA_LIVE_MODEL").unwrap().clone(),
                CredentialSource::Static(token),
            )
        }
    };
    let mut endpoint = Endpoint::new(
        EndpointUrl::try_new(base).unwrap(),
        AuthScheme::Bearer,
        credential,
    );
    endpoint.force_http1 = true;
    let protocol = ApiProtocol::OpenAiChatCompletions;
    let model = ModelId::try_new(Arc::from(model)).unwrap();
    let max_tokens = MaxOutputTokens::try_new(8192).unwrap();
    let mut options = RequestOptions::for_protocol(ProtocolDecodeContext::new(
        protocol,
        model.clone(),
        ReasoningEffort::None,
    ));
    if sampling == Sampling::Limited {
        options.max_request_bytes = Some(MaxRequestBytes::try_new(1).unwrap());
    }
    SessionConfig {
        context_path: path,
        mode: SessionMode {
            name: ModeName::try_new(Arc::from("exec")).unwrap(),
            extension: None,
        },
        permission_mode: PermissionMode::Default,
        mail_capacity: capacity(1),
        control_capacity: capacity(4),
        run: RunConfig {
            window: ModelWindowSpec::new(
                model,
                ApiProtocol::OpenAiChatCompletions,
                ModelUrl::try_new(Arc::from(endpoint.base_url.as_str())).unwrap(),
                ContextWindow::try_new(128_000).unwrap(),
                max_tokens,
            ),
            endpoint: Arc::new(endpoint),
            path: CHAT.to_owned(),
            headers: Vec::new(),
            options,
            channel_capacity: capacity(1),
            max_tokens,
            system: None,
            tools: None,
            reasoning: None,
            temperature: None,
            top_p: None,
            text_verbosity: None,
            service_tier: None,
            prompt_cache_key: None,
            limits: LoopLimits {
                max_turns: None,
                max_pause_continuations: 0,
                max_length_continuations: 0,
                max_overflow_compactions: 0,
                max_stream_retries: 0,
                max_overload_retries: 0,
                max_malformed_tool_retries: 0,
                max_doom_loop_retries: 0,
                unary_fallback: false,
            },
            length_continuation: Vec::new(),
            carryover: None,
            reconstruction: None,
        },
    }
}

/// 宿主收到装配请求后给每次运行分配独立的事件接收端与工具资源。
pub struct Activation {
    pub record: SessionRecord,
    pub router: SessionRouter,
    pub resources: oneshot::Sender<PreparedSession<()>>,
}

struct Factory(mpsc::Sender<Activation>);

impl SessionFactory for Factory {
    type Context = ();
    type Error = io::Error;

    async fn prepare(
        &self,
        record: &SessionRecord,
        router: SessionRouter,
    ) -> io::Result<PreparedSession<()>> {
        let (resources, receive) = oneshot::channel();
        self.0
            .send(Activation {
                record: record.clone(),
                router,
                resources,
            })
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        receive.await.map_err(io::Error::other)
    }
}

pub struct Host {
    directory: TempDir,
    sampler: SamplerMailAddr,
    actor: JoinHandle<()>,
    pub activations: mpsc::Receiver<Activation>,
}

/// 独立调用工具和由模型发起的工具调用共用同一批执行资源与输出限制。
pub fn execution(tools: Arc<ToolSet<()>>, cancellation: CancellationToken) -> ExecutionConfig<()> {
    ExecutionConfig {
        tools,
        exclusive: (),
        max_concurrency: NonZeroUsize::MIN,
        queue_capacity: NonZeroUsize::MIN,
        timeout: None,
        cancellation,
        output: OutputLimits {
            max_bytes: NonZeroUsize::new(1024).unwrap(),
            max_blocks: NonZeroUsize::MIN,
            spill_directory: None,
        },
    }
}

impl Host {
    pub fn start(limits: ManagerLimits) -> (Self, SessionManager<()>) {
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
        let (tx, activations) = mpsc::channel(limits.commands.into_inner());
        (
            Self {
                directory,
                sampler,
                actor,
                activations,
            },
            SessionManager::spawn(limits, Factory(tx)),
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

    fn runtime(&self) -> (SessionRuntime<()>, ObservationReceiver) {
        self.runtime_with_tools(ToolSet::build([]).unwrap(), Vec::new())
    }

    pub fn runtime_with_tools(
        &self,
        tools: Arc<ToolSet<()>>,
        rules: Vec<PermissionRule>,
    ) -> (SessionRuntime<()>, ObservationReceiver) {
        let (events, receiver) = observation_channel(capacity(128));
        let runtime = SessionRuntime {
            sampler: self.sampler.clone(),
            compaction: V1CompactionStrategy::new(V1Config::default(), self.sampler.clone())
                .unwrap(),
            hooks: Box::new(NoopHook {
                name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
            }),
            permission: PermissionSession::try_new(
                PermissionConfig::default(),
                rules,
                AnalyzerRegistry::default(),
                None,
            )
            .unwrap(),
            approvals: None,
            reviewer: None,
            execution: Box::new(move |_, cancellation| execution(Arc::clone(&tools), cancellation)),
            events,
            now,
        };
        (runtime, receiver)
    }

    pub fn create(
        &self,
        id: SessionId,
        sampling: Sampling,
    ) -> (CreateSession<()>, ObservationReceiver) {
        let (runtime, receiver) = self.runtime();
        (
            CreateSession {
                id,
                config: config(self.path(id), sampling),
                runtime,
            },
            receiver,
        )
    }

    pub async fn activation(&mut self, id: SessionId) -> Activation {
        let request = timeout(WAIT, self.activations.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.record.session_id, id);
        request
    }

    pub fn activate(&self, request: Activation, sampling: Sampling) -> ObservationReceiver {
        self.activate_with_answers(request, sampling, Vec::new())
    }

    pub fn activate_with_answers(
        &self,
        request: Activation,
        sampling: Sampling,
        answers: Vec<AnswerBoundary>,
    ) -> ObservationReceiver {
        let (runtime, events) = self.runtime();
        let prepared = PreparedSession {
            config: config(request.record.context_path, sampling),
            runtime,
            answers,
        };
        assert!(request.resources.send(prepared).is_ok());
        events
    }

    pub async fn stop(mut self) {
        assert!(
            self.activations.try_recv().is_err(),
            "仍有未处理的重复恢复请求"
        );
        self.sampler.shutdown().await.unwrap();
        self.actor.await.unwrap();
    }
}

pub async fn finished(
    events: &mut ObservationReceiver,
    wait: Duration,
) -> (Vec<Event>, AgentLoopFinished) {
    timeout(wait, async {
        let mut history = Vec::new();
        loop {
            let event = events.recv().await.expect("运行结束前丢失了事件消费者");
            let Event::AgentLoopFinished(end) = event else {
                history.push(event);
                continue;
            };
            return (history, end);
        }
    })
    .await
    .unwrap()
}
