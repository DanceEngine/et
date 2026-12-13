//! 以真实用户确认、采样、审批和退出事件确定操作顺序。
use super::*;
use crate::support::GENERAL;
use aelita_types::id::RequestId;
use tokio::sync::mpsc;

#[tokio::test]
#[ignore = "真实子模型只返回空白时，父模型收到无回答结论"]
async fn no_visible_answer() {
    scenario(blank).await;
}

async fn blank(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let [mut role, _, _] = roles();
    role.permission.allowed_tools = Some(Default::default());
    role.instructions = Arc::from(
        "你是逐行过滤器，只原样输出满足筛选条件的行。没有符合条件的行时，只输出一个空格，不提供解释、标记、引号或代码块。",
    );
    let config = support::config(lab.path(id), FIRST, Sampling::Live);
    let (_, mut events) = lab
        .start_parent(id, lab.root_with_roles(id, [role]), config)
        .await;
    let line = include_str!("../../Cargo.toml").lines().next().unwrap();
    assert!(!line.starts_with("ERROR"));
    let log = ask(lab,id,&mut events,format!(
        "委托一位 builtin/general 子代理，指定模型 {}，用独立空窗口过滤输入，只输出以 ERROR 开头的原始行，输入只有一行：{line}。无匹配时只输出一个空格。请等待并转述本次委托的结束类型，禁止重试。",lab.window_spec(id,SECOND).model_id
    )).await;
    let parent = lab.window(id);
    let (_, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    let (_, wait) = parent_tool(&parent, &log, "wait_agent");
    let mut child = reports.loaded.recv().await.unwrap();
    let (trace, end) = host::finished(&mut child.trace, MODEL_WAIT).await;
    let LoopOutcome::Natural(None) = end.outcome else {
        panic!(
            "模型没有自然返回空白，实际 {:?}，父模型收到 {wait}",
            end.outcome
        )
    };
    let (_, Event::ModelRequestStarted(request)) = reports.events.recv().await.unwrap() else {
        panic!("无采样请求")
    };
    assert!(trace.iter().any(|e| {
        let Event::Sampler(sample) = e else {
            return false;
        };
        let Ok(StreamEvent::Message(message)) = &sample.envelope.outcome else {
            return false;
        };
        sample.envelope.request_id == request.request_id
            && message
                .messages
                .iter()
                .all(|m| m.text_content().trim().is_empty())
    }));
    let item = status(&wait, &dispatch);
    assert_eq!(item["conclusion"]["kind"], "no_answer");
    assert!(item["conclusion"]["answer"].is_null() && item["conclusion"]["position"].is_null());
    assert_eq!(
        reports.notices.recv().await.unwrap().kind,
        ResultKind::NoAnswer
    );
    events
}

#[tokio::test]
#[ignore = "首次领取前中断，确认后父模型继续原委托，首信只执行一次"]
async fn interrupt_before_input() {
    let (tx, mut requests) = mpsc::channel(1);
    let setup = Lab::with_confirmation(Sampling::Live, Lab::limits(), None, Some((GENERAL, tx)));
    run_live(setup, async move |lab, reports| {
        let id = SessionId::now_v7();
        let config = support::config(lab.path(id), FIRST, Sampling::Live);
        let (_, mut events) = lab.start_parent(id, lab.root(id), config).await;
        let log = ask(
            lab,
            id,
            &mut events,
            format!(
                "派一位 builtin/general 用独立空窗口回答问题。先只报告派遣结果，别等待。问题是 {}",
                support::text(FIRST)
            ),
        )
        .await;
        let (_, dispatch) = parent_tool(&lab.window(id), &log, "spawn_agent");
        let mut child = reports.loaded.recv().await.unwrap();
        let confirm = requests.recv().await.unwrap();
        assert_eq!(confirm.session, child.id);
        assert_eq!(dispatch["assignment_id"], child.assignment_id.to_string());
        let log = ask(
            lab,
            id,
            &mut events,
            "现在请中断这份委托，只调用中断工具，保留会话，不等待。",
        )
        .await;
        let (_, receipt) = parent_tool(&lab.window(id), &log, "interrupt_agent");
        assert_eq!(receipt["assignment_id"], dispatch["assignment_id"]);
        assert_eq!(receipt["receipt"], "applied");
        confirm.approve.send(()).unwrap();
        let (trace, end) = host::finished(&mut child.trace, MODEL_WAIT).await;
        let LoopOutcome::Interrupted(_) = end.outcome else {
            panic!("{end:?}")
        };
        for event in trace {
            let Event::AgentLoopStarted(_) = event else {
                panic!("首次领取前出现 {event:?}")
            };
        }
        assert!(reports.events.try_recv().is_err());
        let log = ask(
            lab,
            id,
            &mut events,
            "现在继续原委托，等它答完并转述结论。不要新建任务。",
        )
        .await;
        let parent = lab.window(id);
        let (_, resumed) = parent_tool(&parent, &log, "continue_agent");
        assert_eq!(resumed["assignment_id"], dispatch["assignment_id"]);
        assert_eq!(resumed["receipt"], "queued");
        let window = lab.window(child.id);
        waited_answer(&parent, &log, &dispatch, &window);
        let (_, wait) = parent_tool(&parent, &log, "wait_agent");
        let trace = check_answer(&mut child, &window, &wait["assignments"][0]["conclusion"]).await;
        let prompts: Vec<_> = trace
            .iter()
            .filter_map(|e| {
                let Event::PromptAdded(p) = e else {
                    return None;
                };
                Some(p.item.prompt.id)
            })
            .collect();
        assert_eq!(prompts, [child.assignment_id]);
        assert_eq!(reports.events.len(), 1);
        assert!(reports.loaded.try_recv().is_err());
        events
    })
    .await;
}

fn status<'a>(result: &'a Value, dispatch: &Value) -> &'a Value {
    result["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["assignment_id"] == dispatch["assignment_id"])
        .unwrap_or_else(|| panic!("查询遗漏委托 {dispatch}，实际 {result}"))
}

#[tokio::test]
#[ignore = "父模型在本地子模型采样中补充要求，以实际写入顺序和回答位置核对"]
async fn steer_during_sampling() {
    sampling_case(steer).await;
}

async fn sampling_case(
    test: impl AsyncFnOnce(&Lab, &mut Reports, StartReceiver) -> ObservationReceiver,
) {
    let (tx, rx) = mpsc::channel(1);
    let setup = Lab::with_confirmation(Sampling::Live, Lab::limits(), None, Some((GENERAL, tx)));
    run_live(setup, async move |lab, reports| {
        test(lab, reports, rx).await
    })
    .await;
}

type StartReceiver = mpsc::Receiver<support::StartRequest>;

/// 等子模型的第一次请求确实开始，再向父会话提交下一条用户要求。
async fn long_task(
    lab: &Lab,
    reports: &mut Reports,
    id: SessionId,
    events: &mut ObservationReceiver,
    mut approvals: StartReceiver,
) -> (support::Loaded, Value, RequestId) {
    let local = lab.window_spec(id, FIRST);
    let log = ask(lab,id,events,format!(
        "请派一位 builtin/general 子代理，指定模型 {}，用空窗口完成这件事：直接撰写一篇 1800 字左右的中文技术指南，详细说明 Rust 异步任务的取消和资源回收，包含实际示例，不使用任何工具。只派遣，派出后立即返回委托编号，别等待。",local.model_id
    )).await;
    let (_, dispatch) = parent_tool(&lab.window(id), &log, "spawn_agent");
    let loaded = reports.loaded.recv().await.unwrap();
    let approval = approvals.recv().await.unwrap();
    assert_eq!(approval.session, loaded.id);
    approval.approve.send(()).unwrap();
    let (agent, Event::ModelRequestStarted(sent)) = reports.events.recv().await.unwrap() else {
        panic!("子模型没有开始请求")
    };
    assert_eq!(agent, loaded.id);
    assert_eq!(loaded.id.to_string(), dispatch["agent_id"]);
    assert_eq!(sent.model_id, lab.window_spec(id, FIRST).model_id);
    assert!(
        reports.notices.try_recv().is_err(),
        "子代理已结束，未覆盖采样中操作"
    );
    (loaded, dispatch, sent.request_id)
}

async fn steer(lab: &Lab, reports: &mut Reports, approvals: StartReceiver) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let config = support::config(lab.path(id), SECOND, Sampling::Live);
    let (_, mut events) = lab.start_parent(id, lab.root(id), config).await;
    let (mut child, dispatch, request) = long_task(lab, reports, id, &mut events, approvals).await;
    let log = ask(lab,id,&mut events,format!(
        "立即通过 send_message 给这份委托加一个最终要求：指南之后另作答，最后一条消息只写以下问题的答案，不要复述指南。问题是『{}』。发信后等待原委托完成，转述最后的答案。",support::text(FIRST)
    )).await;
    let parent = lab.window(id);
    let (call, sent) = parent_tool(&parent, &log, "send_message");
    assert_eq!(sent["status"], "queued");
    assert_eq!(
        call.input.as_value()["assignment_id"],
        dispatch["assignment_id"]
    );
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let item = status(&waited, &dispatch);
    assert!(item["pending_message"].is_null());
    assert_eq!(item["rejected"].as_array().unwrap().len(), 0);
    let result = &item["conclusion"];
    assert_eq!(result["kind"], "answer", "{waited}");
    let window = lab.window(child.id);
    let mut inputs = Vec::new();
    let mut commits = Vec::new();
    let mut observed = None;
    while observed.is_none() {
        let (trace, end) = host::finished(&mut child.trace, MODEL_WAIT).await;
        for event in trace {
            match event {
                Event::PromptAdded(p) => {
                    assert_eq!(p.item.prompt.trust, TrustLevel::External);
                    if p.item.prompt.id != child.assignment_id {
                        assert_eq!(
                            p.item.prompt.text_content(),
                            call.input.as_value()["message"]
                        );
                    }
                    inputs.push(p.item.prompt.id.to_string());
                }
                Event::AssistantCommitted(id) => commits.push(id),
                _ => continue,
            }
        }
        let LoopOutcome::Natural(Some(position)) = end.outcome else {
            panic!("{end:?}")
        };
        if inputs.len() == 2 {
            observed = Some(position);
        }
    }
    assert_eq!(
        inputs,
        [
            child.assignment_id.to_string(),
            sent["prompt_id"].as_str().unwrap().to_owned()
        ]
    );
    let position = observed.unwrap();
    assert_eq!(commits, [request, position.request_id]);
    assert_ne!(request, position.request_id);
    assert_eq!(
        result["position"]["request_id"],
        position.request_id.to_string()
    );
    assert_eq!(result["position"]["message_index"], position.message_index);
    let saved = window.conversations();
    let [
        ConversationItem::User(_),
        ConversationItem::Assistant(old),
        ConversationItem::User(_),
        ConversationItem::Assistant(last),
    ] = saved
    else {
        panic!("实际历史不含两次输入与回答，共 {} 项", saved.len())
    };
    assert_ne!(old.text_content(), last.text_content());
    assert_eq!(result["answer"], last.text_content());
    let text = last.text_content();
    assert!(
        text.contains("巴黎") || text.to_lowercase().contains("paris"),
        "{text}"
    );
    let done = reports.notices.recv().await.unwrap();
    assert_eq!(done.assignment_id, child.assignment_id);
    assert!(reports.notices.try_recv().is_err());
    let log = ask(lab,id,&mut events,"请对刚才的原委托再尝试一次 send_message，要求补充参考文献。若已经结束就转述拒绝原因，不要续派。").await;
    denied(&lab.window(id), &log, "send_message", "已结束");
    assert_eq!(lab.window(child.id).conversations(), saved);
    events
}

#[tokio::test]
#[ignore = "本地模型正在生成正文时，父模型中断并继续或收到会话的无待办原因"]
async fn interrupt_during_sampling() {
    sampling_case(interrupt).await;
}

async fn interrupt(
    lab: &Lab,
    reports: &mut Reports,
    approvals: StartReceiver,
) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let config = support::config(lab.path(id), SECOND, Sampling::Live);
    let (_, mut events) = lab.start_parent(id, lab.root(id), config).await;
    let (mut child, dispatch, _) = long_task(lab, reports, id, &mut events, approvals).await;
    let log = ask(
        lab,
        id,
        &mut events,
        "立即中断这份委托，只使用 interrupt_agent，不等待。",
    )
    .await;
    let (_, receipt) = parent_tool(&lab.window(id), &log, "interrupt_agent");
    assert_eq!(receipt["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(receipt["receipt"], "applied");
    let (trace, end) = host::finished(&mut child.trace, MODEL_WAIT).await;
    let LoopOutcome::Interrupted(_) = end.outcome else {
        panic!("{end:?}")
    };
    assert!(trace.iter().any(|e| {
        let Event::PromptAdded(p) = e else {
            return false;
        };
        p.item.prompt.id == child.assignment_id
    }));
    assert!(reports.notices.try_recv().is_err());
    assert!(
        !lab.window(child.id).has_pending_history(),
        "该次中断保留了待办，未覆盖无待办路径"
    );
    let log = ask(
        lab,
        id,
        &mut events,
        "现在只使用一次 continue_agent 尝试继续同一份委托，告诉我原始回执。如有错误不得重试。",
    )
    .await;
    let parent = lab.window(id);

    denied(
        &parent,
        &log,
        "continue_agent",
        &aelita_session::MailError::NoPendingHistory.to_string(),
    );
    assert!(reports.events.try_recv().is_err());
    assert!(reports.loaded.try_recv().is_err());
    events
}

#[tokio::test]
#[ignore = "先完成的回答可晚查，等待超时不取消，再查同时得到迟到的模型错误和原答案"]
async fn late_wait_and_old_interrupt() {
    const PLAN: &str = "builtin/plan";
    let (tx, requests) = mpsc::channel(1);
    let setup = Lab::with_confirmation(Sampling::Live, Lab::limits(), Some(PLAN), Some((PLAN, tx)));
    run_live(setup, async move |lab, reports| {
        late_wait(lab, reports, requests).await
    })
    .await;
}

async fn late_wait(
    lab: &Lab,
    reports: &mut Reports,
    mut requests: StartReceiver,
) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let config = support::config(lab.path(id), FIRST, Sampling::Live);
    let (_, mut events) = lab.start_parent(id, lab.root(id), config).await;
    let mut lifecycle = lab.manager.subscribe();
    let log = ask(
        lab,
        id,
        &mut events,
        format!("先派甲 builtin/plan 研究如何统计 {SOURCE} 字节数，空窗口。只派遣甲，别等待。"),
    )
    .await;
    let (_, a) = parent_tool(&lab.window(id), &log, "spawn_agent");
    let confirm = requests.recv().await.unwrap();
    let mut first = reports.loaded.recv().await.unwrap();
    assert_eq!(first.id, confirm.session);
    let log = ask(
        lab,
        id,
        &mut events,
        format!(
            "再派乙 builtin/explore 用空窗口实际读取 {SOURCE} 字节数，直接报告派遣结果，别等待。"
        ),
    )
    .await;
    let (_, b) = parent_tool(&lab.window(id), &log, "spawn_agent");
    let mut second = reports.loaded.recv().await.unwrap();
    let early = reports.notices.recv().await.unwrap();
    assert_eq!(early.agent_id, second.id);
    assert_eq!(early.kind, ResultKind::Answer);
    crate::wait_for_eviction(&mut lifecycle, second.id).await;
    assert!(events.try_recv().is_err(), "完成通知意外唤醒父模型");
    let log = ask(lab,id,&mut events,"把甲和乙两份委托一起查询，一次 wait_agent，模式 any，最长等 10 秒。有一个完成就返回，不重试。").await;
    let parent = lab.window(id);
    let (call, any) = parent_tool(&parent, &log, "wait_agent");
    assert_eq!(call.input.as_value()["mode"], "any");
    assert_eq!(any["reason"], "ready");
    assert!(status(&any, &a)["conclusion"].is_null());
    let original = &status(&any, &b)["conclusion"];
    let saved = lab.window(second.id);
    check_answer(&mut second, &saved, original).await;
    let log = ask(
        lab,
        id,
        &mut events,
        "再把甲和乙放在一起等全部完成，一次 wait_agent，模式 all，限时 200 毫秒。超时就停止等待。",
    )
    .await;
    let parent = lab.window(id);
    let (call, all) = parent_tool(&parent, &log, "wait_agent");
    assert_eq!(call.input.as_value()["mode"], "all");
    assert_eq!(all["reason"], "timeout");
    assert!(status(&all, &a)["conclusion"].is_null());
    assert_eq!(&status(&all, &b)["conclusion"], original);
    confirm.approve.send(()).unwrap();
    let notice = reports.notices.recv().await.unwrap();
    assert_eq!(
        (notice.agent_id, notice.kind),
        (first.id, ResultKind::Failed)
    );
    let (_, end) = host::finished(&mut first.trace, MODEL_WAIT).await;
    let LoopOutcome::Failed(error) = end.outcome else {
        panic!("{end:?}")
    };
    let aelita_events::TurnFailure::Model(error) = error.as_ref() else {
        panic!("{error:?}")
    };
    assert!(events.try_recv().is_err(), "失败通知意外唤醒父模型");
    let log = ask(lab,id,&mut events,"甲和乙的最终结论都要保留。请在同一条回复里并行调用两次 wait_agent，每次都查询甲乙两项，模式 all，一次限时 1 秒，另一次 2 秒。").await;
    let parent = lab.window(id);
    let waits = calls(&parent, &log, "wait_agent");
    assert_eq!(waits.len(), 2);
    let positions: Vec<_> = log
        .iter()
        .filter_map(|e| {
            let Event::ToolCallPrepared(p) = e else {
                return None;
            };
            (p.call.name.as_str() == "wait_agent").then_some(p.position.request_id)
        })
        .collect();
    assert_eq!(positions[0], positions[1]);
    for (_, result) in waits {
        let both = output(result);
        assert_eq!(both["reason"], "ready");
        assert_eq!(&status(&both, &b)["conclusion"], original);
        let failure = &status(&both, &a)["conclusion"];
        assert_eq!(failure["kind"], "failed");
        assert_eq!(failure["problem"]["reason"], format!("{:?}", error.kind));
    }
    let log = ask(
        lab,
        id,
        &mut events,
        format!(
            "请复用乙的原会话发一份新委托，让它用 rust_lines 读取 {SOURCE} 行数。只发任务，不等待。"
        ),
    )
    .await;
    let (_, c) = parent_tool(&lab.window(id), &log, "followup_task");
    assert_eq!(b["agent_id"], c["agent_id"]);
    assert_ne!(b["assignment_id"], c["assignment_id"]);
    let log = ask(
        lab,
        id,
        &mut events,
        format!(
            "请尝试中断乙的旧委托 {}，只调用一次 interrupt_agent。不要处理新委托。",
            second.assignment_id
        ),
    )
    .await;
    denied(&lab.window(id), &log, "interrupt_agent", "已结束");
    let log = ask(
        lab,
        id,
        &mut events,
        "请一起查询乙的旧委托和新委托，等待两者全部完成，报告各自结论。",
    )
    .await;
    let (_, both) = parent_tool(&lab.window(id), &log, "wait_agent");
    assert_eq!(&status(&both, &b)["conclusion"], original);
    let mut restored = reports.loaded.recv().await.unwrap();
    assert_eq!(restored.id, second.id);
    let answer = &status(&both, &c)["conclusion"];
    check_answer(&mut restored, &lab.window(second.id), answer).await;
    let count = fs::read_to_string(libraries::root().join(SOURCE))
        .unwrap()
        .lines()
        .count();
    assert!(
        answer["answer"]
            .as_str()
            .unwrap()
            .contains(&count.to_string())
    );
    events
}
