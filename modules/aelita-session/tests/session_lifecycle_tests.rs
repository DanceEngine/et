//! 通过公开地址驱动会话，输入取自协议库的真实录制。所有工作窗口写入工作区 target 临时目录。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod cases;

use std::collections::HashMap;
use std::fs;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aelita_absolute_path::AbsolutePathBuf;
use aelita_agent_loop::{
    FollowUpMode, LoopError, LoopLimits, PromptChange, QueueRecord, QueuedPrompt,
};
use aelita_compaction::ModelWindowSpec;
use aelita_compaction::v1::{V1CompactionStrategy, V1Config};
use aelita_events::{
    AgentLoopFinished, CompactionTrigger, ConfigChange, ConfigChangeSource, Event, LoopOutcome,
    ObservationReceiver, SessionCloseReason, SessionEvictReason, SessionOrigin, TurnFailure,
    observation_channel,
};
use aelita_hooks::{
    BoxFuture, ContextHookAction, ContextInjection, Hook, LoopStartParams, NoopHook,
    SessionStartParams,
};
use aelita_permission::{AnalyzerRegistry, PermissionConfig, PermissionMode, PermissionSession};
use aelita_sampler::{
    AuthScheme, CanonicalErrorKind, CredentialSource, Endpoint, EndpointUrl, MaxRequestBytes,
    ProtocolDecodeContext, RequestOptions, SamplerActor, SamplerActorConfig, SamplerMailAddr,
    SecretToken, TransportError,
};
use aelita_session::{
    ActorHandle, AnswerBoundary, ConfigUpdate, ForkRange, ForkRequest, HistoryTail, MailAddr,
    MailError, MailReply, ModeAction, ModeChange, ModeExtension, ModeInput, ModeRequest,
    ModeRewind, ModeStatus, ModeStop, Receipt, ResumeOptions, RewindPoint, RewindReceipt,
    RewindRequest, RunConfig, Session, SessionCommand, SessionConfig, SessionError, SessionMail,
    SessionMode, SessionRuntime, SessionStatus, StorageError,
};
use aelita_tool_executor::{ExecutionConfig, OutputLimits, ToolSet};
use aelita_types::context::{Context, ConversationItem, SyntheticReason};
use aelita_types::id::{
    ChannelCapacity, ContextWindow, EndpointUrl as ModelUrl, HookName, MaxOutputTokens, ModeName,
    ModelId, PromptId, SessionId, Timestamp, TurnIndex,
};
use aelita_types::prompt::{Prompt, PromptContent};
use aelita_types::protocol::{ApiProtocol, ReasoningEffort, Usage};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const LOCAL_WAIT: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_millis(25);
const CHAT: &str = "/v1/chat/completions";

fn now() -> Timestamp {
    Timestamp::new(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap(),
    )
}

fn recorded(name: &str) -> Value {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../aelita-protocol/tests/fixtures/openai_chat_recorded_cassettes.json"
    ))
    .unwrap();
    records
        .into_iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some(name))
        .unwrap()
}

fn question(name: &str) -> QueuedPrompt {
    let record = recorded(name);
    let text = record
        .pointer("/request/messages")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .unwrap()
        .get("content")
        .unwrap()
        .as_str()
        .unwrap();
    QueuedPrompt {
        prompt: Prompt::user_text(PromptId::now_v7(), now(), text),
        follow_up: FollowUpMode::Single,
    }
}

fn mode(name: &'static str) -> SessionMode {
    SessionMode {
        name: ModeName::try_new(Arc::from(name)).unwrap(),
        extension: None,
    }
}

struct Host {
    directory: TempDir,
    sampler: SamplerMailAddr,
    actor: JoinHandle<()>,
}

impl Host {
    fn start() -> Self {
        Self::start_in(Path::new(env!("CARGO_TARGET_TMPDIR")))
    }

    fn start_in(root: &Path) -> Self {
        let (sampler, actor) = SamplerActor::spawn(SamplerActorConfig::default());
        Self {
            directory: tempfile::tempdir_in(root).unwrap(),
            sampler,
            actor,
        }
    }

    fn path(&self) -> AbsolutePathBuf {
        AbsolutePathBuf::from_absolute_path_checked(self.directory.path().join("context.json"))
            .unwrap()
    }

    fn config(&self, live: bool) -> SessionConfig {
        let (base, model, credential) = if live {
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
        } else {
            let sample = recorded("annotations_unary");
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
        // 本地用例由真实 Sampler 在发往网络前拒绝超限请求。
        if !live {
            options.max_request_bytes = Some(MaxRequestBytes::try_new(1).unwrap());
        }
        SessionConfig {
            context_path: self.path(),
            mode: mode("exec"),
            permission_mode: PermissionMode::Default,
            mail_capacity: ChannelCapacity::try_new(8).unwrap(),
            control_capacity: ChannelCapacity::try_new(8).unwrap(),
            run: RunConfig {
                window: ModelWindowSpec::new(
                    model,
                    protocol,
                    ModelUrl::try_new(Arc::from(endpoint.base_url.as_str())).unwrap(),
                    ContextWindow::try_new(128_000).unwrap(),
                    max_tokens,
                ),
                endpoint: Arc::new(endpoint),
                path: CHAT.to_owned(),
                headers: vec![],
                options,
                channel_capacity: ChannelCapacity::try_new(1).unwrap(),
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
                length_continuation: vec![],
                carryover: None,
                reconstruction: None,
            },
        }
    }

    fn runtime(&self, capacity: usize) -> (SessionRuntime<()>, ObservationReceiver) {
        self.runtime_with_tools(
            capacity,
            ToolSet::build([]).unwrap(),
            AnalyzerRegistry::default(),
        )
    }

    fn runtime_with_tools(
        &self,
        capacity: usize,
        tools: Arc<ToolSet<()>>,
        analyzers: AnalyzerRegistry,
    ) -> (SessionRuntime<()>, ObservationReceiver) {
        let (events, receiver) = observation_channel(ChannelCapacity::try_new(capacity).unwrap());
        let session = SessionRuntime {
            sampler: self.sampler.clone(),
            compaction: V1CompactionStrategy::new(V1Config::default(), self.sampler.clone())
                .unwrap(),
            hooks: Box::new(NoopHook {
                name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
            }),
            permission: PermissionSession::try_new(
                PermissionConfig::default(),
                vec![],
                analyzers,
                None,
            )
            .unwrap(),
            approvals: None,
            reviewer: None,
            execution: Box::new(move |_, cancellation| ExecutionConfig {
                tools: Arc::clone(&tools),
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
            }),
            events,
            now,
        };
        (session, receiver)
    }

    fn stored(&self) -> Context {
        read_window(&self.path())
    }

    async fn open(&self, capacity: usize) -> (MailAddr, ActorHandle, ObservationReceiver) {
        let (runtime, events) = self.runtime(capacity);
        let (addr, handle) = Session::new(SessionId::now_v7(), self.config(false), runtime)
            .await
            .unwrap();
        (addr, handle, events)
    }

    async fn stop(self) {
        self.sampler.shutdown().await.unwrap();
        self.actor.await.unwrap();
    }
}

fn read_window(path: &AbsolutePathBuf) -> Context {
    let bytes = fs::read(path.as_path()).unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        json.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["conversations"]
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn branch(addr: &MailAddr, request: ForkRequest) -> Result<AbsolutePathBuf, MailError> {
    let (tx, rx) = oneshot::channel();
    addr.control
        .send(SessionCommand::Fork(request, tx))
        .await
        .unwrap();
    timeout(LOCAL_WAIT, rx).await.unwrap().unwrap()
}

async fn fork(addr: &MailAddr, target: AbsolutePathBuf) -> Result<AbsolutePathBuf, MailError> {
    branch(addr, ForkRequest::new(target, ForkRange::Full)).await
}

async fn rewind(
    addr: &MailAddr,
    expected: HistoryTail,
    point: RewindPoint,
) -> Result<RewindReceipt, MailError> {
    let (tx, rx) = oneshot::channel();
    addr.control
        .send(SessionCommand::Rewind(
            RewindRequest { expected, point },
            tx,
        ))
        .await
        .unwrap();
    timeout(LOCAL_WAIT, rx).await.unwrap().unwrap()
}

fn send_mode(
    addr: &MailAddr,
    target: ModeName,
    action: ModeAction,
) -> oneshot::Receiver<Result<ModeStatus, MailError>> {
    let (tx, rx) = oneshot::channel();
    addr.control
        .try_send(SessionCommand::Mode(ModeRequest { target, action }, tx))
        .unwrap();
    rx
}

async fn extension(addr: &MailAddr, action: ModeAction) -> Result<ModeStatus, MailError> {
    timeout(LOCAL_WAIT, send_mode(addr, mode("exec").name, action))
        .await
        .unwrap()
        .unwrap()
}

async fn status(addr: &MailAddr) -> SessionStatus {
    let (tx, rx) = oneshot::channel();
    addr.control.send(SessionCommand::Status(tx)).await.unwrap();
    timeout(LOCAL_WAIT, rx).await.unwrap().unwrap().unwrap()
}

type Pending = oneshot::Receiver<Result<Receipt, MailError>>;

// 投递与等待分开，才能在一封信尚未答复时检查后续控制邮件。
fn control(addr: &MailAddr, command: impl FnOnce(MailReply) -> SessionCommand) -> Pending {
    let (reply, rx) = oneshot::channel();
    addr.control.try_send(command(reply)).unwrap();
    rx
}

fn limit_to_one_turn(host: &Host, addr: &MailAddr) -> Pending {
    let mut next = host.config(false).run;
    next.limits.max_turns = Some(NonZeroU32::MIN);
    let update = ConfigUpdate {
        source: ConfigChangeSource::User,
        changes: vec![ConfigChange {
            key: "max_turns".into(),
            previous: None,
            current: Some("1".into()),
        }],
        next,
    };
    control(addr, |tx| SessionCommand::Configure(Box::new(update), tx))
}

async fn received(rx: Pending) -> Result<Receipt, MailError> {
    timeout(LOCAL_WAIT, rx).await.unwrap().unwrap()
}

// 等过多个真实空闲期限，再通过旧地址继续操作，确认没有换实例。
async fn stays_online(addr: &MailAddr) {
    assert!(timeout(IDLE * 3, addr.input.closed()).await.is_err());
    assert!(!addr.control.is_closed());
}

fn submit(addr: &MailAddr, record: QueueRecord) -> Pending {
    let (reply, rx) = oneshot::channel();
    addr.input.try_send(SessionMail { record, reply }).unwrap();
    rx
}

async fn through_finish(
    events: &mut ObservationReceiver,
    wait: Duration,
) -> (Vec<Event>, AgentLoopFinished) {
    timeout(wait, async {
        let mut log = vec![];
        loop {
            let event = events.recv().await.expect("会话提前退出");
            let Event::AgentLoopFinished(end) = event else {
                log.push(event);
                continue;
            };
            return (log, end);
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn create_close_resume_and_explicit_retry_use_one_committed_window() {
    let host = Host::start();
    let (runtime, mut events) = host.runtime(32);
    let id = SessionId::now_v7();
    let (addr, handle) = Session::new(id, host.config(false), runtime).await.unwrap();
    let Some(Event::SessionInitialized(started)) = events.recv().await else {
        panic!("缺少新建事件")
    };
    assert_eq!(started.session_id, id);
    let (duplicate, _receiver) = host.runtime(1);
    let created = Session::new(SessionId::now_v7(), host.config(false), duplicate).await;
    let Err(SessionError::Storage(StorageError::AlreadyExists(path))) = created else {
        panic!("重复新建覆盖了原会话")
    };
    assert_eq!(path, host.path());
    assert!(host.stored().is_empty());

    let prompt = question("moderation_unary_clean");
    let expected = prompt.prompt.clone();
    let receipt = submit(&addr, QueueRecord::Push(prompt));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    let Some(Event::AgentLoopStarted(start)) = log.first() else {
        panic!("缺少运行起点")
    };
    assert_eq!(start.trigger_prompt_id, Some(expected.id));
    let LoopOutcome::Failed(failure) = end.outcome else {
        panic!("应拒绝超限请求")
    };
    let TurnFailure::Model(model) = failure.as_ref() else {
        panic!("应报告模型错误")
    };
    assert_eq!(model.kind, CanonicalErrorKind::ContextLength);
    assert_eq!(end.turn_count, 1);
    let saved = host.stored();
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("输入未单独写入工作窗口")
    };
    assert_eq!(item.prompt, expected);
    let closed = handle.close().await.unwrap();
    assert_eq!(closed.session_id, id);
    assert_eq!(closed.total_usage, end.total_usage);
    assert_eq!(closed.next_turn, TurnIndex::new(1));
    assert_eq!(closed.reason, SessionCloseReason::UserClosed);
    assert!(addr.input.is_closed() && addr.control.is_closed());
    let Some(Event::SessionClosed(event)) = events.recv().await else {
        panic!("缺少关闭事件")
    };
    assert_eq!(event.total_usage, closed.total_usage);

    let (runtime, mut events) = host.runtime(32);
    let (addr, handle) = Session::resume(
        ResumeOptions {
            next_turn: closed.next_turn,
            total_usage: closed.total_usage,
            ..ResumeOptions::new(id)
        },
        host.config(false),
        runtime,
    )
    .await
    .unwrap();
    let Some(Event::SessionResumed(resumed)) = events.recv().await else {
        panic!("缺少恢复事件")
    };
    assert_eq!(resumed.session.session_id, id);
    assert_eq!(resumed.next_turn, closed.next_turn);
    assert!(!resumed.history_repaired);
    assert!(!status(&addr).await.busy);
    let rx = control(&addr, SessionCommand::Continue);
    assert_eq!(received(rx).await.unwrap(), Receipt::Queued);
    let (log, retry) = through_finish(&mut events, LOCAL_WAIT).await;
    let Some(Event::AgentLoopStarted(start)) = log.first() else {
        panic!("没有继续运行")
    };
    assert_eq!(start.start_turn, closed.next_turn);
    assert_eq!(retry.turn_count, 1);
    assert_eq!(host.stored(), saved);
    drop(addr);
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.reason, SessionCloseReason::HostShutdown);
    assert_eq!(exit.next_turn, TurnIndex::new(2));
    host.stop().await;
}

#[tokio::test]
async fn idle_fork_resumes_independently_and_never_replaces_an_existing_file() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(16).await;
    let first = question("moderation_unary_clean");
    let accepted = submit(&addr, QueueRecord::Push(first));
    assert_eq!(received(accepted).await.unwrap(), Receipt::Queued);
    through_finish(&mut events, LOCAL_WAIT).await;
    let original = host.stored();
    let parent_id = status(&addr).await.session_id;
    let target = host.path().parent().unwrap().join("branch/context.json");
    let path = fork(&addr, target.clone()).await.unwrap();
    assert_eq!(path, target);
    let Some(Event::SessionForked(child_id)) = events.recv().await else {
        panic!("原会话未报告分支身份")
    };
    assert_ne!(child_id, parent_id);

    // 回执可直接用于冷恢复。分支沿用工作窗口，独立记录后续轮次与用量。
    let mut config = host.config(false);
    config.context_path = path;
    let (runtime, mut child_events) = host.runtime(16);
    let (branch, child) = Session::resume(
        ResumeOptions {
            origin: SessionOrigin::Forked(parent_id),
            ..ResumeOptions::new(child_id)
        },
        config,
        runtime,
    )
    .await
    .unwrap();
    let Some(Event::SessionResumed(resumed)) = child_events.recv().await else {
        panic!("缺少分支恢复事件")
    };
    assert_eq!(resumed.session.session_id, child_id);
    assert_eq!(resumed.origin, SessionOrigin::Forked(parent_id));
    assert_eq!(resumed.next_turn, TurnIndex::new(0));
    assert_eq!(resumed.total_usage, Usage::default());
    assert!(!status(&branch).await.busy);
    let saved = read_window(&target);
    assert_eq!(saved, original);

    let second = question("annotations_unary");
    let accepted = submit(&branch, QueueRecord::Push(second));
    assert_eq!(received(accepted).await.unwrap(), Receipt::Queued);
    through_finish(&mut child_events, LOCAL_WAIT).await;
    assert_eq!(child.close().await.unwrap().next_turn, TurnIndex::new(1));
    let changed = read_window(&target);
    assert_eq!(changed.len(), original.len() + 1);
    assert_eq!(host.stored(), original);

    for destination in [host.path(), target] {
        let before = fs::read(destination.as_path()).unwrap();
        let Err(MailError::Storage(StorageError::AlreadyExists(path))) =
            fork(&addr, destination.clone()).await
        else {
            panic!("分支不能覆盖已有文件")
        };
        assert_eq!(path, destination);
        assert_eq!(fs::read(path.as_path()).unwrap(), before);
        let Some(Event::SessionForkFailed(_)) = events.recv().await else {
            panic!("缺少分支创建失败事件")
        };
    }
    let exit = handle.close().await.unwrap();
    assert_eq!(exit.session_id, parent_id);
    assert_eq!(exit.next_turn, TurnIndex::new(1));
    host.stop().await;
}

#[tokio::test]
async fn busy_fork_replies_with_the_last_commit_before_the_active_run_finishes() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(1).await;
    let first = submit(&addr, QueueRecord::Push(question("moderation_unary_clean")));
    assert_eq!(received(first).await.unwrap(), Receipt::Queued);
    through_finish(&mut events, LOCAL_WAIT).await;
    let committed = host.stored();
    assert_eq!(committed.len(), 1);

    // PromptAdded 表示第二条输入已进入运行窗口。暂停消费单槽观测通道，阻止本轮提交。
    let second = question("annotations_unary");
    let id = second.prompt.id;
    let accepted = submit(&addr, QueueRecord::Push(second));
    assert_eq!(received(accepted).await.unwrap(), Receipt::Queued);
    let added = timeout(LOCAL_WAIT, async {
        loop {
            let Event::PromptAdded(added) = events.recv().await.unwrap() else {
                continue;
            };
            return added;
        }
    })
    .await
    .unwrap();
    assert_eq!(added.item.prompt.id, id);
    assert!(status(&addr).await.busy);
    let target = host.path().parent().unwrap().join("busy.json");
    // 两个调用方同时争用同一目标。只有原子创建成功的一方能拿到可恢复的文件。
    let a = ForkRequest::new(target.clone(), ForkRange::Full);
    let b = ForkRequest::new(target.clone(), ForkRange::Full);
    let ids = (a.child_id, b.child_id);
    let parent_id = status(&addr).await.session_id;
    let copies = tokio::join!(branch(&addr, a), branch(&addr, b));
    let (path, conflict, child_id) = match copies {
        (Ok(path), Err(error)) => (path, error, ids.0),
        (Err(error), Ok(path)) => (path, error, ids.1),
        _ => panic!("同一分支路径只能有一个创建者"),
    };
    let MailError::Storage(StorageError::AlreadyExists(existing)) = conflict else {
        panic!("创建冲突应当回信给失败的一方")
    };
    assert_eq!(existing, target);
    assert_eq!(path, target);
    assert!(status(&addr).await.busy);
    let mut config = host.config(false);
    config.context_path = path;
    let (runtime, _child_events) = host.runtime(4);
    let (branch, child) = Session::resume(
        ResumeOptions {
            origin: SessionOrigin::Forked(parent_id),
            ..ResumeOptions::new(child_id)
        },
        config,
        runtime,
    )
    .await
    .unwrap();
    let branch_id = status(&branch).await.session_id;
    assert_ne!(branch_id, parent_id);
    let saved = read_window(&target);
    assert_eq!(saved, committed);
    child.close().await.unwrap();

    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    assert!(log.iter().any(|event| {
        let Event::SessionForked(created) = event else {
            return false;
        };
        *created == branch_id
    }));
    assert_eq!(end.turn_count, 1);
    let current = host.stored();
    let Some(ConversationItem::User(last)) = current.conversations().last() else {
        panic!("原会话丢失了运行中的输入")
    };
    assert_eq!(last.prompt.id, id);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn queue_changes_and_configuration_are_reduced_by_agent_loop() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(32).await;
    let rx = limit_to_one_turn(&host, &addr);
    let input = question("annotations_unary");
    let id = input.prompt.id;
    let at = input.prompt.created_at;
    let duplicate = QueuedPrompt {
        prompt: input.prompt.clone(),
        follow_up: input.follow_up,
    };
    let receipts = [
        submit(&addr, QueueRecord::Push(input)),
        submit(&addr, QueueRecord::Push(duplicate)),
        submit(
            &addr,
            QueueRecord::Hold(PromptChange {
                id,
                at: Timestamp::new(at.into_inner() + 1),
            }),
        ),
        submit(&addr, QueueRecord::Unhold(PromptChange { id, at })),
    ];
    for receipt in receipts {
        assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    }
    assert_eq!(received(rx).await.unwrap(), Receipt::Queued);
    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    let [
        Event::SessionInitialized(_),
        Event::AgentLoopStarted(_),
        Event::SessionConfigChanged(config),
        Event::PromptQueueChanged(_),
        Event::PromptRejected(duplicate),
        Event::PromptQueueChanged(_),
        Event::PromptRejected(stale),
    ] = log.as_slice()
    else {
        panic!("配置和队列事件顺序不符")
    };
    assert_eq!(config.changes.len(), 1);
    assert_eq!(duplicate.prompt_id, id);
    assert_eq!(stale.prompt_id, id);
    assert_eq!(end.turn_count, 0);
    assert!(host.stored().is_empty());
    let tail = status(&addr).await.tail;
    let Err(MailError::PendingWork) = rewind(&addr, tail, RewindPoint::BeforePrompt(id)).await
    else {
        panic!("挂起输入不能随回退丢失")
    };
    handle.set_idle_timeout(Some(IDLE));
    stays_online(&addr).await;
    let at = Timestamp::new(at.into_inner() + 2);
    let receipt = submit(&addr, QueueRecord::Unhold(PromptChange { id, at }));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let (_, end) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(end.turn_count, 1);
    assert_eq!(host.stored().len(), 1);
    timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    host.stop().await;
}

#[tokio::test]
async fn busy_commands_cancel_one_run_and_defer_mutation_without_losing_later_input() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(1).await;
    // 暂不领取初始化事件。运行中的观测发送会等待宿主腾出槽位。
    let first = question("annotations_unary");
    let first_id = first.prompt.id;
    let receipt = submit(&addr, QueueRecord::Push(first));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    assert!(status(&addr).await.busy);
    let change = ModeChange {
        next: mode("plan"),
        reason: None,
    };
    let mut applied = control(&addr, |tx| SessionCommand::SwitchMode(change, tx));
    let receipt = control(&addr, SessionCommand::Interrupt);
    assert_eq!(received(receipt).await.unwrap(), Receipt::Applied);
    let next = question("moderation_unary_clean");
    let second_id = next.prompt.id;
    let accepted = submit(&addr, QueueRecord::Push(next));
    assert_eq!(received(accepted).await.unwrap(), Receipt::Queued);
    assert_eq!(status(&addr).await.mode, mode("exec").name);
    assert!(applied.try_recv().is_err());
    let (first, aborted) = through_finish(&mut events, LOCAL_WAIT).await;
    let [
        Event::SessionInitialized(_),
        Event::AgentLoopStarted(started),
        ..,
    ] = first.as_slice()
    else {
        panic!("缺少首次运行")
    };
    assert_eq!(started.trigger_prompt_id, Some(first_id));
    let LoopOutcome::Interrupted(_) = aborted.outcome else {
        panic!("中断没有到达 AgentLoop")
    };
    assert_eq!(received(applied).await.unwrap(), Receipt::Applied);
    let (second, done) = through_finish(&mut events, LOCAL_WAIT).await;
    let [
        Event::ModeChanged(changed),
        Event::AgentLoopStarted(started),
        ..,
    ] = second.as_slice()
    else {
        panic!("切换模式必须早于第二次运行")
    };
    assert_eq!(started.trigger_prompt_id, Some(second_id));
    assert_eq!(changed.current_mode, mode("plan").name);
    assert_eq!(done.turn_count, 1);
    let saved = host.stored();
    let Some(ConversationItem::User(last)) = saved.conversations().last() else {
        panic!("中断后的输入丢失")
    };
    assert_eq!(last.prompt.id, second_id);
    let state = status(&addr).await;
    assert!(!state.busy);
    assert_eq!(state.mode, changed.current_mode);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn lifecycle_remains_exclusive_under_backpressure_and_observer_loss() {
    let host = Host::start();
    let (addr, handle, _blocked) = host.open(1).await;
    let receipt = submit(&addr, QueueRecord::Push(question("moderation_unary_clean")));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    assert!(status(&addr).await.busy);
    let exit = timeout(LOCAL_WAIT, handle.close()).await.unwrap();
    let Err(SessionError::DeliveryBlocked) = exit else {
        panic!("不能把未交付事件报告成正常退出")
    };
    assert!(addr.input.is_closed());
    let (runtime, events) = host.runtime(8);
    let (addr, handle) = Session::resume(
        ResumeOptions::new(SessionId::now_v7()),
        host.config(false),
        runtime,
    )
    .await
    .unwrap();
    assert!(!status(&addr).await.busy);
    drop(events);
    let result = timeout(LOCAL_WAIT, handle.join()).await.unwrap();
    let Err(SessionError::ObserverClosed) = result else {
        panic!("观测端退出未终止会话")
    };
    assert!(addr.control.is_closed());
    host.stop().await;
}

#[tokio::test]
async fn permission_gate_and_handle_drop_leave_a_resumable_session() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(8);
    let mut policy = PermissionConfig::default();
    policy.policy_lock.forbid_bypass = true;
    runtime.permission =
        PermissionSession::try_new(policy, vec![], AnalyzerRegistry::default(), None).unwrap();
    let (addr, handle) = Session::new(SessionId::now_v7(), host.config(false), runtime)
        .await
        .unwrap();
    let rx = control(&addr, |tx| {
        SessionCommand::SetPermissionMode(PermissionMode::Bypass, tx)
    });
    let Err(MailError::Permission(_)) = received(rx).await else {
        panic!("策略拒绝未返回给发件人")
    };
    assert_eq!(status(&addr).await.permission_mode, PermissionMode::Default);
    let rx = control(&addr, |tx| {
        SessionCommand::SetPermissionMode(PermissionMode::ReadOnly, tx)
    });
    // 在等待设置回执前先投递查询，验证同一控制邮箱按序处理。
    let (query, status_reply) = oneshot::channel();
    addr.control
        .try_send(SessionCommand::Status(query))
        .unwrap();
    assert_eq!(received(rx).await.unwrap(), Receipt::Applied);
    assert_eq!(
        status_reply.await.unwrap().unwrap().permission_mode,
        PermissionMode::ReadOnly
    );
    drop(handle);
    timeout(LOCAL_WAIT, addr.control.closed()).await.unwrap();
    let mut log = vec![];
    while let Some(event) = events.recv().await {
        log.push(event);
    }
    let [
        Event::SessionInitialized(started),
        Event::ChangeRejected(_),
        Event::PermissionModeChanged(PermissionMode::ReadOnly),
        Event::SessionClosed(_),
    ] = log.as_slice()
    else {
        panic!("权限事件链不完整")
    };
    let (runtime, _events) = host.runtime(8);
    let (addr, handle) = Session::resume(
        ResumeOptions::new(started.session_id),
        host.config(false),
        runtime,
    )
    .await
    .unwrap();
    let resumed = status(&addr).await;
    assert_eq!(resumed.session_id, started.session_id);
    assert_eq!(resumed.permission_mode, PermissionMode::Default);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn corrupt_workspace_is_reported_without_overwriting_the_file() {
    let host = Host::start();
    let (_, handle, _events) = host.open(4).await;
    handle.close().await.unwrap();
    // 模拟磁盘截断，数据取自刚刚创建的真实工作窗口。
    let path = host.path();
    let mut bytes = fs::read(path.as_path()).unwrap();
    bytes.truncate(bytes.len() / 2);
    fs::write(path.as_path(), &bytes).unwrap();
    let (runtime, _events) = host.runtime(4);
    let Err(SessionError::Storage(StorageError::Json(_, _))) = Session::resume(
        ResumeOptions::new(SessionId::now_v7()),
        host.config(false),
        runtime,
    )
    .await
    else {
        panic!("损坏的窗口被当作新会话")
    };
    assert_eq!(fs::read(path.as_path()).unwrap(), bytes);
    host.stop().await;
}

/// 宿主指定允许追加的一条问题，扩展只在它实际被接纳并得到回答后记为完成。
struct FollowUp {
    next: Option<QueuedPrompt>,
}

impl ModeExtension for FollowUp {
    fn control(
        &mut self,
        _id: SessionId,
        _context: &Context,
        payload: Value,
    ) -> Result<(), String> {
        let text = payload
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or("缺少待追问的问题")?;
        self.next = Some(QueuedPrompt {
            prompt: Prompt::user_text(PromptId::now_v7(), now(), text),
            follow_up: FollowUpMode::Single,
        });
        Ok(())
    }
    fn cancel(&mut self) {
        self.next = None;
    }
    fn on_rewind(&mut self, _input: ModeRewind<'_>) {
        self.cancel();
    }
    fn on_result(&mut self, input: ModeInput<'_>) {
        let Some(next) = &self.next else { return };
        let LoopOutcome::Natural(Some(_)) = input.finished.outcome else {
            return;
        };
        if !input.cancelled && input.admitted.contains(&next.prompt.id) {
            assert_eq!(input.trigger_prompt_id, Some(next.prompt.id));
            self.next = None;
        }
    }
    fn status(&self) -> Option<Value> {
        self.next
            .as_ref()
            .map(|next| serde_json::to_value(next.prompt.id).unwrap())
    }
    fn next_prompt(&self, input: ModeInput<'_>) -> Result<Option<QueuedPrompt>, String> {
        assert!(input.context.conversations().iter().any(|item| {
            let ConversationItem::Assistant(answer) = item else {
                return false;
            };
            !answer.text_content().is_empty()
        }));
        Ok(self.next.as_ref().map(|item| QueuedPrompt {
            prompt: item.prompt.clone(),
            follow_up: item.follow_up,
        }))
    }
}

#[tokio::test]
#[ignore = "使用工作区 .env 配置的真实模型服务"]
async fn live_mode_extends_one_answer_and_resume_preserves_both_answers() {
    let host = Host::start();
    let (runtime, mut events) = host.runtime(16);
    let mut config = host.config(true);
    // 首次运行解除本地请求大小限制，第二次运行应继承已通过门禁的配置。
    config.run.options.max_request_bytes = Some(MaxRequestBytes::try_new(1).unwrap());
    config.mode.extension = Some(Box::new(FollowUp { next: None }));
    let id = SessionId::now_v7();
    let (addr, handle) = Session::new(id, config, runtime).await.unwrap();
    let update = ConfigUpdate {
        source: ConfigChangeSource::User,
        changes: vec![ConfigChange {
            key: "max_request_bytes".into(),
            previous: Some("1".into()),
            current: None,
        }],
        next: host.config(true).run,
    };
    let receipt = control(&addr, |tx| SessionCommand::Configure(Box::new(update), tx));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let command = recorded("annotations_unary")
        .pointer("/request/messages/0/content")
        .unwrap()
        .clone();
    let accepted = extension(&addr, ModeAction::Apply(command)).await.unwrap();
    let next_id: PromptId = serde_json::from_value(accepted.detail.unwrap()).unwrap();
    let first = question("moderation_unary_clean");
    let first_id = first.prompt.id;
    let receipt = submit(&addr, QueueRecord::Push(first));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let wait = Duration::from_secs(120);
    let (_, first) = through_finish(&mut events, wait).await;
    let LoopOutcome::Natural(Some(_)) = &first.outcome else {
        panic!("第一次请求未正常完成 {:?}", first.outcome)
    };
    let (log, second) = through_finish(&mut events, wait).await;
    let Some(Event::AgentLoopStarted(start)) = log.first() else {
        panic!("没有执行扩展模式的输入")
    };
    assert_eq!(start.trigger_prompt_id, Some(next_id));
    assert!(log.iter().any(|event| {
        let Event::PromptAdded(prompt) = event else {
            return false;
        };
        prompt.item.prompt.id == next_id
    }));
    assert_eq!(
        extension(&addr, ModeAction::Query).await.unwrap().detail,
        None
    );
    let LoopOutcome::Natural(Some(_)) = &second.outcome else {
        panic!("第二次请求未正常完成 {:?}", second.outcome)
    };
    assert!(!status(&addr).await.busy);
    let saved = host.stored();
    let answers = saved
        .conversations()
        .iter()
        .filter_map(|item| {
            let ConversationItem::Assistant(answer) = item else {
                return None;
            };
            Some(answer.text_content())
        })
        .collect::<Vec<_>>();
    assert_eq!(answers.len(), 2);
    assert!(answers.iter().all(|answer| !answer.trim().is_empty()));
    assert!(answers.first().unwrap().to_lowercase().contains("paris"));

    // 完成两次真实回答后，分支沿用完整对话，费用和轮次独立起算。
    let target = host.path().parent().unwrap().join("answers.json");
    let prefix = host.path().parent().unwrap().join("first.json");
    let path = branch(
        &addr,
        ForkRequest::new(prefix, ForkRange::ThroughPrompt(first_id)),
    )
    .await
    .unwrap();
    assert_eq!(
        read_window(&path).conversations(),
        saved.conversations().get(..2).unwrap()
    );
    let tail = host.path().parent().unwrap().join("recent.json");
    let path = branch(
        &addr,
        ForkRequest::new(tail, ForkRange::LastTurns(NonZeroUsize::MIN)),
    )
    .await
    .unwrap();
    assert_eq!(
        read_window(&path).conversations(),
        saved.conversations().get(2..).unwrap()
    );
    let path = fork(&addr, target).await.unwrap();
    let branch = read_window(&path);
    assert_eq!(branch, saved);
    let exit = handle.close().await.unwrap();
    assert_eq!(exit.total_usage, second.total_usage);
    assert_eq!(exit.next_turn, TurnIndex::new(2));
    let (runtime, mut events) = host.runtime(4);
    let (addr, handle) = Session::resume(
        ResumeOptions {
            next_turn: exit.next_turn,
            total_usage: exit.total_usage,
            ..ResumeOptions::new(id)
        },
        host.config(true),
        runtime,
    )
    .await
    .unwrap();
    let Some(Event::SessionResumed(resumed)) = events.recv().await else {
        panic!("缺少恢复事件")
    };
    assert_eq!(resumed.session.session_id, id);
    assert_eq!(resumed.total_usage, exit.total_usage);
    assert_eq!(resumed.next_turn, exit.next_turn);
    assert!(!resumed.history_repaired);
    assert!(!status(&addr).await.busy);
    assert_eq!(host.stored(), saved);
    handle.close().await.unwrap();
    host.stop().await;
}

/// 按工作区指令文件的实际路径去重。该内容只用于本地启动与恢复，不发起模型调用。
struct WorkspaceInstructions {
    name: HookName,
}

impl Hook for WorkspaceInstructions {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_start<'a>(
        &'a mut self,
        params: SessionStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async move {
            if params
                .context
                .conversations()
                .iter()
                .any(|item| item.synthetic_reason() == Some(SyntheticReason::ProjectInstructions))
            {
                return ContextHookAction::Proceed;
            }
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../AGENTS.md");
            let instructions = fs::read_to_string(&path).unwrap();
            ContextHookAction::Inject(vec![ContextInjection {
                content: vec![PromptContent::text(instructions)],
                reason: SyntheticReason::ProjectInstructions,
                tag: None,
                dedup_key: Some(path.display().to_string()),
            }])
        })
    }
}

#[tokio::test]
async fn resume_keeps_startup_instructions_once_without_triggering_a_turn() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(1);
    runtime.hooks = Box::new(WorkspaceInstructions {
        name: HookName::try_new(Arc::from("AGENTS.md")).unwrap(),
    });
    let (addr, handle) = Session::new(SessionId::now_v7(), host.config(false), runtime)
        .await
        .unwrap();
    let Some(Event::SessionInitialized(_)) = events.recv().await else {
        panic!("缺少初始化事件")
    };
    let Some(Event::PromptAdded(added)) = events.recv().await else {
        panic!("启动注入未交付")
    };
    assert_eq!(added.turn, None);
    assert!(!status(&addr).await.busy);
    let saved = host.stored();
    let [ConversationItem::User(first)] = saved.conversations() else {
        panic!("启动内容缺失")
    };
    assert_eq!(first, &added.item);
    handle.close().await.unwrap();

    let (mut runtime, mut events) = host.runtime(4);
    runtime.hooks = Box::new(WorkspaceInstructions {
        name: HookName::try_new(Arc::from("AGENTS.md")).unwrap(),
    });
    let (addr, handle) = Session::resume(
        ResumeOptions::new(SessionId::now_v7()),
        host.config(false),
        runtime,
    )
    .await
    .unwrap();
    assert!(!status(&addr).await.busy);
    assert_eq!(handle.close().await.unwrap().next_turn, TurnIndex::new(0));
    let Some(Event::SessionResumed(_)) = events.recv().await else {
        panic!("缺少恢复事件")
    };
    let Some(Event::SessionClosed(_)) = events.recv().await else {
        panic!("恢复时重复注入了工作区指令")
    };
    assert_eq!(host.stored(), saved);
    host.stop().await;
}

#[tokio::test]
async fn manual_compaction_and_idle_controls_do_not_invent_a_prompt() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(16).await;
    let receipt = control(&addr, SessionCommand::Interrupt);
    assert_eq!(received(receipt).await.unwrap(), Receipt::Idle);
    let receipt = control(&addr, SessionCommand::Continue);
    let Err(MailError::NoPendingHistory) = received(receipt).await else {
        panic!("空窗口不能继续")
    };
    let receipt = control(&addr, |tx| SessionCommand::ForceCompact(None, tx));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let (log, done) = through_finish(&mut events, LOCAL_WAIT).await;
    let [
        Event::SessionInitialized(_),
        Event::AgentLoopStarted(start),
        Event::CompactionStarted(compact),
        Event::CompactionEnded(_),
    ] = log.as_slice()
    else {
        panic!("缺少手动压缩起止事件")
    };
    assert_eq!(start.trigger_prompt_id, None);
    assert_eq!(compact.trigger, CompactionTrigger::Manual);
    assert_eq!(done.turn_count, 0);
    assert!(host.stored().is_empty());
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn failed_sampler_still_commits_admitted_input_before_fatal_exit() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(32).await;
    host.sampler.shutdown().await.unwrap();
    let prompt = question("moderation_unary_clean");
    let expected = prompt.prompt.id;
    let receipt = submit(&addr, QueueRecord::Push(prompt));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let (_, end) = through_finish(&mut events, LOCAL_WAIT).await;
    let LoopOutcome::Failed(failure) = end.outcome else {
        panic!("流程错误未交付")
    };
    let TurnFailure::Internal(_) = failure.as_ref() else {
        panic!("采样器退出需报告流程错误")
    };
    let saved = host.stored();
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("最后一项应为原始输入")
    };
    assert_eq!(item.prompt.id, expected);
    let Some(Event::SessionClosed(closed)) = events.recv().await else {
        panic!("缺少异常退出事件")
    };
    assert_eq!(closed.reason, SessionCloseReason::FatalError);
    let Err(SessionError::Agent(error)) = handle.join().await else {
        panic!("缺少采样调度故障")
    };
    let LoopError::Sampler(TransportError::ActorClosed) = *error else {
        panic!("故障类型错误")
    };
    host.actor.await.unwrap();
}

#[tokio::test]
async fn input_only_sender_can_finish_after_the_control_address_is_gone() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(16).await;
    let input = addr.input.clone();
    drop(addr);

    let prompt = question("moderation_unary_clean");
    let id = prompt.prompt.id;
    let (reply, receipt) = oneshot::channel();
    input
        .send(SessionMail {
            record: QueueRecord::Push(prompt),
            reply,
        })
        .await
        .unwrap();
    drop(input);
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.reason, SessionCloseReason::HostShutdown);
    let (_, end) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(end.turn_count, 1);
    let saved = host.stored();
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("离线前已受理的输入丢失")
    };
    assert_eq!(item.prompt.id, id);
    host.stop().await;
}

/// 运行获批后才能领取输入。宿主撤回确认时，本次运行停在门禁处。
struct ConfirmRun {
    name: HookName,
    requests: mpsc::Sender<oneshot::Sender<()>>,
}

impl Hook for ConfirmRun {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_loop_start<'a>(
        &'a mut self,
        _params: LoopStartParams<'a>,
    ) -> BoxFuture<'a, ContextHookAction> {
        Box::pin(async {
            let (tx, rx) = oneshot::channel();
            match self.requests.send(tx).await {
                Ok(()) => match rx.await {
                    Ok(()) => ContextHookAction::Proceed,
                    Err(error) => ContextHookAction::Abort(error.to_string()),
                },
                Err(error) => ContextHookAction::Abort(error.to_string()),
            }
        })
    }
}

#[tokio::test]
async fn interrupt_before_admission_keeps_the_input_without_starting_it_again() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(32);
    let (requests, mut approvals) = mpsc::channel(1);
    runtime.hooks = Box::new(ConfirmRun {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        requests,
    });
    let mut config = host.config(false);
    config.mail_capacity = ChannelCapacity::try_new(1).unwrap();
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let update = limit_to_one_turn(&host, &addr);
    assert_eq!(received(update).await.unwrap(), Receipt::Queued);
    handle.set_idle_timeout(Some(IDLE));
    stays_online(&addr).await;
    let prompt = question("moderation_unary_clean");
    let expected = prompt.prompt.id;
    let receipt = submit(&addr, QueueRecord::Push(prompt));
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let confirmation = timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap();
    let state = status(&addr).await;
    let Err(MailError::Busy) = rewind(&addr, state.tail, RewindPoint::BeforePrompt(expected)).await
    else {
        panic!("等待准入时仍处于忙态")
    };
    stays_online(&addr).await;
    let rx = control(&addr, SessionCommand::Interrupt);
    assert_eq!(received(rx).await.unwrap(), Receipt::Applied);
    confirmation.send(()).unwrap();
    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    let [Event::SessionInitialized(_), Event::AgentLoopStarted(_)] = log.as_slice() else {
        panic!("确认前不应消费配置和输入")
    };
    let LoopOutcome::Interrupted(_) = end.outcome else {
        panic!("未收到中断事件")
    };
    assert_eq!(end.turn_count, 0);
    assert!(!status(&addr).await.busy, "被中断的输入未经确认又自动开工");
    assert!(host.stored().is_empty());
    stays_online(&addr).await;

    // 单槽队列被归还的输入占满，发件人仍能收到退信并通过控制地址继续。
    let more = submit(&addr, QueueRecord::Push(question("annotations_unary")));
    let Err(MailError::Full) = received(more).await else {
        panic!("暂停的队列已满")
    };
    let rx = control(&addr, SessionCommand::Continue);
    assert_eq!(received(rx).await.unwrap(), Receipt::Queued);
    timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    let [
        Event::AgentLoopStarted(_),
        Event::SessionConfigChanged(change),
        Event::PromptQueueChanged(_),
        ..,
    ] = log.as_slice()
    else {
        panic!("继续时应先应用未领取的配置，再领取输入")
    };
    let [setting] = change.changes.as_slice() else {
        panic!("配置变更未归还")
    };
    assert_eq!(setting.key, "max_turns");
    assert_eq!(end.turn_count, 1);
    let saved = host.stored();
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("继续后应只领取一次")
    };
    assert_eq!(item.prompt.id, expected);
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.next_turn, TurnIndex::new(1));
    host.stop().await;
}

#[tokio::test]
async fn idle_unload_waits_for_both_mailbox_permits_and_can_be_disabled() {
    let host = Host::start();
    let (addr, handle, mut events) = host.open(32).await;
    let id = status(&addr).await.session_id;
    let input = addr.input.reserve().await.unwrap();
    handle.set_idle_timeout(Some(IDLE));
    stays_online(&addr).await;

    // 预约尚未投递时两个通道都可以显示为空。旧预约必须仍能交接，且只执行一次。
    let command = addr.control.reserve().await.unwrap();
    let prompt = question("moderation_unary_clean");
    let expected = prompt.prompt.id;
    let (reply, receipt) = oneshot::channel();
    input.send(SessionMail {
        record: QueueRecord::Push(prompt),
        reply,
    });
    assert_eq!(received(receipt).await.unwrap(), Receipt::Queued);
    let (_, end) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(end.turn_count, 1);
    stays_online(&addr).await;

    handle.set_idle_timeout(None);
    let (tx, rx) = oneshot::channel();
    command.send(SessionCommand::Status(tx));
    assert_eq!(
        timeout(LOCAL_WAIT, rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .session_id,
        id
    );
    stays_online(&addr).await;
    handle.set_idle_timeout(Some(IDLE));
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.reason, SessionCloseReason::HostShutdown);
    assert_eq!(exit.next_turn, TurnIndex::new(1));
    assert_eq!(exit.total_usage, end.total_usage);
    assert!(addr.input.is_closed() && addr.control.is_closed());
    let Some(Event::SessionEvicted(SessionEvictReason::IdleTimeout)) = events.recv().await else {
        panic!("空闲回收应发布 IdleTimeout 淘汰通知")
    };
    assert!(events.recv().await.is_none());
    let saved = host.stored();
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("已受理的输入必须恰好写入一次")
    };
    assert_eq!(item.prompt.id, expected);
    host.stop().await;
}

#[tokio::test]
async fn reconnection_cancels_unload_but_observation_does_not_extend_the_deadline() {
    let host = Host::start();
    let (addr, handle, _events) = host.open(8).await;
    handle.set_idle_timeout(Some(IDLE));
    assert!(!status(&addr).await.busy);
    handle.set_idle_timeout(None);
    stays_online(&addr).await;

    // 宿主定期同步连接状态并读取会话状态。相同的策略和只读邮件不能永久推迟卸载。
    handle.set_idle_timeout(Some(IDLE));
    timeout(LOCAL_WAIT, async {
        loop {
            tokio::select! {
                biased;
                () = addr.input.closed() => break,
                () = sleep(IDLE / 5) => {
                    handle.set_idle_timeout(Some(IDLE));
                    assert!(!status(&addr).await.busy);
                }
            }
        }
    })
    .await
    .unwrap();
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.next_turn, TurnIndex::new(0));
    assert!(host.stored().is_empty());
    host.stop().await;
}

#[tokio::test]
async fn releasing_an_unused_permit_allows_unload_without_another_message() {
    let host = Host::start();
    let (addr, handle, _events) = host.open(8).await;
    let slot = addr.input.reserve().await.unwrap();
    drop(addr.control);
    handle.set_idle_timeout(Some(IDLE));
    assert!(timeout(IDLE * 3, addr.input.closed()).await.is_err());
    // 放弃投递不会唤醒 recv。只剩输入地址时也要在下一次空闲检查释放实例。
    drop(slot);
    let exit = timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    assert_eq!(exit.next_turn, TurnIndex::new(0));
    assert!(addr.input.is_closed());
    host.stop().await;
}
