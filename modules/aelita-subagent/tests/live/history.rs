//! 用户从真实对话选取分支，逐条核对已提交的历史及委托。
use super::*;
use aelita_agent_loop::QueueRecord;
use aelita_session::{MailError, SessionCommand, SessionMail};
use aelita_subagent::History;
use tokio::sync::oneshot;

#[tokio::test]
#[ignore = "父模型在真实请求中被用户中断，未回答输入不得当作已确认的分支切点"]
async fn unanswered_tail() {
    scenario(unanswered).await;
}

async fn unanswered(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let [_, mut explore, _] = roles();
    explore.contexts.insert(History::ThroughPrompt);
    let config = support::config(lab.path(root), FIRST, Sampling::Live);
    let (_, mut events) = lab
        .start_parent(root, lab.root_with_roles(root, [explore]), config)
        .await;
    ask(lab, root, &mut events, support::text(FIRST)).await;
    let initial = lab.window(root);
    assert!(!initial.has_pending_history());
    submit(lab, root, support::text("text_verbosity")).await;
    loop {
        match events.recv().await.unwrap() {
            Event::ModelRequestStarted(_) => break,
            Event::AgentLoopFinished(end) => panic!("父模型未进入采样 {end:?}"),
            _ => continue,
        }
    }
    let addr = lab.manager.get_online(root).await.unwrap().unwrap();
    let (tx, rx) = oneshot::channel();
    addr.control
        .send(SessionCommand::Interrupt(tx))
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), Receipt::Applied);
    let (_, end) = host::finished(&mut events, MODEL_WAIT).await;
    let LoopOutcome::Interrupted(_) = end.outcome else {
        panic!("{end:?}")
    };
    let pending = lab.window(root);
    assert!(pending.conversations().starts_with(initial.conversations()));
    let Some(ConversationItem::User(last)) = pending.last() else {
        panic!("没有未答的用户输入")
    };
    let cut = last.prompt.id;
    let log = ask(lab,root,&mut events,format!(
        "请实际调用 spawn_agent 派出一位 builtin/explore，使用 through_prompt，必须包含用户输入 {cut} 与它的回答。请它核对上题答案。等待分支结果，失败则只报告错误，不改用其他范围。"
    )).await;
    let parent = lab.window(root);
    let (spawn, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(
        spawn.input.as_value()["context"]["through_prompt"],
        cut.to_string()
    );
    let (_, wait) = parent_tool(&parent, &log, "wait_agent");
    let job = &wait["assignments"][0];
    assert_eq!(job["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(job["conclusion"]["kind"], "failed", "{wait}");
    assert!(
        job["conclusion"]["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains(&MailError::BoundaryUnavailable.to_string()),
        "{wait}"
    );
    assert!(reports.loaded.try_recv().is_err() && reports.events.try_recv().is_err());
    events
}

#[tokio::test]
#[ignore = "本地模型在真实长历史上点名小窗口配置，无法直接搬运时不向子模型发请求"]
async fn portable_summary_required() {
    scenario(downshift).await;
}

async fn downshift(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let config = support::config(lab.path(root), FIRST, Sampling::Live);
    let registration = lab.root_with_models(root, roles(), [FIRST, support::SHORT]);
    let (_, mut events) = lab.start_parent(root, registration, config).await;
    let source = include_str!("../../src/model.rs");
    ask(lab,root,&mut events,format!(
        "阅读这份 Rust 源码，只回答表示一次派遣回执的结构体名称。请自己回答，不要使用工具。\n{source}"
    )).await;
    assert!(answer(&lab.window(root)).contains("Dispatch"));
    assert!(reports.loaded.try_recv().is_err());
    let log = ask(lab,root,&mut events,format!(
        "请派一位 builtin/explore，把刚才的源码连同全部历史分支过去，context 选择 full，必须指定模型配置 {}，让它复核这个结构体的字段。等待完成，如果失败直接转告我原因，不能更换模型或重试。",support::SHORT
    )).await;
    let parent = lab.window(root);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(call.input.as_value()["model"], support::SHORT);
    assert_eq!(call.input.as_value()["context"], "full");
    assert_eq!(
        dispatch["model_id"],
        lab.window_spec(root, SECOND).model_id.as_str()
    );
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let job = &waited["assignments"][0];
    assert_eq!(job["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(job["conclusion"]["kind"], "failed", "{waited}");
    assert!(
        job["conclusion"]["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains("便携摘要"),
        "{waited}"
    );
    assert!(reports.events.try_recv().is_err());
    assert_eq!(
        reports.notices.recv().await.unwrap().kind,
        ResultKind::Failed
    );
    events
}

#[tokio::test]
#[ignore = "本地模型从有工具、共享回答的窗口分支，核对真实历史、授权和信任等级"]
async fn fork_at_answers() {
    scenario(branches).await;
}

async fn branches(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let [_, mut explore, _] = roles();
    explore.contexts.extend([
        History::ThroughPrompt,
        History::BeforePrompt,
        History::LastTurns,
    ]);
    let mut config = support::config(lab.path(root), FIRST, Sampling::Live);
    config.mail_capacity = host::capacity(8);
    let (_, mut events) = lab
        .start_parent(root, lab.root_with_roles(root, [explore]), config)
        .await;
    let log = ask(
        lab,
        root,
        &mut events,
        format!(
            "先委托一位 builtin/explore，用空窗口查询 {SOURCE} 的字节数，等待它完成，报告结果。"
        ),
    )
    .await;
    let initial = lab.window(root);
    let (_, first) = parent_tool(&initial, &log, "spawn_agent");
    let child = reports.loaded.recv().await.unwrap();
    waited_answer(&initial, &log, &first, &lab.window(child.id));
    let bytes = fs::read(libraries::root().join(SOURCE))
        .unwrap()
        .len()
        .to_string();
    assert!(answer(&initial).contains(&bytes));
    // 用 Session 的真实用户邮箱一次提交两条输入，由 Session 决定分组和回答边界。
    let addr = lab.manager.get_online(root).await.unwrap().unwrap();
    let [(start, one), (end, two)] = [FIRST, "text_verbosity"].map(|key| {
        let input = host::question(key);
        let id = input.prompt.id;
        let (reply, rx) = oneshot::channel();
        addr.input
            .try_send(SessionMail {
                record: QueueRecord::Push(input),
                reply,
            })
            .unwrap();
        (id, rx)
    });
    for rx in [one, two] {
        assert_eq!(rx.await.unwrap().unwrap(), Receipt::Queued);
    }
    let (log, done) = host::finished(&mut events, MODEL_WAIT).await;
    let log = completed(log, done.outcome);
    let turns: Vec<_> = log
        .iter()
        .filter_map(|e| {
            let Event::PromptAdded(added) = e else {
                return None;
            };
            Some((added.item.prompt.id, added.turn))
        })
        .collect();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns, [(start, turns[0].1), (end, turns[0].1)]);
    let shared = lab.window(root);
    let ranges = [
        (
            "last_turns",
            "最近一组已回答的问题，组数 1".to_owned(),
            &shared.conversations()[initial.conversations().len()..],
        ),
        (
            "before_prompt",
            format!("在用户输入 {start} 之前截止"),
            initial.conversations(),
        ),
        (
            "through_prompt",
            format!("包含用户输入 {end} 以及它的完整回答"),
            shared.conversations(),
        ),
    ];
    for (key, range, prefix) in ranges {
        let request = format!(
            "新建一位 builtin/explore，历史范围选 {key}，{range}。让它重新实际调用 file_bytes 核对 {SOURCE} 的字节数，即使已有历史答案也要重新读。等结论返回。若分支出错禁止重试。"
        );
        let log = ask(lab, root, &mut events, request).await;
        let parent = lab.window(root);
        let (spawn, dispatch) = parent_tool(&parent, &log, "spawn_agent");
        assert!(
            spawn.input.as_value()["context"].get(key).is_some(),
            "{spawn:?}"
        );
        let (_, waited) = parent_tool(&parent, &log, "wait_agent");
        let result = &waited["assignments"][0]["conclusion"];
        assert_eq!(result["kind"], "answer", "{waited}");
        let mut loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(dispatch["assignment_id"], loaded.assignment_id.to_string());
        assert_eq!(loaded.mode, PermissionMode::ReadOnly);
        assert!(loaded.tools.registry().get("backup_source").is_none());
        let window = lab.branch_window(loaded.id).await;
        let items = window.conversations();
        assert!(
            items.starts_with(prefix),
            "{key} 复制了错误的历史范围，预期 {} 项，实得 {} 项",
            prefix.len(),
            items.len()
        );
        let ConversationItem::User(added) = &items[prefix.len()] else {
            panic!("委托前有额外历史")
        };
        assert_eq!(added.prompt.id, loaded.assignment_id);
        assert_eq!(added.prompt.trust, TrustLevel::External);
        assert_eq!(added.prompt.text_content(), spawn.input.as_value()["task"]);
        let trace = check_answer(&mut loaded, &window, result).await;
        let (call, read) = exchange(&window, "file_bytes");
        verify_call(&trace, call, read);
        assert_eq!(read.text_content(), bytes);
        assert!(answer(&window).contains(&bytes));
    }
    let received = reports.events.len();
    let question = format!(
        "请新建一位 builtin/explore，历史范围必须用 through_prompt 截止到用户输入 {start}，让它查文件大小。等它返回，若失败只转述原始错误，禁止换范围或重试。"
    );
    let log = ask(lab, root, &mut events, question).await;
    let parent = lab.window(root);
    let (spawn, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(
        spawn.input.as_value()["context"]["through_prompt"],
        start.to_string()
    );
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let job = &waited["assignments"][0];
    assert_eq!(job["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(job["conclusion"]["kind"], "failed", "{waited}");
    assert!(
        job["conclusion"]["problem"]["reason"]
            .as_str()
            .unwrap()
            .contains(&MailError::SharedAnswer(start, end).to_string()),
        "{waited}"
    );
    assert!(reports.loaded.try_recv().is_err());
    assert_eq!(received, reports.events.len());
    events
}
