//! 只通过管理器、路由器、真实 Session 邮箱和宿主事件检查状态与落盘结果。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[expect(
    clippy::print_stdout,
    reason = "按操作输出公开接口的对象大小和分配统计"
)]
mod allocations;
mod control;
mod host;
mod subagent;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::QueuedPrompt;
use aelita_events::{
    Event, LoopOutcome, PromptAction, PromptRejection, SessionOrigin, TurnFailure,
};
use aelita_hooks::{BoxFuture, Hook, SessionEndParams};
use aelita_sampler::CanonicalErrorKind;
use aelita_session::{
    ForkRange, ForkRequest, MailError, Receipt, ResumeOptions, SessionCommand, SessionError,
    StorageError,
};
use aelita_session_manager::{
    ManagerError, PreparedSession, SendFailure, SendPromptError, SessionManager, SessionRecord,
    SessionState,
};
use aelita_types::context::{Context, ConversationItem};
use aelita_types::id::{HookName, PromptId, SessionId, TurnIndex};
use aelita_types::protocol::Usage;
use futures::poll;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use host::{FIRST, Host, SECOND, Sampling, WAIT, capacity, finished, limits, question};

fn returned(error: SendPromptError) -> (ManagerError, QueuedPrompt) {
    let SendFailure::Undelivered(reason, input) = error.reason else {
        panic!("明确未交付时应退还输入")
    };
    assert_eq!(error.prompt_id, input.prompt.id);
    (reason, *input)
}

async fn dormant(host: &Host, manager: &SessionManager<()>, id: SessionId) -> Arc<SessionRecord> {
    let (request, _events) = host.create(id, Sampling::Limited);
    let old = manager.create(request).await.unwrap();
    manager.unload(id).await.unwrap();
    assert!(old.input.is_closed() && old.control.is_closed());
    let info = manager
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|info| info.record.session_id == id)
        .unwrap();
    let SessionState::Dormant = info.state else {
        panic!("卸载后登记应保留")
    };
    info.record
}

#[tokio::test]
async fn online_mailboxes_have_independent_backpressure_and_keep_prompt_identity() {
    let (host, manager) = Host::start(limits());
    let router = manager.router();
    let a = SessionId::now_v7();
    let b = SessionId::now_v7();
    let (first, mut events_a) = host.create(a, Sampling::Limited);
    let (second, mut events_b) = host.create(b, Sampling::Limited);
    let addr = manager.create(first).await.unwrap();
    let peer = manager.create(second).await.unwrap();
    assert!(
        manager
            .resume(a)
            .await
            .unwrap()
            .input
            .same_channel(&addr.input)
    );
    let (duplicate, _events) = host.create(a, Sampling::Limited);
    let Err(ManagerError::AlreadyRegistered(id)) = manager.create(duplicate).await else {
        panic!("重复创建覆盖了原始邮箱")
    };
    assert_eq!(id, a);
    let (mut conflict, _events) = host.create(SessionId::now_v7(), Sampling::Limited);
    conflict.config.context_path = host.path(b);
    let Err(ManagerError::PathInUse(id, path)) = manager.create(conflict).await else {
        panic!("不同 ID 不应共享工作窗口")
    };
    assert_eq!((id, path), (b, host.path(b)));

    // A 的唯一输入槽位被已有发件人预约，B 仍可接收并执行输入。
    let occupied = addr.input.reserve().await.unwrap();
    let mut blocked = Box::pin(router.send_prompt(a, question(FIRST)));
    assert!(poll!(&mut blocked).is_pending());
    let input = question(SECOND);
    let expected = input.prompt.clone();
    assert_eq!(
        timeout(WAIT, router.send_prompt(b, input))
            .await
            .unwrap()
            .unwrap(),
        Receipt::Queued
    );
    let (history, end) = finished(&mut events_b, WAIT).await;
    assert!(history.iter().any(|event| {
        let Event::AgentLoopStarted(start) = event else {
            return false;
        };
        start.trigger_prompt_id == Some(expected.id)
    }));
    let LoopOutcome::Failed(failure) = end.outcome else {
        panic!("未触发真实请求大小限制")
    };
    let TurnFailure::Model(error) = failure.as_ref() else {
        panic!("缺少采样器错误")
    };
    assert_eq!(error.kind, CanonicalErrorKind::ContextLength);
    let saved = host.window(b);
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("B 的窗口缺少输入")
    };
    assert_eq!(item.prompt, expected);
    assert!(host.window(a).is_empty());
    drop(occupied);
    assert_eq!(
        timeout(WAIT, blocked).await.unwrap().unwrap(),
        Receipt::Queued
    );
    finished(&mut events_a, WAIT).await;
    let report = manager.shutdown().await.unwrap();
    assert_eq!(report.len(), 2);
    assert!(report.values().all(Result::is_ok));
    assert!(addr.input.is_closed() && peer.input.is_closed());
    let (ManagerError::ShuttingDown, _) =
        returned(router.send_prompt(a, question(FIRST)).await.unwrap_err())
    else {
        panic!("宿主关停后路由器仍可唤醒")
    };
    host.stop().await;
}

#[tokio::test]
async fn simultaneous_wake_and_resume_use_one_actor_and_return_excess_input() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let id = SessionId::now_v7();
    let record = dormant(&host, &manager, id).await;
    let first = question(FIRST);
    let first_id = first.prompt.id;
    let second = question(SECOND);
    let second_id = second.prompt.id;
    let mut one = Box::pin(router.send_prompt(id, first));
    assert!(poll!(&mut one).is_pending());
    let boot = host.activation(id).await;
    assert_eq!(&boot.record, record.as_ref());

    let mut two = Box::pin(router.send_prompt(id, second));
    assert!(poll!(&mut two).is_pending());
    let mut opening = Box::pin(manager.resume(id));
    assert!(poll!(&mut opening).is_pending());
    let overflow = question(FIRST);
    let expected = overflow.prompt.clone();
    let error = timeout(WAIT, router.send_prompt(id, overflow))
        .await
        .unwrap()
        .unwrap_err();
    let (ManagerError::WakeQueueFull, input) = returned(error) else {
        panic!("待投上限没有生效")
    };
    assert_eq!(input.prompt, expected);
    let info = manager.list().await.unwrap().pop().unwrap();
    let SessionState::Starting = info.state else {
        panic!("装配完成前过早上线")
    };
    assert_eq!(info.pending, 2);

    let mut events = host.activate(boot, Sampling::Limited);
    let (p1, p2, opened) = timeout(WAIT, async { tokio::join!(one, two, opening) })
        .await
        .unwrap();
    assert_eq!(p1.unwrap(), Receipt::Queued);
    assert_eq!(p2.unwrap(), Receipt::Queued);
    let addr = opened.unwrap();
    assert!(
        manager
            .resume(id)
            .await
            .unwrap()
            .input
            .same_channel(&addr.input)
    );
    let Some(Event::SessionResumed(resumed)) = events.recv().await else {
        panic!("缺少恢复事件")
    };
    assert_eq!(resumed.session.session_id, id);
    // 同一次运行可以归约两条输入，也可以在下一次运行归约第二条。
    let mut applied = Vec::new();
    timeout(WAIT, async {
        while applied.len() < 2 {
            let event = events.recv().await.unwrap();
            let Event::PromptQueueChanged(change) = event else {
                continue;
            };
            applied.push(change.prompt_id);
        }
    })
    .await
    .unwrap();
    assert_eq!(applied, [first_id, second_id]);
    let info = manager.list().await.unwrap().pop().unwrap();
    let SessionState::Online = info.state else {
        panic!("交接完成后没有发布地址")
    };
    assert_eq!(info.pending, 0);
    manager.close(id).await.unwrap();
    assert!(manager.list().await.unwrap().is_empty());
    let (ManagerError::UnknownSession(target), _) =
        returned(router.send_prompt(id, input).await.unwrap_err())
    else {
        panic!("已关闭会话被重新创建")
    };
    assert_eq!(target, id);
    assert!(host.path(id).as_path().is_file());
    assert!(manager.shutdown().await.unwrap().is_empty());
    host.stop().await;
}

#[tokio::test]
async fn missing_window_returns_the_original_mail_and_recovery_can_be_retried() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    let record = dormant(&host, &manager, id).await;
    let path = record.context_path.as_path();
    let backup = path.with_extension("bak");
    fs::rename(path, &backup).unwrap();
    let router = manager.router();
    let original = question(FIRST);
    let expected = original.prompt.clone();
    let mut pending = Box::pin(router.send_prompt(id, original));
    assert!(poll!(&mut pending).is_pending());
    let boot = host.activation(id).await;
    let mut resume = Box::pin(manager.resume(id));
    assert!(poll!(&mut resume).is_pending());
    // 同一管理通道中的卸载请求排在打开请求之后，确认两者都已看到启动中的实例。
    let Err(ManagerError::CannotUnload(target)) = manager.unload(id).await else {
        panic!("允许卸载尚未启动的会话")
    };
    assert_eq!(target, id);
    let _failed_events = host.activate(boot, Sampling::Limited);
    let (ManagerError::StartFailed(error), input) = returned(pending.await.unwrap_err()) else {
        panic!("读取错误未返回给原发件方")
    };
    let SessionError::Storage(StorageError::Io(failed_path, _)) = error.as_ref() else {
        panic!("未保留原始文件错误")
    };
    let Err(ManagerError::StartFailed(cause)) = timeout(WAIT, resume).await.unwrap() else {
        panic!("打开请求未收到同一次启动的错误")
    };
    assert!(Arc::ptr_eq(&error, &cause));
    assert_eq!(failed_path, &record.context_path);
    assert_eq!(input.prompt, expected);
    assert!(!path.exists());
    fs::rename(backup, path).unwrap();

    let mut retry = Box::pin(router.send_prompt(id, input));
    assert!(poll!(&mut retry).is_pending());
    let boot = host.activation(id).await;
    let mut events = host.activate(boot, Sampling::Limited);
    assert_eq!(retry.await.unwrap(), Receipt::Queued);
    finished(&mut events, WAIT).await;
    let saved = host.window(id);
    let [ConversationItem::User(item)] = saved.conversations() else {
        panic!("恢复后的窗口不完整")
    };
    assert_eq!(item.prompt, expected);
    manager
        .shutdown()
        .await
        .unwrap()
        .get(&id)
        .unwrap()
        .as_ref()
        .unwrap();
    host.stop().await;
}

#[tokio::test]
async fn restore_rejects_another_sessions_window_and_returns_the_unmodified_prompt() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let target = SessionId::now_v7();
    let other = SessionId::now_v7();
    let original = dormant(&host, &manager, target).await;
    let (create, mut events) = host.create(other, Sampling::Limited);
    manager.create(create).await.unwrap();
    assert_eq!(
        router.send_prompt(other, question(SECOND)).await.unwrap(),
        Receipt::Queued
    );
    finished(&mut events, WAIT).await;
    manager.unload(other).await.unwrap();
    let saved = host.window(other);
    assert!(!saved.is_empty());

    // 装配端误用了另一会话的合法配置，目标身份仍应由登记记录决定。
    let input = question(FIRST);
    let expected = input.prompt.clone();
    let mut post = Box::pin(router.send_prompt(target, input));
    assert!(poll!(&mut post).is_pending());
    let boot = host.activation(target).await;
    let (wrong, _events) = host.create(other, Sampling::Limited);
    let prepared = PreparedSession {
        config: wrong.config,
        runtime: wrong.runtime,
        answers: Vec::new(),
    };
    assert!(boot.resources.send(prepared).is_ok());
    let (ManagerError::PathMismatch(registered, supplied), input) =
        returned(timeout(WAIT, post).await.unwrap().unwrap_err())
    else {
        panic!("未拒绝与登记身份不符的窗口")
    };
    assert_eq!(registered, original.context_path);
    assert_eq!(supplied, host.path(other));
    assert_eq!(input.prompt, expected);
    assert!(host.window(target).is_empty());
    assert_eq!(host.window(other), saved);

    let mut retry = Box::pin(router.send_prompt(target, input));
    assert!(poll!(&mut retry).is_pending());
    let correct = host.activation(target).await;
    assert_eq!(&correct.record, original.as_ref());
    let mut events = host.activate(correct, Sampling::Limited);
    assert_eq!(
        timeout(WAIT, retry).await.unwrap().unwrap(),
        Receipt::Queued
    );
    finished(&mut events, WAIT).await;
    let window = host.window(target);
    let [ConversationItem::User(item)] = window.conversations() else {
        panic!("重投未写入原会话窗口")
    };
    assert_eq!(item.prompt, expected);
    assert_eq!(host.window(other), saved);
    assert!(
        manager
            .shutdown()
            .await
            .unwrap()
            .get(&target)
            .unwrap()
            .is_ok()
    );
    host.stop().await;
}

#[tokio::test]
async fn shutdown_rejects_unsubmitted_mail_and_joins_late_activation() {
    let (mut host, manager) = Host::start(limits());
    let id = SessionId::now_v7();
    dormant(&host, &manager, id).await;
    let router = manager.router();
    let mut mail = Box::pin(router.send_prompt(id, question(FIRST)));
    assert!(poll!(&mut mail).is_pending());
    let boot = host.activation(id).await;
    let shutdown = tokio::spawn(manager.shutdown());
    let (ManagerError::ShuttingDown, _) = returned(timeout(WAIT, mail).await.unwrap().unwrap_err())
    else {
        panic!("关停没有退回尚未交付的输入")
    };
    assert!(!shutdown.is_finished());
    let _events = host.activate(boot, Sampling::Limited);
    let report = timeout(WAIT, shutdown).await.unwrap().unwrap().unwrap();
    let exit = report.get(&id).unwrap().as_ref().unwrap();
    assert_eq!(exit.session_id, id);
    assert_eq!(exit.next_turn, TurnIndex::new(0));
    assert!(host.window(id).is_empty());
    host.stop().await;
}

fn assert_duplicate_rejected(history: &[Event], prompt_id: PromptId) {
    assert!(history.iter().any(|event| {
        let Event::PromptRejected(item) = event else {
            return false;
        };
        let PromptRejection::Queue(change) = &item.reason else {
            return false;
        };
        item.prompt_id == prompt_id && change.action == PromptAction::Push
    }));
}

#[tokio::test]
async fn session_rejects_empty_edits_and_reports_duplicate_ids_after_acceptance() {
    let (host, manager) = Host::start(limits());
    let router = manager.router();
    let id = SessionId::now_v7();
    let (create, mut events) = host.create(id, Sampling::Limited);
    let addr = manager.create(create).await.unwrap();
    // 用户清空已有草稿，空输入应交给目标会话判断。
    let mut cleared = question(FIRST);
    let cleared_id = cleared.prompt.id;
    cleared.prompt.content.clear();
    let error = router.send_prompt(id, cleared).await.unwrap_err();
    assert_eq!((error.target, error.prompt_id), (id, cleared_id));
    let SendFailure::Rejected(MailError::EmptyContent) = error.reason else {
        panic!("未保留目标对空输入的拒绝原因")
    };
    assert!(host.window(id).is_empty());

    let first = question(SECOND);
    let prompt_id = first.prompt.id;
    let repeated = QueuedPrompt {
        prompt: first.prompt.clone(),
        follow_up: first.follow_up,
    };
    assert_eq!(
        router.send_prompt(id, first).await.unwrap(),
        Receipt::Queued
    );
    finished(&mut events, WAIT).await;
    let saved = host.window(id);
    assert_eq!(
        router.send_prompt(id, repeated).await.unwrap(),
        Receipt::Queued
    );
    let (history, _) = finished(&mut events, WAIT).await;
    assert_duplicate_rejected(&history, prompt_id);
    assert_eq!(host.window(id), saved);

    // 宿主放下管理入口后，仍在外部持有的邮箱和路由器都不能延长实例寿命。
    drop(manager);
    timeout(WAIT, addr.input.closed()).await.unwrap();
    let Some(Event::SessionClosed(_)) = timeout(WAIT, events.recv()).await.unwrap() else {
        panic!("宿主退出后未收到会话结束事件")
    };
    let (ManagerError::ShuttingDown, _) =
        returned(router.send_prompt(id, question(FIRST)).await.unwrap_err())
    else {
        panic!("宿主退出后仍接受唤醒请求")
    };
    host.stop().await;
}

#[tokio::test]
async fn one_slow_restore_does_not_block_others_and_close_holds_its_binding_until_exit() {
    let mut limits = limits();
    limits.pending_total = capacity(2);
    let (mut host, manager) = Host::start(limits);
    let router = manager.router();
    let slow = SessionId::now_v7();
    let fast = SessionId::now_v7();
    let record = dormant(&host, &manager, slow).await;
    dormant(&host, &manager, fast).await;

    let mut first = Box::pin(router.send_prompt(slow, question(FIRST)));
    assert!(poll!(&mut first).is_pending());
    let waiting = host.activation(slow).await;
    let mut second = Box::pin(router.send_prompt(fast, question(SECOND)));
    assert!(poll!(&mut second).is_pending());
    let ready = host.activation(fast).await;
    // 两个目标各占一个名额，任一目标单独都未达到单会话上限。
    let overflow = timeout(WAIT, router.send_prompt(fast, question(FIRST)))
        .await
        .unwrap()
        .unwrap_err();
    let (ManagerError::WakeQueueFull, _) = returned(overflow) else {
        panic!("没有限制所有目标的待投总量")
    };
    let mut events = host.activate(ready, Sampling::Limited);
    assert_eq!(
        timeout(WAIT, second).await.unwrap().unwrap(),
        Receipt::Queued
    );
    finished(&mut events, WAIT).await;
    assert!(!host.window(fast).is_empty());

    let mut closing = Box::pin(manager.close(slow));
    assert!(poll!(&mut closing).is_pending());
    let (ManagerError::Closing(id), _) = returned(timeout(WAIT, first).await.unwrap().unwrap_err())
    else {
        panic!("关闭过程中没有退回待投输入")
    };
    assert_eq!(id, slow);
    let Err(ManagerError::Closing(id)) = manager.resume(slow).await else {
        panic!("关闭过程又启动了同一会话")
    };
    assert_eq!(id, slow);
    let mut conflict = record.as_ref().clone();
    conflict.session_id = SessionId::now_v7();
    let Err(ManagerError::PathInUse(owner, _)) = manager.register(conflict).await else {
        panic!("旧实例结束前释放了路径")
    };
    assert_eq!(owner, slow);
    let _events = host.activate(waiting, Sampling::Limited);
    let exit = timeout(WAIT, closing).await.unwrap().unwrap().unwrap();
    assert_eq!(exit.session_id, slow);
    assert!(host.window(slow).is_empty());

    // 原文件尚在，尝试新建会由真实存储拒绝。失败后该 ID 与路径仍可一起登记。
    let (create, _events) = host.create(slow, Sampling::Limited);
    let Err(ManagerError::StartFailed(error)) = manager.create(create).await else {
        panic!("已有窗口被覆盖或旧占位未清理")
    };
    let SessionError::Storage(_) = error.as_ref() else {
        panic!("丢失了原始创建错误")
    };
    manager.register(record).await.unwrap();
    assert!(manager.close(slow).await.unwrap().is_none());
    let report = manager.shutdown().await.unwrap();
    assert_eq!(report.len(), 1);
    assert!(report.get(&fast).unwrap().is_ok());
    host.stop().await;
}

/// 结束 Hook 将用量交给宿主确认，期间同 ID 的新输入必须等候。
struct SaveUsage {
    name: HookName,
    commits: mpsc::Sender<(SessionId, Usage, oneshot::Sender<()>)>,
}

impl Hook for SaveUsage {
    fn name(&self) -> &HookName {
        &self.name
    }

    fn on_session_end<'a>(&'a mut self, params: SessionEndParams<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            self.commits
                .send((params.session_id, params.total_usage, tx))
                .await
                .unwrap();
            rx.await.unwrap();
        })
    }
}

#[tokio::test]
async fn mail_during_unload_waits_for_end_hook_and_survives_sender_cancellation() {
    let mut limits = limits();
    limits.pending_per_session = capacity(1);
    let (mut host, manager) = Host::start(limits);
    let router = manager.router();
    let id = SessionId::now_v7();
    let (tx, mut commits) = mpsc::channel(1);
    let (mut request, _events) = host.create(id, Sampling::Limited);
    request.runtime.hooks = Box::new(SaveUsage {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        commits: tx,
    });
    let old = manager.create(request).await.unwrap();
    // 发件方已取得旧地址，正等最后一个槽位。撤下地址后只能用原输入重新寻址一次。
    let occupied = old.input.reserve().await.unwrap();
    let input = question(FIRST);
    let expected = input.prompt.id;
    let mut mail = Box::pin(router.send_prompt(id, input));
    assert!(poll!(&mut mail).is_pending());
    let mut unloading = Box::pin(manager.unload(id));
    assert!(poll!(&mut unloading).is_pending());
    let (exiting, usage, commit) = timeout(WAIT, commits.recv()).await.unwrap().unwrap();
    assert_eq!(exiting, id);
    assert!(old.input.is_closed());
    drop(occupied);
    assert!(poll!(&mut mail).is_pending());
    let error = timeout(WAIT, router.send_prompt(id, question(SECOND)))
        .await
        .unwrap()
        .unwrap_err();
    let (ManagerError::WakeQueueFull, _) = returned(error) else {
        panic!("卸载期间未计入待投容量")
    };
    drop(mail);
    let info = manager.list().await.unwrap().pop().unwrap();
    let SessionState::Unloading = info.state else {
        panic!("结束 Hook 尚未完成却已重开")
    };
    assert_eq!(info.pending, 1);
    commit.send(()).unwrap();
    let exit = unloading.await.unwrap();
    assert_eq!(exit.total_usage, usage);
    let boot = host.activation(id).await;
    assert_eq!(boot.record.next_turn, exit.next_turn);
    let mut events = host.activate(boot, Sampling::Limited);
    let (history, _) = finished(&mut events, WAIT).await;
    assert!(history.iter().any(|event| {
        let Event::AgentLoopStarted(start) = event else {
            return false;
        };
        start.trigger_prompt_id == Some(expected)
    }));
    let current = manager.resume(id).await.unwrap();
    assert!(!current.input.same_channel(&old.input));
    assert!(manager.shutdown().await.unwrap().get(&id).unwrap().is_ok());
    host.stop().await;
}

#[tokio::test]
async fn observer_failure_preserves_exit_error_and_requires_a_confirmed_record() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let id = SessionId::now_v7();
    let (request, mut events) = host.create(id, Sampling::Limited);
    let addr = manager.create(request).await.unwrap();
    let Some(Event::SessionInitialized(_)) = events.recv().await else {
        panic!("缺少新建事件")
    };
    let known = manager.list().await.unwrap().pop().unwrap().record;
    drop(events);
    timeout(WAIT, addr.input.closed()).await.unwrap();
    let error = timeout(WAIT, router.send_prompt(id, question(FIRST)))
        .await
        .unwrap()
        .unwrap_err();
    let (ManagerError::ExitFailed(error), input) = returned(error) else {
        panic!("没有保留异常退出结果")
    };
    let SessionError::ObserverClosed = error.as_ref() else {
        panic!("观测端异常丢失")
    };
    let info = manager.list().await.unwrap().pop().unwrap();
    let SessionState::Failed(ManagerError::ExitFailed(cause)) = info.state else {
        panic!("故障退出后管理器仍认为会话在线")
    };
    assert!(Arc::ptr_eq(&error, &cause));
    manager.register(known).await.unwrap();
    let mut retry = Box::pin(router.send_prompt(id, input));
    assert!(poll!(&mut retry).is_pending());
    let boot = host.activation(id).await;
    let mut events = host.activate(boot, Sampling::Limited);
    assert_eq!(retry.await.unwrap(), Receipt::Queued);
    finished(&mut events, WAIT).await;
    assert!(manager.shutdown().await.unwrap().get(&id).unwrap().is_ok());
    host.stop().await;
}

#[tokio::test]
async fn registered_fork_wakes_on_first_prompt_and_can_route_back_to_the_parent() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let parent = SessionId::now_v7();
    let (create, mut parent_events) = host.create(parent, Sampling::Limited);
    let addr = manager.create(create).await.unwrap();
    let child_path = host.path(SessionId::now_v7());
    let request = ForkRequest::new(child_path.clone(), ForkRange::Full);
    let child = request.child_id;
    let (reply, receive) = oneshot::channel();
    assert!(
        addr.control
            .send(SessionCommand::Fork(request, reply))
            .await
            .is_ok()
    );
    let path = receive.await.unwrap().unwrap();
    assert_eq!(path, child_path);
    let options = ResumeOptions::new(child);
    manager
        .register(SessionRecord {
            session_id: child,
            context_path: path,
            origin: SessionOrigin::Forked(parent),
            next_turn: options.next_turn,
            total_usage: options.total_usage,
        })
        .await
        .unwrap();
    let request = question(FIRST);
    let request_id = request.prompt.id;
    let mut post = Box::pin(router.send_prompt(child, request));
    assert!(poll!(&mut post).is_pending());
    let boot = host.activation(child).await;
    let reverse = boot.router.clone();
    let mut events = host.activate(boot, Sampling::Limited);
    assert_eq!(post.await.unwrap(), Receipt::Queued);
    let Some(Event::SessionResumed(start)) = events.recv().await else {
        panic!("未恢复分支")
    };
    assert_eq!(start.origin, SessionOrigin::Forked(parent));
    finished(&mut events, WAIT).await;
    let fork: Context = serde_json::from_slice(&fs::read(child_path.as_path()).unwrap()).unwrap();
    let [ConversationItem::User(item)] = fork.conversations() else {
        panic!("分支输入未写入 Fork 指定的文件")
    };
    assert_eq!(item.prompt.id, request_id);
    assert!(host.window(parent).is_empty());
    let response = question(SECOND);
    let expected = response.prompt.id;
    assert_eq!(
        reverse.send_prompt(parent, response).await.unwrap(),
        Receipt::Queued
    );
    let (history, _) = finished(&mut parent_events, WAIT).await;
    assert!(history.iter().any(|event| {
        let Event::AgentLoopStarted(start) = event else {
            return false;
        };
        start.trigger_prompt_id == Some(expected)
    }));
    let report = manager.shutdown().await.unwrap();
    assert_eq!(report.len(), 2);
    assert!(report.values().all(Result::is_ok));
    host.stop().await;
}

#[tokio::test]
#[ignore = "使用工作区 .env 中配置的真实模型服务"]
async fn live_router_resumes_the_committed_conversation_and_completes_another_turn() {
    let (mut host, manager) = Host::start(limits());
    let router = manager.router();
    let id = SessionId::now_v7();
    let wait = Duration::from_secs(120);
    let (create, mut events) = host.create(id, Sampling::Live);
    let old = manager.create(create).await.unwrap();
    let initial = manager.list().await.unwrap().pop().unwrap().record;
    assert_eq!(
        router.send_prompt(id, question(FIRST)).await.unwrap(),
        Receipt::Queued
    );
    let (_, first) = finished(&mut events, wait).await;
    let LoopOutcome::Natural(Some(_)) = &first.outcome else {
        panic!("首次真实推理未完成 {:?}", first.outcome)
    };
    let original = host.window(id);
    let exit = manager.unload(id).await.unwrap();
    assert!(old.input.is_closed());
    assert_eq!(exit.total_usage, first.total_usage);
    // 旧列表仍描述执行前的恢复起点，新列表必须反映本次卸载的真实进度。
    let current = manager.list().await.unwrap().pop().unwrap().record;
    assert!(!Arc::ptr_eq(&initial, &current));
    let original_counts = ResumeOptions::new(id);
    assert_eq!(initial.next_turn, original_counts.next_turn);
    assert_eq!(initial.total_usage, original_counts.total_usage);
    assert_eq!(current.next_turn, exit.next_turn);
    assert_eq!(current.total_usage, exit.total_usage);
    assert_eq!(current.context_path, initial.context_path);

    let next = question(SECOND);
    let prompt_id = next.prompt.id;
    let mut post = Box::pin(router.send_prompt(id, next));
    assert!(poll!(&mut post).is_pending());
    let boot = host.activation(id).await;
    let mut resumed = host.activate(boot, Sampling::Live);
    assert_eq!(timeout(WAIT, post).await.unwrap().unwrap(), Receipt::Queued);
    let Some(Event::SessionResumed(start)) = resumed.recv().await else {
        panic!("没有恢复事件")
    };
    assert_eq!(start.next_turn, exit.next_turn);
    assert_eq!(start.total_usage, exit.total_usage);
    let (log, end) = finished(&mut resumed, wait).await;
    let LoopOutcome::Natural(Some(_)) = &end.outcome else {
        panic!("恢复后的真实推理未完成 {:?}", end.outcome)
    };
    assert!(log.iter().any(|event| {
        let Event::AgentLoopStarted(start) = event else {
            return false;
        };
        start.trigger_prompt_id == Some(prompt_id) && start.start_turn == exit.next_turn
    }));
    let saved = host.window(id);
    assert!(saved.conversations().starts_with(original.conversations()));
    assert_eq!(
        saved
            .conversations()
            .iter()
            .filter(|item| {
                let ConversationItem::Assistant(answer) = item else {
                    return false;
                };
                !answer.text_content().is_empty()
            })
            .count(),
        2
    );
    assert!(manager.shutdown().await.unwrap().get(&id).unwrap().is_ok());
    host.stop().await;
}
