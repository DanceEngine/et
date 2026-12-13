//! 通过宿主入口核对登记、分支落盘、生命周期通知和限时关停。

use std::num::NonZeroUsize;

use aelita_events::SessionEvictReason;
use aelita_session::AnswerBoundary;
use aelita_session_manager::{ForkSession, LifecycleEvent, ShutdownOutcome, ShutdownPhase};
use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{AssistantItem, UserItem};
use aelita_types::id::{ModelId, ResponseId};
use aelita_types::protocol::ReasoningEffort;
use tokio::sync::broadcast::{Receiver, error::RecvError};

use super::*;

async fn change(events: &mut Receiver<LifecycleEvent>) -> LifecycleEvent {
    timeout(WAIT, events.recv()).await.unwrap().unwrap()
}

async fn state(events: &mut Receiver<LifecycleEvent>, expected: SessionId) -> SessionState {
    let LifecycleEvent::StateChanged(id, state) = change(events).await else {
        panic!("缺少会话状态变化")
    };
    assert_eq!(id, expected);
    state
}

/// 等待真实退出和登记交接，再按重新接入流程关闭计时。
async fn wait_for_idle_unload(manager: &SessionManager<()>, id: SessionId) {
    let mut changes = manager.subscribe();
    manager
        .set_idle_timeout(id, Some(Duration::ZERO))
        .await
        .unwrap();
    let SessionState::Unloading = state(&mut changes, id).await else {
        panic!("未开始空闲卸载")
    };
    let SessionState::Dormant = state(&mut changes, id).await else {
        panic!("未完成空闲卸载")
    };
    manager.set_idle_timeout(id, None).await.unwrap();
}

#[tokio::test]
async fn idle_resume_rejects_a_consumed_prompt_even_after_a_failed_wake() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    let router = manager.router();
    let (create, mut events) = host.create(id, Sampling::Limited);
    manager.create(create).await.unwrap();
    let input = question(FIRST);
    let prompt_id = input.prompt.id;
    let retry = QueuedPrompt {
        prompt: input.prompt.clone(),
        follow_up: input.follow_up,
    };
    router.send_prompt(id, input).await.unwrap();
    finished(&mut events, WAIT).await;
    let saved = host.window(id);
    assert_eq!(saved.len(), 1);
    wait_for_idle_unload(&manager, id).await;

    // 宿主装配失败后，原登记仍可唤醒，重复输入仍应由原队列拒绝。
    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    drop(host.activation(id).await);
    let Err(ManagerError::PrepareFailed(_)) = opening.await else {
        panic!("装配中止后意外启动")
    };
    let mut sending = Box::pin(router.send_prompt(id, retry));
    assert!(poll!(&mut sending).is_pending());
    let boot = host.activation(id).await;
    let mut resumed = host.activate(boot, Sampling::Limited);
    assert_eq!(sending.await.unwrap(), Receipt::Queued);
    let (log, _) = finished(&mut resumed, WAIT).await;
    assert_eq!(host.window(id), saved, "重复投递改变了已提交的工作窗口");
    assert_duplicate_rejected(&log, prompt_id);
    manager.shutdown().await.unwrap();
    host.stop().await;
}

/// 用同一份协议录制中的请求和回答生成一组宿主已确认的历史。
fn recorded_turn(name: &str) -> (AnswerBoundary, [ConversationItem; 2]) {
    let sample = host::recorded(name);
    let model = sample.pointer("/response/model").unwrap().as_str().unwrap();
    let text = sample
        .pointer("/response/choices/0/message/content")
        .unwrap()
        .as_str()
        .unwrap();
    let prompt = question(name).prompt;
    let answer = AnswerBoundary {
        first: prompt.id,
        last: prompt.id,
        response_id: ResponseId::now_v7(),
    };
    let user = ConversationItem::User(UserItem::from_prompt(prompt));
    let reply = ConversationItem::Assistant(AssistantItem::new(
        answer.response_id,
        host::now(),
        ModelId::try_new(Arc::from(model)).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::text(text, None)],
    ));
    (answer, [user, reply])
}

#[tokio::test]
async fn idle_resume_keeps_confirmed_fork_ranges_without_host_replay() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    let (first, earlier) = recorded_turn(FIRST);
    let (second, later) = recorded_turn(SECOND);
    let window = Context::from_conversations(earlier.into_iter().chain(later).collect());
    fs::write(
        host.path(id).as_path(),
        serde_json::to_vec(&window).unwrap(),
    )
    .unwrap();
    manager
        .register(SessionRecord {
            session_id: id,
            context_path: host.path(id),
            origin: SessionOrigin::Created,
            next_turn: TurnIndex::new(2),
            total_usage: Usage::default(),
        })
        .await
        .unwrap();
    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    let boot = host.activation(id).await;
    let _events = host.activate_with_answers(boot, Sampling::Limited, vec![first, second]);
    opening.await.unwrap();

    // 仅首次加载提供边界。两次由分支唤醒，分别截取第一组和最后一组。
    wait_for_idle_unload(&manager, id).await;
    let (earlier, later) = window.conversations().split_at(2);
    for (range, expected) in [
        (ForkRange::ThroughPrompt(first.last), earlier),
        (ForkRange::LastTurns(NonZeroUsize::MIN), later),
    ] {
        let target = SessionId::now_v7();
        let mut fork = branch(&host, id, target);
        fork.request.range = range;
        let mut copying = Box::pin(manager.fork(fork));
        assert!(poll!(&mut copying).is_pending());
        let boot = host.activation(id).await;
        let _resumed = host.activate(boot, Sampling::Limited);
        copying.await.unwrap();
        assert_eq!(host.window(target).conversations(), expected);
        wait_for_idle_unload(&manager, id).await;
    }
    manager.shutdown().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn idle_unload_keeps_mail_during_exit_and_rearms_after_resume() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let id = SessionId::now_v7();
    let delay = Duration::from_millis(25);
    let Err(ManagerError::UnknownSession(unknown)) =
        manager.set_idle_timeout(id, Some(delay)).await
    else {
        panic!("空闲策略不能创建登记")
    };
    assert_eq!(unknown, id);
    let (tx, mut commits) = mpsc::channel(1);
    let (mut request, mut events) = host.create(id, Sampling::Limited);
    request.runtime.hooks = Box::new(SaveUsage {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        commits: tx,
    });
    let observer = request.runtime.events.clone();
    let old = manager.create(request).await.unwrap();
    let first = question(FIRST);
    let first_id = first.prompt.id;
    assert_eq!(
        router.send_prompt(id, first).await.unwrap(),
        Receipt::Queued
    );
    let (_, first_end) = finished(&mut events, WAIT).await;
    let mut changes = manager.subscribe();
    // 真实观测端暂时没有容量。旧实例须等淘汰事件交付，不能触发会话结束 Hook。
    let slots = observer.try_reserve_many(observer.max_capacity()).unwrap();
    manager.set_idle_timeout(id, Some(delay)).await.unwrap();
    let SessionState::Unloading = state(&mut changes, id).await else {
        panic!("淘汰通知尚未交付，必须保留旧实例的占位")
    };
    assert!(commits.is_empty());
    assert!(old.input.is_closed() && old.control.is_closed());
    assert!(manager.get_online(id).await.unwrap().is_none());

    // 发件方只持有同一个路由器，不参与新实例的装配。
    let second = question(SECOND);
    let second_id = second.prompt.id;
    let mut mail = Box::pin(router.send_prompt(id, second));
    assert!(poll!(&mut mail).is_pending());
    let (ManagerError::UnknownSession(_), _) = returned(
        router
            .send_prompt(SessionId::now_v7(), question(SECOND))
            .await
            .unwrap_err(),
    ) else {
        panic!("管理器未继续处理唤醒队列")
    };
    assert_eq!(manager.get(id).await.unwrap().unwrap().pending, 1);
    assert!(host.activations.is_empty());
    drop(slots);
    let Some(Event::SessionEvicted(SessionEvictReason::IdleTimeout)) =
        timeout(WAIT, events.recv()).await.unwrap()
    else {
        panic!("缺少旧实例的空闲淘汰通知")
    };
    let boot = host.activation(id).await;
    assert!(commits.recv().await.is_none());
    assert_eq!(boot.record.next_turn, TurnIndex::new(1));
    assert_eq!(boot.record.total_usage, first_end.total_usage);
    let mut resumed = host.activate(boot, Sampling::Limited);
    assert_eq!(timeout(WAIT, mail).await.unwrap().unwrap(), Receipt::Queued);
    let (log, end) = finished(&mut resumed, WAIT).await;
    let Some(Event::SessionResumed(start)) = log.first() else {
        panic!("第二封信没有从上次的提交恢复")
    };
    assert_eq!(start.next_turn, TurnIndex::new(1));
    assert_eq!(start.total_usage, first_end.total_usage);
    let SessionState::Starting = state(&mut changes, id).await else {
        panic!("待投输入没有触发恢复")
    };
    let SessionState::Draining = state(&mut changes, id).await else {
        panic!("恢复时没有先交接输入")
    };
    let SessionState::Online = state(&mut changes, id).await else {
        panic!("恢复完成后未上线")
    };
    let SessionState::Unloading = state(&mut changes, id).await else {
        panic!("后续实例没有继承空闲策略")
    };
    let SessionState::Dormant = state(&mut changes, id).await else {
        panic!("没有待投时应保留休眠登记")
    };
    let info = manager.get(id).await.unwrap().unwrap();
    assert_eq!(info.record.next_turn, TurnIndex::new(2));
    assert_eq!(info.record.total_usage, end.total_usage);
    let saved = host.window(id);
    let [ConversationItem::User(a), ConversationItem::User(b)] = saved.conversations() else {
        panic!("两封信必须各写入一次")
    };
    assert_eq!((a.prompt.id, b.prompt.id), (first_id, second_id));
    manager.set_idle_timeout(id, None).await.unwrap();
    assert!(manager.get_online(id).await.unwrap().is_none());
    assert!(manager.shutdown().await.unwrap().is_empty());
    host.stop().await;
}

#[tokio::test]
async fn queries_never_wake_sessions_and_slow_observers_can_resync() {
    let mut sizes = limits();
    sizes.commands = capacity(2);
    let (mut host, manager) = Host::start(sizes);
    let id = SessionId::now_v7();
    let mut events = manager.subscribe();
    let mut slow = manager.subscribe();
    assert!(manager.get(id).await.unwrap().is_none());
    assert!(manager.get_online(id).await.unwrap().is_none());
    let (request, _events) = host.create(id, Sampling::Limited);
    let old = manager.create(request).await.unwrap();
    let SessionState::Starting = state(&mut events, id).await else {
        panic!("未通知新建占位")
    };
    let SessionState::Online = state(&mut events, id).await else {
        panic!("未通知上线")
    };
    let addr = manager.get_online(id).await.unwrap().unwrap();
    assert!(addr.control.same_channel(&old.control));
    manager.unload(id).await.unwrap();
    let SessionState::Unloading = state(&mut events, id).await else {
        panic!("未通知卸载")
    };
    let SessionState::Dormant = state(&mut events, id).await else {
        panic!("未通知休眠")
    };
    let Err(RecvError::Lagged(2)) = slow.recv().await else {
        panic!("积压的订阅者没有收到丢失数量")
    };
    let info = manager.get(id).await.unwrap().unwrap();
    let SessionState::Dormant = info.state else {
        panic!("单条查询没有返回休眠登记")
    };
    assert!(Arc::ptr_eq(
        &info.record,
        &manager.list().await.unwrap().pop().unwrap().record
    ));
    assert!(manager.get_online(id).await.unwrap().is_none());
    assert!(host.activations.is_empty());

    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    let boot = host.activation(id).await;
    let SessionState::Starting = state(&mut events, id).await else {
        panic!("未通知恢复开始")
    };
    assert!(
        timeout(WAIT, manager.get_online(id))
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    let _resumed = host.activate(boot, Sampling::Limited);
    let current = opening.await.unwrap();
    assert!(!current.input.same_channel(&old.input));
    assert!(
        manager
            .get_online(id)
            .await
            .unwrap()
            .unwrap()
            .input
            .same_channel(&current.input)
    );
    let SessionState::Online = state(&mut events, id).await else {
        panic!("未通知新实例发布")
    };
    manager.close(id).await.unwrap();
    let SessionState::Closing = state(&mut events, id).await else {
        panic!("未通知关闭")
    };
    let LifecycleEvent::Removed(removed) = change(&mut events).await else {
        panic!("退出后没有撤销登记")
    };
    assert_eq!(removed, id);
    assert!(manager.get(id).await.unwrap().is_none());
    let ShutdownOutcome::Complete(report) = manager.shutdown_bounded(WAIT).await.unwrap() else {
        panic!("没有待收尾的关停不应超时")
    };
    assert!(report.is_empty());
    assert_eq!(events.recv().await.unwrap_err(), RecvError::Closed);
    host.stop().await;
}

#[tokio::test]
async fn failed_create_releases_identity_and_failed_resume_keeps_it() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    let record = dormant(&host, &manager, id).await;
    manager.close(id).await.unwrap();
    let mut events = manager.subscribe();
    // 关闭保留文件，再次独占创建会得到真实的存储冲突。
    let (request, _events) = host.create(id, Sampling::Limited);
    let Err(ManagerError::StartFailed(cause)) = manager.create(request).await else {
        panic!("重复创建应失败")
    };
    let SessionState::Starting = state(&mut events, id).await else {
        panic!("未占用创建身份")
    };
    let LifecycleEvent::OperationFailed(target, ManagerError::StartFailed(error)) =
        change(&mut events).await
    else {
        panic!("未通知创建失败")
    };
    assert_eq!(target, id);
    assert!(Arc::ptr_eq(&cause, &error));
    let LifecycleEvent::Removed(target) = change(&mut events).await else {
        panic!("创建失败仍有占位")
    };
    assert_eq!(target, id);
    manager.register(Arc::clone(&record)).await.unwrap();
    let SessionState::Dormant = state(&mut events, id).await else {
        panic!("未通知重新登记")
    };
    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    drop(host.activation(id).await);
    let Err(ManagerError::PrepareFailed(cause)) = opening.await else {
        panic!("宿主放弃装配后不应启动")
    };
    let SessionState::Starting = state(&mut events, id).await else {
        panic!("未通知装配开始")
    };
    let LifecycleEvent::OperationFailed(target, ManagerError::PrepareFailed(error)) =
        change(&mut events).await
    else {
        panic!("未通知恢复失败")
    };
    assert_eq!(target, id);
    assert!(Arc::ptr_eq(&cause, &error));
    let SessionState::Dormant = state(&mut events, id).await else {
        panic!("恢复失败未回到休眠")
    };
    assert!(Arc::ptr_eq(
        &record,
        &manager.get(id).await.unwrap().unwrap().record
    ));
    assert!(manager.shutdown().await.unwrap().is_empty());
    host.stop().await;
}

fn branch(host: &Host, source: SessionId, target: SessionId) -> ForkSession {
    let start = ResumeOptions::new(target);
    ForkSession {
        source,
        request: ForkRequest {
            child_id: target,
            target: host.path(target),
            range: ForkRange::Full,
        },
        next_turn: start.next_turn,
        total_usage: start.total_usage,
    }
}

#[tokio::test]
async fn fork_checks_conflicts_before_activating_source_and_restores_the_saved_branch() {
    let (mut host, manager) = Host::start(limits());
    let source = SessionId::now_v7();
    let target = SessionId::now_v7();
    let (request, mut events) = host.create(source, Sampling::Limited);
    manager.create(request).await.unwrap();
    manager
        .router()
        .send_prompt(source, question(FIRST))
        .await
        .unwrap();
    finished(&mut events, WAIT).await;
    let exit = manager.unload(source).await.unwrap();
    let saved = host.window(source);
    assert!(!saved.is_empty());

    let mut conflict = branch(&host, source, target);
    conflict.request.target = host.path(source);
    let Err(ManagerError::PathInUse(owner, path)) =
        timeout(WAIT, manager.fork(conflict)).await.unwrap()
    else {
        panic!("未拒绝目标路径冲突")
    };
    assert_eq!((owner, path), (source, host.path(source)));
    let Err(ManagerError::AlreadyRegistered(owner)) =
        manager.fork(branch(&host, source, source)).await
    else {
        panic!("不能覆盖源会话")
    };
    assert_eq!(owner, source);
    assert!(host.activations.is_empty());

    let mut fork = branch(&host, source, target);
    fork.next_turn = exit.next_turn;
    fork.total_usage = exit.total_usage;
    let mut copying = Box::pin(manager.fork(fork));
    assert!(poll!(&mut copying).is_pending());
    let boot = host.activation(source).await;
    let SessionState::Forking = manager.get(target).await.unwrap().unwrap().state else {
        panic!("等待源会话时尚未占用目标")
    };
    assert!(!host.path(target).as_path().exists());
    let mut source_events = host.activate(boot, Sampling::Limited);
    let record = timeout(WAIT, copying).await.unwrap().unwrap();
    assert_eq!(record.origin, SessionOrigin::Forked(source));
    assert_eq!(record.context_path, host.path(target));
    assert_eq!(host.window(target), saved);
    assert_eq!(host.window(source), saved);
    let Some(Event::SessionResumed(_)) = source_events.recv().await else {
        panic!("源会话未恢复")
    };
    let Some(Event::SessionForked(id)) = source_events.recv().await else {
        panic!("源会话缺少分支事件")
    };
    assert_eq!(id, target);
    let info = manager.get(target).await.unwrap().unwrap();
    let SessionState::Dormant = info.state else {
        panic!("分支完成时提前启动了目标")
    };
    assert!(Arc::ptr_eq(&record, &info.record));
    assert!(host.activations.is_empty());
    let mut opening = Box::pin(manager.resume(target));
    assert!(poll!(&mut opening).is_pending());
    let boot = host.activation(target).await;
    assert_eq!(&boot.record, record.as_ref());
    let mut target_events = host.activate(boot, Sampling::Limited);
    opening.await.unwrap();
    let Some(Event::SessionResumed(resumed)) = target_events.recv().await else {
        panic!("分支首次打开没有恢复")
    };
    assert_eq!(resumed.origin, SessionOrigin::Forked(source));
    assert_eq!(
        (resumed.next_turn, resumed.total_usage),
        (exit.next_turn, exit.total_usage)
    );
    assert_eq!(manager.shutdown().await.unwrap().len(), 2);
    host.stop().await;
}

#[tokio::test]
async fn fork_failure_returns_the_original_error_and_frees_both_reservations() {
    let (host, manager) = Host::start(limits());
    let source = SessionId::now_v7();
    let target = SessionId::now_v7();
    let existing = dormant(&host, &manager, target).await;
    manager.close(target).await.unwrap();
    let original = fs::read(existing.context_path.as_path()).unwrap();
    let (create, _events) = host.create(source, Sampling::Limited);
    manager.create(create).await.unwrap();
    let mut events = manager.subscribe();
    let Err(ManagerError::ForkFailed(error)) = manager.fork(branch(&host, source, target)).await
    else {
        panic!("目标窗口已存在，应返回创建错误")
    };
    let MailError::Storage(StorageError::AlreadyExists(path)) = error.as_ref() else {
        panic!("丢失源会话的存储错误")
    };
    assert_eq!(path, &existing.context_path);
    assert_eq!(fs::read(path.as_path()).unwrap(), original);
    let SessionState::Forking = state(&mut events, target).await else {
        panic!("未通知分支占位")
    };
    let LifecycleEvent::OperationFailed(id, ManagerError::ForkFailed(cause)) =
        change(&mut events).await
    else {
        panic!("未通知分支复制失败")
    };
    assert_eq!(id, target);
    assert!(Arc::ptr_eq(&cause, &error));
    let LifecycleEvent::Removed(id) = change(&mut events).await else {
        panic!("未撤销失败的分支占位")
    };
    assert_eq!(id, target);
    assert!(manager.get(target).await.unwrap().is_none());
    manager.register(existing).await.unwrap();
    assert!(
        manager
            .shutdown()
            .await
            .unwrap()
            .get(&source)
            .unwrap()
            .is_ok()
    );
    host.stop().await;
}

#[tokio::test]
async fn cancelling_the_fork_waiter_does_not_drop_the_branch_or_its_queued_input() {
    let (mut host, manager) = Host::start(limits());
    let source = SessionId::now_v7();
    let target = SessionId::now_v7();
    let (mut create, _events) = host.create(source, Sampling::Limited);
    create.config.control_capacity = capacity(1);
    let addr = manager.create(create).await.unwrap();
    let occupied = addr.control.reserve().await.unwrap();
    let mut copying = Box::pin(manager.fork(branch(&host, source, target)));
    assert!(poll!(&mut copying).is_pending());
    let info = timeout(WAIT, manager.get(target))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let SessionState::Forking = info.state else {
        panic!("复制前没有占用目标")
    };
    drop(copying);
    let mut conflict = info.record.as_ref().clone();
    conflict.session_id = SessionId::now_v7();
    let Err(ManagerError::PathInUse(id, _)) = manager.register(conflict).await else {
        panic!("发起方离开后提前释放了路径")
    };
    assert_eq!(id, target);
    let router = manager.router();
    let input = question(FIRST);
    let prompt = input.prompt.clone();
    let mut mail = Box::pin(router.send_prompt(target, input));
    assert!(poll!(&mut mail).is_pending());
    // 同一唤醒通道按序受理。第二封不同目标的退信确认首封已进入待投队列。
    let other = SessionId::now_v7();
    let (ManagerError::UnknownSession(unknown), _) = returned(
        router
            .send_prompt(other, question(SECOND))
            .await
            .unwrap_err(),
    ) else {
        panic!("复制期间其他目标不能正常处理")
    };
    assert_eq!(unknown, other);
    assert_eq!(manager.get(target).await.unwrap().unwrap().pending, 1);
    assert!(manager.get_online(target).await.unwrap().is_none());
    assert!(host.activations.is_empty());
    let mut changes = manager.subscribe();
    drop(occupied);
    let boot = host.activation(target).await;
    assert_eq!(boot.record.origin, SessionOrigin::Forked(source));
    assert!(host.window(target).is_empty());
    let mut events = host.activate(boot, Sampling::Limited);
    assert_eq!(mail.await.unwrap(), Receipt::Queued);
    let SessionState::Starting = state(&mut changes, target).await else {
        panic!("复制完成后没有按请求启动分支")
    };
    let SessionState::Draining = state(&mut changes, target).await else {
        panic!("缺少首封输入的交接通知")
    };
    let SessionState::Online = state(&mut changes, target).await else {
        panic!("交接完成后分支没有上线")
    };
    finished(&mut events, WAIT).await;
    let saved = host.window(target);
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("复制期间的输入没有交给分支")
    };
    assert_eq!(item.prompt, prompt);
    assert!(host.window(source).is_empty());
    assert!(
        manager
            .shutdown()
            .await
            .unwrap()
            .values()
            .all(Result::is_ok)
    );
    host.stop().await;
}

#[tokio::test]
async fn close_keeps_the_fork_reserved_until_the_source_replies() {
    let (mut host, manager) = Host::start(limits());
    let source = SessionId::now_v7();
    let target = SessionId::now_v7();
    dormant(&host, &manager, source).await;
    let mut copying = Box::pin(manager.fork(branch(&host, source, target)));
    assert!(poll!(&mut copying).is_pending());
    let boot = host.activation(source).await;
    let mut closing = Box::pin(manager.close(target));
    assert!(poll!(&mut closing).is_pending());
    let info = manager.get(target).await.unwrap().unwrap();
    let SessionState::Closing = info.state else {
        panic!("分支回执尚未到达就撤销了占位")
    };
    let Err(ManagerError::AlreadyRegistered(id)) = manager.register(Arc::clone(&info.record)).await
    else {
        panic!("关闭中的分支可以重复登记")
    };
    assert_eq!(id, target);
    let _events = host.activate(boot, Sampling::Limited);
    let record = timeout(WAIT, copying).await.unwrap().unwrap();
    assert!(timeout(WAIT, closing).await.unwrap().unwrap().is_none());
    assert!(manager.get(target).await.unwrap().is_none());
    assert_eq!(host.window(source), host.window(target));
    manager.register(record).await.unwrap();
    assert_eq!(manager.shutdown().await.unwrap().len(), 1);
    host.stop().await;
}

#[tokio::test]
async fn bounded_shutdown_keeps_confirmed_results_and_reaps_late_start_and_exit() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let starting = SessionId::now_v7();
    let exiting = SessionId::now_v7();
    let fast = SessionId::now_v7();
    let failed = SessionId::now_v7();
    dormant(&host, &manager, starting).await;
    let (create, _fast_events) = host.create(fast, Sampling::Limited);
    manager.create(create).await.unwrap();
    let (mut slow, _slow_events) = host.create(exiting, Sampling::Limited);
    let (tx, mut commits) = mpsc::channel(1);
    slow.runtime.hooks = Box::new(SaveUsage {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        commits: tx,
    });
    let old = manager.create(slow).await.unwrap();
    let (create, mut observer) = host.create(failed, Sampling::Limited);
    manager.create(create).await.unwrap();
    let Some(Event::SessionInitialized(_)) = observer.recv().await else {
        panic!("缺少初始化事件")
    };
    let mut changes = manager.subscribe();
    drop(observer);
    let SessionState::Unloading = state(&mut changes, failed).await else {
        panic!("未报告自然退出")
    };
    let SessionState::Failed(ManagerError::ExitFailed(cause)) = state(&mut changes, failed).await
    else {
        panic!("未报告观测端关闭造成的故障")
    };
    assert!(manager.get_online(failed).await.unwrap().is_none());
    let mut mail = Box::pin(router.send_prompt(starting, question(FIRST)));
    assert!(poll!(&mut mail).is_pending());
    let boot = host.activation(starting).await;
    let outcome = timeout(WAIT, manager.shutdown_bounded(Duration::from_millis(200)))
        .await
        .unwrap()
        .unwrap();
    let ShutdownOutcome::TimedOut(progress) = outcome else {
        panic!("装配和结束 Hook 都未返回，不应报告已全部退出")
    };
    assert_eq!(progress.completed.len(), 2);
    assert!(progress.completed.get(&fast).unwrap().is_ok());
    let Err(ManagerError::ExitFailed(error)) = progress.completed.get(&failed).unwrap() else {
        panic!("限时报告中丢失原有故障")
    };
    assert!(Arc::ptr_eq(error, &cause));
    assert_eq!(progress.pending.len(), 2);
    assert_eq!(
        progress.pending.get(&starting),
        Some(&ShutdownPhase::Starting)
    );
    assert_eq!(
        progress.pending.get(&exiting),
        Some(&ShutdownPhase::Exiting)
    );
    assert!(old.input.is_closed());
    let (ManagerError::ShuttingDown, _) = returned(mail.await.unwrap_err()) else {
        panic!("没有退回未交接的输入")
    };
    let (ManagerError::ShuttingDown, _) = returned(
        router
            .send_prompt(fast, question(SECOND))
            .await
            .unwrap_err(),
    ) else {
        panic!("关停超时后路由器仍接收输入")
    };
    let (id, _, commit) = timeout(WAIT, commits.recv()).await.unwrap().unwrap();
    assert_eq!(id, exiting);
    commit.send(()).unwrap();
    let _late_events = host.activate(boot, Sampling::Limited);
    let report = timeout(WAIT, progress.wait()).await.unwrap().unwrap();
    assert_eq!(report.len(), 4);
    for id in [starting, exiting, fast] {
        assert_eq!(report.get(&id).unwrap().as_ref().unwrap().session_id, id);
    }
    let Err(ManagerError::ExitFailed(error)) = report.get(&failed).unwrap() else {
        panic!("最终报告中丢失原有故障")
    };
    assert!(Arc::ptr_eq(error, &cause));
    assert!(host.window(starting).is_empty());
    host.stop().await;
}

#[tokio::test]
async fn dropping_the_timeout_report_still_closes_a_late_instance() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    dormant(&host, &manager, id).await;
    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    let boot = host.activation(id).await;
    drop(opening);

    // 宿主已发起单个关闭，随后退出应用。全局关停应接管同一次回收。
    let mut changes = manager.subscribe();
    let mut closing = Box::pin(manager.close(id));
    assert!(poll!(&mut closing).is_pending());
    let SessionState::Closing = state(&mut changes, id).await else {
        panic!("启动中的关闭未被受理")
    };
    drop(closing);
    let ShutdownOutcome::TimedOut(progress) =
        timeout(WAIT, manager.shutdown_bounded(Duration::ZERO))
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("尚未交出装配资源就已报告退出")
    };
    assert_eq!(progress.pending.get(&id), Some(&ShutdownPhase::Starting));
    drop(progress);
    let mut events = host.activate(boot, Sampling::Limited);
    let LifecycleEvent::Removed(removed) = change(&mut changes).await else {
        panic!("迟到实例被重新发布或重复关闭")
    };
    assert_eq!(removed, id);
    assert_eq!(
        timeout(WAIT, changes.recv()).await.unwrap().unwrap_err(),
        RecvError::Closed
    );
    let Some(Event::SessionResumed(resumed)) = events.recv().await else {
        panic!("迟到实例未启动")
    };
    assert_eq!(resumed.session.session_id, id);
    let Some(Event::SessionClosed(_)) = events.recv().await else {
        panic!("放弃等待后迟到实例没有完成退出")
    };
    assert!(events.recv().await.is_none());
    host.stop().await;
}
