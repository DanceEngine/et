//! 由父模型决定调用参数。外部事件只用于控制真实宿主的审批、关闭与接收端生命周期。
use super::permissions::interactive;
use super::*;
use aelita_session::SessionCommand;
use std::num::NonZeroUsize;
use tokio::sync::oneshot;

fn local(lab: &Lab, root: SessionId) -> aelita_session::SessionConfig {
    support::config(lab.path(root), FIRST, Sampling::Live)
}

#[tokio::test]
#[ignore = "本地父模型收到请求大小错误并用回收的名额重新派发"]
async fn failure_after_dispatch() {
    let setup = Lab::start(Sampling::Live, Lab::limits(), Some("builtin/plan"));
    run_live(setup, model_failure).await;
}

async fn model_failure(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let mut root = lab.root(id);
    root.limits.active = 1;
    root.limits.sessions = 1;
    let (_, mut events) = lab.start_parent(id, root, local(lab, id)).await;
    let task = format!(
        "请只派一位 builtin/plan 子代理用空窗口回答下面的问题，等它结束，若失败只转述真实错误，禁止重试。问题是 {}",
        support::text(FIRST)
    );
    let log = ask(lab, id, &mut events, task).await;
    let parent = lab.window(id);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let job = &waited["assignments"][0];
    assert_eq!(waited["reason"], "ready");
    assert_eq!(job["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(job["conclusion"]["kind"], "failed");
    assert_eq!(job["conclusion"]["problem"]["stage"], "model");
    assert!(job["conclusion"]["answer"].is_null());
    let mut child = reports.loaded.recv().await.unwrap();
    assert_eq!(child.assignment_id.to_string(), job["assignment_id"]);
    let (_, end) = host::finished(&mut child.trace, MODEL_WAIT).await;
    let LoopOutcome::Failed(error) = end.outcome else {
        panic!("未收到模型失败事件")
    };
    let aelita_events::TurnFailure::Model(error) = error.as_ref() else {
        panic!("非预期错误 {error:?}")
    };
    assert_eq!(
        job["conclusion"]["problem"]["reason"],
        format!("{:?}", error.kind)
    );
    let saved = lab.window(child.id);
    let [ConversationItem::User(input)] = saved.conversations() else {
        panic!("请求失败后窗口内容错误")
    };
    assert_eq!(input.prompt.id, child.assignment_id);
    assert_eq!(call.input.as_value()["task"], input.prompt.text_content());
    assert!(lab.manager.get(child.id).await.unwrap().is_none());
    let retry = format!(
        "现在改为新建一位 builtin/explore 子代理用空窗口查询 {SOURCE} 的实际字节数。等它完成后告诉我结果。"
    );
    let log = ask(lab, id, &mut events, retry).await;
    let parent = lab.window(id);
    let (_, next) = parent_tool(&parent, &log, "spawn_agent");
    let other = reports.loaded.recv().await.unwrap();
    assert_ne!(other.id, child.id);
    waited_answer(&parent, &log, &next, &lab.window(other.id));
    assert!(
        answer(&parent).contains(
            &fs::read(libraries::root().join(SOURCE))
                .unwrap()
                .len()
                .to_string()
        )
    );
    events
}

#[tokio::test]
#[ignore = "真实子会话接收端断开，父模型晚查保留实际退出原因，无自动重投"]
async fn disconnected_observer() {
    scenario(async |lab, reports| {
        let id = SessionId::now_v7();
        let (_, mut events) = lab.start_parent(id, lab.root(id), local(lab, id)).await;
        reports.events.close();
        let task = format!(
            "委托一位 builtin/general 子代理，用空窗口回答问题。只派遣，别等待或重试。问题是 {}",
            support::text(FIRST)
        );
        let log = ask(lab, id, &mut events, task).await;
        let parent = lab.window(id);
        let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
        let notice = reports.notices.recv().await.unwrap();
        assert_eq!(notice.kind, ResultKind::Failed);
        let log = ask(
            lab,
            id,
            &mut events,
            "请用等待工具查询刚才这份委托的结论，报告原始出错原因。不要重试。",
        )
        .await;
        let (_, waited) = parent_tool(&lab.window(id), &log, "wait_agent");
        let progress = &waited["assignments"][0];
        assert_eq!(waited["reason"], "ready", "{waited}");
        assert_eq!(
            progress["conclusion"]["problem"]["reason"],
            aelita_session::SessionError::ObserverClosed.to_string()
        );
        assert_eq!(progress["phase"], "finished");
        assert_eq!(progress["assignment_id"], dispatch["assignment_id"]);
        assert_eq!(progress["conclusion"]["kind"], "failed");
        let loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(loaded.id.to_string(), dispatch["agent_id"]);
        assert_eq!(notice.agent_id, loaded.id);
        assert!(lab.manager.get(loaded.id).await.unwrap().is_none());
        assert!(reports.loaded.try_recv().is_err() && reports.notices.try_recv().is_err());
        let saved = lab.window(loaded.id);
        let [ConversationItem::User(input)] = saved.conversations() else {
            panic!("观测中断后发生额外写入")
        };
        assert_eq!(input.prompt.text_content(), call.input.as_value()["task"]);
        events
    })
    .await;
}

#[tokio::test]
#[ignore = "父模型在同一响应中并行派遣两名代理争最后一个名额，关闭后重用"]
async fn parallel_last_slot() {
    scenario(compete).await;
}

async fn compete(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let mut root = interactive(lab, id);
    root.limits.active = 1;
    root.limits.sessions = 1;
    let (_, mut events) = lab.start_parent(id, root, local(lab, id)).await;
    let question = format!(
        "需要两位独立的 builtin/general 子代理分别备份 {SOURCE}。请在同一条助手消息中并行发出两次 spawn_agent，各用空窗口，让它们分别调用 backup_source 备份，第一位负责基础备份，第二位负责复核备份。只报告派遣结果，不要等待，不要重试。"
    );
    let log = ask(lab, id, &mut events, question).await;
    let parent = lab.window(id);
    let attempts = calls(&parent, &log, "spawn_agent");
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    let mut request_ids = log.iter().filter_map(|event| {
        let Event::ToolCallPrepared(prepared) = event else {
            return None;
        };
        (prepared.call.name.as_str() == "spawn_agent").then_some(prepared.position.request_id)
    });
    assert_eq!(
        request_ids.next().unwrap(),
        request_ids.next().unwrap(),
        "父模型没有并行派发"
    );
    let mut accepted = attempts.iter().filter(|(_, result)| !result.is_error);
    let dispatch = output(accepted.next().unwrap().1);
    assert!(accepted.next().is_none());
    let failed = attempts.iter().find(|(_, result)| result.is_error).unwrap();
    assert!(
        failed.1.text_content().contains("活跃委托数"),
        "{}",
        failed.1.text_content()
    );
    let child = reports.loaded.recv().await.unwrap();
    assert_eq!(child.id.to_string(), dispatch["agent_id"]);
    assert!(reports.loaded.try_recv().is_err());
    let approval = reports.approvals.recv().await.unwrap();
    let addr = lab.manager.get_online(child.id).await.unwrap().unwrap();
    let log = ask(
        lab,
        id,
        &mut events,
        "请终止唯一成功派出的子代理。它还在运行，终止时带上该委托的标识。",
    )
    .await;
    let (_, closed) = parent_tool(&lab.window(id), &log, "terminate_agent");
    assert_eq!(closed, dispatch["agent_id"]);
    assert!(approval.respond_to.is_closed());
    assert!(addr.control.is_closed() && addr.input.is_closed());
    assert!(!lab.directory.path().join("backup.rs").exists());
    let log = ask(lab,id,&mut events,format!("现在空出了名额，请新建一位 builtin/explore 子代理用独立空窗口实际读取 {SOURCE} 字节数，等待完成并告诉我。")).await;
    let parent = lab.window(id);
    let (_, next) = parent_tool(&parent, &log, "spawn_agent");
    let restored = reports.loaded.recv().await.unwrap();
    assert_ne!(child.id, restored.id);
    waited_answer(&parent, &log, &next, &lab.window(restored.id));
    events
}

/// 先看到模型真实发出的等待调用和执行开始事件，再让用户从会话控制端取消。
async fn waiting(events: &mut ObservationReceiver) -> Vec<Event> {
    let mut log = Vec::new();
    let mut wait = None;
    loop {
        let event = events.recv().await.unwrap();
        match &event {
            Event::ToolCallPrepared(item) if item.call.name.as_str() == "wait_agent" => {
                wait = Some(item.position)
            }
            Event::ToolCallStarted(position) if Some(*position) == wait => {
                log.push(event);
                return log;
            }
            Event::AgentLoopFinished(end) => panic!("等待执行前父模型已停止 {end:?}"),
            _ => {}
        }
        log.push(event);
    }
}

#[tokio::test]
#[ignore = "单等待名额，取消父模型长等待后再次等待，关根时撤销仍在等待审批的子任务"]
async fn cancel_wait_and_close_root() {
    let mut limits = Lab::limits();
    limits.commands = host::capacity(2);
    limits.waiters = NonZeroUsize::MIN;
    limits.operations = NonZeroUsize::MIN;
    let (lab, driver, mut reports) = Lab::start(Sampling::Live, limits, None);
    let run = async {
        let id = SessionId::now_v7();
        let (_, mut events) = lab
            .start_parent(id, interactive(&lab, id), local(&lab, id))
            .await;
        let log = ask(&lab,id,&mut events,format!("新建一个 builtin/general 子代理，空窗口，调用 backup_source 备份 {SOURCE}。只派遣，别等待。")).await;
        let (_, dispatch) = parent_tool(&lab.window(id), &log, "spawn_agent");
        let approval = reports.approvals.recv().await.unwrap();
        let child = reports.loaded.recv().await.unwrap();
        let addr = lab.manager.get_online(id).await.unwrap().unwrap();
        submit(&lab, id, "请调用等待工具，等待这份委托完成，最多等一分钟。").await;
        let started = waiting(&mut events).await;
        let (tx, rx) = oneshot::channel();
        addr.control
            .send(SessionCommand::Interrupt(tx))
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap().unwrap(), Receipt::Applied);
        let (tail, end) = host::finished(&mut events, MODEL_WAIT).await;
        let LoopOutcome::Interrupted(_) = end.outcome else {
            panic!("父工具没有被取消 {end:?}")
        };
        assert!(started.iter().any(|event| {
            let Event::ToolCallPrepared(call) = event else {
                return false;
            };
            call.call.input.as_value()["assignment_ids"][0] == dispatch["assignment_id"]
        }));
        assert!(tail.iter().any(|event| {
            let Event::ToolCallCompleted(item) = event else {
                return false;
            };
            item.result.is_error && item.result.text_content().contains("已取消")
        }));
        let log = ask(
            &lab,
            id,
            &mut events,
            "请再次调用 wait_agent 等同一份委托，最多 200 毫秒，超时就报告，别重试。",
        )
        .await;
        let (_, result) = parent_tool(&lab.window(id), &log, "wait_agent");
        assert_eq!(result["reason"], "timeout");
        assert_eq!(
            result["assignments"][0]["assignment_id"],
            dispatch["assignment_id"]
        );
        assert!(!approval.respond_to.is_closed());
        submit(&lab, id, "请继续等待这一份委托，最多等一分钟。").await;
        waiting(&mut events).await;
        let exit = lab.manager.close(id).await.unwrap().unwrap();
        assert_eq!(exit.session_id, id);
        let notice = reports.notices.recv().await.unwrap();
        assert_eq!(notice.agent_id, child.id);
        assert_eq!(notice.kind, ResultKind::Terminated);
        assert!(approval.respond_to.is_closed());
        assert!(lab.manager.get(child.id).await.unwrap().is_none());
        assert!(!lab.directory.path().join("backup.rs").exists());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(MODEL_WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}
