//! 从协议录制恢复宿主已知的问答边界，经公共邮箱裁剪、回退、续答。

mod allocations;
mod goal;
mod live;

use aelita_types::basic_types::ContentBlock;
use aelita_types::context::{AssistantItem, SystemItem, UserItem};
use aelita_types::id::ResponseId;

use super::*;

fn answer(name: &str, id: ResponseId) -> ConversationItem {
    let sample = recorded(name);
    let model = sample.pointer("/response/model").unwrap().as_str().unwrap();
    let text = sample
        .pointer("/response/choices/0/message/content")
        .unwrap()
        .as_str()
        .unwrap();
    ConversationItem::Assistant(AssistantItem::new(
        id,
        now(),
        ModelId::try_new(Arc::from(model)).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::text(text, None)],
    ))
}

/// 两次提交使用实录的提问和回复。第二组包含两个输入和同一响应下的两条助手消息。
fn history(host: &Host) -> (Context, [AnswerBoundary; 2]) {
    let first = question("moderation_unary_clean").prompt;
    let next = question("annotations_unary").prompt;
    let last = question("annotations_unary_non_ascii").prompt;
    let a = AnswerBoundary {
        first: first.id,
        last: first.id,
        response_id: ResponseId::now_v7(),
    };
    let b = AnswerBoundary {
        first: next.id,
        last: last.id,
        response_id: ResponseId::now_v7(),
    };
    let context = Context::from_conversations(vec![
        ConversationItem::System(SystemItem::primary(include_str!("../../../../AGENTS.md"))),
        ConversationItem::User(UserItem::from_prompt(first)),
        answer("moderation_unary_clean", a.response_id),
        ConversationItem::User(UserItem::from_prompt(next)),
        ConversationItem::User(UserItem::from_prompt(last)),
        answer("annotations_unary", b.response_id),
        answer("annotations_unary_non_ascii", b.response_id),
    ]);
    fs::write(host.path().as_path(), serde_json::to_vec(&context).unwrap()).unwrap();
    (context, [a, b])
}

async fn restore(
    host: &Host,
    config: SessionConfig,
    answers: &[AnswerBoundary],
) -> (MailAddr, ActorHandle, ObservationReceiver) {
    let (runtime, mut events) = host.runtime(64);
    let mut options = ResumeOptions::new(SessionId::now_v7());
    options.answers = answers.to_vec();
    let (addr, handle) = Session::resume(options, config, runtime).await.unwrap();
    let Some(Event::SessionResumed(event)) = events.recv().await else {
        panic!("未收到恢复事件")
    };
    assert!(!event.history_repaired);
    assert_eq!(event.total_usage, Usage::default());
    assert!(!status(&addr).await.busy);
    (addr, handle, events)
}

#[tokio::test]
async fn ranges_keep_shared_answers_and_use_only_confirmed_boundaries() {
    let host = Host::start();
    let (original, [a, b]) = history(&host);
    let (addr, handle, _events) = restore(&host, host.config(false), &[a, b]).await;
    let expected = original.conversations();
    for (name, range, start, end) in [
        ("before", ForkRange::BeforePrompt(a.first), 1, 1),
        ("first", ForkRange::ThroughPrompt(a.last), 1, 3),
        ("middle", ForkRange::BeforePrompt(b.first), 1, 3),
        ("both", ForkRange::ThroughPrompt(b.last), 1, 7),
        ("recent", ForkRange::LastTurns(NonZeroUsize::MIN), 3, 7),
        (
            "all",
            ForkRange::LastTurns(NonZeroUsize::new(2).unwrap()),
            1,
            7,
        ),
    ] {
        let target = host.path().parent().unwrap().join(name);
        let path = branch(&addr, ForkRequest::new(target.clone(), range))
            .await
            .unwrap();
        assert_eq!(path, target);
        let mut kept = vec![expected.first().unwrap().clone()];
        kept.extend_from_slice(expected.get(start..end).unwrap());
        let selected = Context::from_conversations(kept);
        assert_eq!(read_window(&path), selected);
        let mut config = host.config(false);
        config.context_path = path.clone();
        let (_, child, _events) = restore(&host, config, &[]).await;
        child.close().await.unwrap();
        assert_eq!(read_window(&path), selected);
    }
    let path = host.path().parent().unwrap().join("invalid");
    let request = |range| ForkRequest::new(path.clone(), range);
    for range in [
        ForkRange::BeforePrompt(b.last),
        ForkRange::ThroughPrompt(b.first),
    ] {
        let Err(MailError::SharedAnswer(first, last)) = branch(&addr, request(range)).await else {
            panic!("不能拆开合并输入的回答")
        };
        assert_eq!((first, last), (b.first, b.last));
    }
    let Err(MailError::RangeOutOfBounds) = branch(
        &addr,
        request(ForkRange::LastTurns(NonZeroUsize::new(3).unwrap())),
    )
    .await
    else {
        panic!("超过实际对话数量")
    };
    let Err(MailError::PromptNotFound) =
        branch(&addr, request(ForkRange::BeforePrompt(PromptId::now_v7()))).await
    else {
        panic!("窗口外的 ID 不应参与裁剪")
    };
    assert!(!path.as_path().exists());
    assert_eq!(host.stored(), original);
    handle.close().await.unwrap();

    // 仅恢复 Context 时不能把存在助手消息当作有完成证据。
    let (addr, handle, _events) = restore(&host, host.config(false), &[]).await;
    for range in [
        ForkRange::ThroughPrompt(b.last),
        ForkRange::LastTurns(NonZeroUsize::MIN),
    ] {
        let Err(MailError::BoundaryUnavailable) = branch(&addr, request(range)).await else {
            panic!("冷恢复缺少回答结束证据")
        };
    }
    assert_eq!(read_window(&fork(&addr, path).await.unwrap()), original);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn busy_range_fork_streams_only_committed_groups_and_rejects_truncation() {
    let host = Host::start();
    let (mut original, answers) = history(&host);
    let (runtime, mut events) = host.runtime(1);
    let mut options = ResumeOptions::new(SessionId::now_v7());
    options.answers = answers.to_vec();
    let (addr, handle) = Session::resume(options, host.config(false), runtime)
        .await
        .unwrap();
    let Some(Event::SessionResumed(_)) = events.recv().await else {
        panic!("未收到恢复事件")
    };
    let next = question("service_tier_fast");
    let pending = next.prompt.id;
    received(submit(&addr, QueueRecord::Push(next)))
        .await
        .unwrap();
    // 单槽观测通道保留背压，确认新输入已进入内存，磁盘仍是恢复时的两组回答。
    timeout(LOCAL_WAIT, async {
        while let Some(event) = events.recv().await {
            let Event::PromptAdded(added) = event else {
                continue;
            };
            assert_eq!(added.item.prompt.id, pending);
            return;
        }
        panic!("未交付新输入")
    })
    .await
    .unwrap();
    assert!(status(&addr).await.busy);
    let [first, _] = answers;
    let target = host.path().parent().unwrap().join("busy-prefix.json");
    let request = ForkRequest::new(target, ForkRange::ThroughPrompt(first.last));
    let path = branch(&addr, request).await.unwrap();
    original.truncate(3);
    assert_eq!(
        fs::read(path.as_path()).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );

    // 截断同一份真实提交。复制失败不能创建子文件，也不能使用内存中的未提交输入。
    let source = host.path();
    let committed = fs::read(source.as_path()).unwrap();
    fs::write(source.as_path(), committed.split_at(committed.len() / 2).0).unwrap();
    let target = source.parent().unwrap().join("broken.json");
    let Err(MailError::Storage(StorageError::Json(failed, _))) = fork(&addr, target.clone()).await
    else {
        panic!("损坏的分支源未退信")
    };
    assert_eq!(failed, source);
    assert!(!target.as_path().exists());
    fs::write(source.as_path(), committed).unwrap();
    through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(host.stored().len(), 8);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn rewind_preserves_usage_returns_only_the_group_and_accepts_new_edits() {
    let host = Host::start();
    let (original, [a, b]) = history(&host);
    let mut config = host.config(false);
    config.mode.extension = Some(Box::new(FollowUp {
        next: Some(question("annotations_unary")),
    }));
    let (addr, handle, mut events) = restore(&host, config, &[a, b]).await;
    let restored = extension(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(restored.reason, Some(ModeStop::Restored));
    assert!(restored.detail.is_some());
    assert!(!extension(&addr, ModeAction::Resume).await.unwrap().paused);
    let tail = status(&addr).await.tail;
    let same = rewind(&addr, tail, RewindPoint::ThroughPrompt(b.last))
        .await
        .unwrap();
    assert_eq!((same.removed, same.tail), (0, tail));
    assert!(!extension(&addr, ModeAction::Query).await.unwrap().paused);
    let receipt = rewind(&addr, tail, RewindPoint::BeforePrompt(b.first))
        .await
        .unwrap();
    assert_eq!(receipt.removed, 4);
    assert_ne!(receipt.tail, tail);
    assert_eq!(
        receipt.prompts.iter().map(|p| p.id).collect::<Vec<_>>(),
        [b.first, b.last]
    );
    let mode = extension(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(mode.reason, Some(ModeStop::Rewound));
    assert!(mode.detail.is_none());
    let Err(MailError::HistoryChanged) =
        rewind(&addr, tail, RewindPoint::BeforePrompt(a.first)).await
    else {
        panic!("旧尾部不能覆盖已经修改的历史")
    };
    let prefix = host.stored();
    assert_eq!(
        prefix.conversations(),
        original.conversations().get(..3).unwrap()
    );
    let invalid = Prompt::user_text(PromptId::now_v7(), now(), "");
    let Err(MailError::EmptyContent) = received(submit(
        &addr,
        QueueRecord::Push(QueuedPrompt {
            prompt: invalid,
            follow_up: FollowUpMode::Single,
        }),
    ))
    .await
    else {
        panic!("空编辑不能通过")
    };
    assert_eq!(host.stored(), prefix);
    let mut edit = receipt.prompts.into_iter().next().unwrap();
    edit.id = PromptId::now_v7();
    edit.created_at = now();
    edit.content = question("service_tier_fast").prompt.content;
    let edited_id = edit.id;
    let queued = QueuedPrompt {
        prompt: edit,
        follow_up: FollowUpMode::Single,
    };
    assert_eq!(
        received(submit(&addr, QueueRecord::Push(queued)))
            .await
            .unwrap(),
        Receipt::Queued
    );
    let (log, end) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(end.turn_count, 1);
    assert!(log.iter().any(|event| {
        let Event::PromptAdded(added) = event else {
            return false;
        };
        added.item.prompt.id == edited_id
    }));
    let target = host.path().parent().unwrap().join("pending");
    let Err(MailError::BoundaryUnavailable) = branch(
        &addr,
        ForkRequest::new(target, ForkRange::LastTurns(NonZeroUsize::MIN)),
    )
    .await
    else {
        panic!("末尾待答时不能跳过后选择上一轮")
    };
    let tail = status(&addr).await.tail;
    let reverted = rewind(&addr, tail, RewindPoint::ThroughPrompt(a.last))
        .await
        .unwrap();
    assert_eq!(reverted.removed, 1);
    assert!(reverted.prompts.is_empty());
    assert_eq!(host.stored(), prefix);
    let exit = handle.close().await.unwrap();
    assert_eq!(exit.next_turn, TurnIndex::new(1));
    assert_eq!(exit.total_usage, end.total_usage);
    let (addr, handle, _events) = restore(&host, host.config(false), &[a, b]).await;
    assert_ne!(status(&addr).await.tail, reverted.tail);
    assert_eq!(host.stored(), prefix);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn mode_commands_validate_the_target_and_keep_progress_until_cancel() {
    let host = Host::start();
    let (addr, handle, _events) = host.open(16).await;
    assert!(
        !extension(&addr, ModeAction::Query)
            .await
            .unwrap()
            .has_extension
    );
    let Err(MailError::NoExtension) = extension(&addr, ModeAction::Pause).await else {
        panic!("基础模式没有自动任务")
    };
    let mut next = mode("exec");
    next.extension = Some(Box::new(FollowUp { next: None }));
    received(control(&addr, |tx| {
        SessionCommand::SwitchMode(ModeChange { next, reason: None }, tx)
    }))
    .await
    .unwrap();
    let command = recorded("moderation_unary_clean")
        .pointer("/request/messages/0/content")
        .unwrap()
        .clone();
    let detail = extension(&addr, ModeAction::Apply(command))
        .await
        .unwrap()
        .detail;
    assert!(detail.is_some());
    let Err(MailError::ModeRejected(_)) = extension(&addr, ModeAction::Apply(Value::Null)).await
    else {
        panic!("扩展应拒绝非法业务参数")
    };
    let paused = extension(&addr, ModeAction::Pause).await.unwrap();
    assert_eq!(paused.detail, detail);
    assert_eq!(paused.reason, Some(ModeStop::Paused));
    let resumed = extension(&addr, ModeAction::Resume).await.unwrap();
    assert_eq!(resumed.detail, detail);
    assert!(!resumed.paused);
    let cancelled = extension(&addr, ModeAction::Cancel).await.unwrap();
    assert_eq!(cancelled.reason, Some(ModeStop::Cancelled));
    assert!(cancelled.detail.is_none());
    let Err(MailError::ModeChanged) = send_mode(&addr, mode("plan").name, ModeAction::Resume)
        .await
        .unwrap()
    else {
        panic!("其他模式的指令不能修改当前扩展")
    };
    assert!(!status(&addr).await.busy);
    assert!(host.stored().is_empty());
    handle.close().await.unwrap();
    host.stop().await;
}

/// 使用 Windows 的真实文件共享模式禁止原子替换，仍允许父会话和分支读取上一版。
#[cfg(windows)]
#[tokio::test]
async fn rejected_replace_keeps_the_parent_until_a_fatal_commit_error() {
    use std::os::windows::fs::OpenOptionsExt;
    let host = Host::start();
    let (original, [a, b]) = history(&host);
    let (addr, handle, mut events) = restore(&host, host.config(false), &[a, b]).await;
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(host.path().as_path())
        .unwrap();
    let tail = status(&addr).await.tail;
    let Err(MailError::Storage(StorageError::Io(path, _))) =
        rewind(&addr, tail, RewindPoint::BeforePrompt(b.first)).await
    else {
        panic!("目标不允许替换，回退必须向发件人报告原错误")
    };
    assert_eq!(path, host.path());
    assert_eq!(tail, status(&addr).await.tail);
    assert_eq!(host.stored(), original);
    let branch_path = host.path().parent().unwrap().join("unchanged");
    assert_eq!(
        read_window(&fork(&addr, branch_path).await.unwrap()),
        original
    );
    received(submit(
        &addr,
        QueueRecord::Push(question("service_tier_fast")),
    ))
    .await
    .unwrap();
    let Err(SessionError::Storage(StorageError::Io(path, _))) =
        timeout(LOCAL_WAIT, handle.join()).await.unwrap()
    else {
        panic!("保存已接纳的输入失败必须结束 Actor")
    };
    assert_eq!(path, host.path());
    drop(file);
    let mut started = 0;
    while let Some(event) = events.recv().await {
        let Event::AgentLoopStarted(_) = event else {
            continue;
        };
        started += 1;
    }
    assert_eq!(started, 1);
    assert_eq!(host.stored(), original);
    let (_, handle, _events) = restore(&host, host.config(false), &[a, b]).await;
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn busy_mode_controls_wait_for_their_instance_and_query_stays_available() {
    let host = Host::start();
    let (mut runtime, mut events) = host.runtime(64);
    let (requests, mut approvals) = mpsc::channel(1);
    runtime.hooks = Box::new(ConfirmRun {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        requests,
    });
    let mut config = host.config(false);
    config.mode.extension = Some(Box::new(FollowUp {
        next: Some(question("annotations_unary")),
    }));
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    received(submit(
        &addr,
        QueueRecord::Push(question("moderation_unary_clean")),
    ))
    .await
    .unwrap();
    let permit = timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap();
    let target = mode("exec").name;
    let stale = send_mode(&addr, mode("plan").name, ModeAction::Cancel);
    let Err(MailError::ModeChanged) = timeout(LOCAL_WAIT, stale).await.unwrap().unwrap() else {
        panic!("忙态下发错目标的命令不应影响续跑")
    };
    let mut pause = send_mode(&addr, target.clone(), ModeAction::Pause);
    let old = extension(&addr, ModeAction::Query).await.unwrap();
    assert!(old.detail.is_some() && !old.paused);
    assert!(pause.try_recv().is_err());
    let cancel = send_mode(&addr, target.clone(), ModeAction::Cancel);
    let mut next = mode("exec");
    next.extension = Some(Box::new(FollowUp {
        next: Some(question("service_tier_fast")),
    }));
    let change = control(&addr, |tx| {
        SessionCommand::SwitchMode(ModeChange { next, reason: None }, tx)
    });
    let fresh = send_mode(&addr, target, ModeAction::Resume);
    received(control(&addr, SessionCommand::Interrupt))
        .await
        .unwrap();
    permit.send(()).unwrap();
    let (_, finished) = through_finish(&mut events, LOCAL_WAIT).await;
    let LoopOutcome::Interrupted(_) = finished.outcome else {
        panic!("中断失效")
    };
    let paused = pause.await.unwrap().unwrap();
    assert_eq!(paused.reason, Some(ModeStop::Paused));
    assert_eq!(paused.detail, old.detail);
    let cancelled = cancel.await.unwrap().unwrap();
    assert!(cancelled.detail.is_none());
    assert_eq!(cancelled.reason, Some(ModeStop::Cancelled));
    assert_eq!(received(change).await.unwrap(), Receipt::Applied);
    let current = fresh.await.unwrap().unwrap();
    assert!(current.detail.is_some());
    assert_ne!(current.detail, old.detail);
    assert!(!current.paused);
    assert!(!status(&addr).await.busy);
    assert_eq!(handle.close().await.unwrap().next_turn, TurnIndex::new(0));
    host.stop().await;
}
