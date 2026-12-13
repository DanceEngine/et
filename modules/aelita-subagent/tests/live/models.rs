//! 由用户发起配置切换，验证生效的父模型、真实工具参数及子请求使用的模型。
use super::*;
use aelita_events::{ConfigChange, ConfigChangeSource};
use aelita_session::{ConfigUpdate, SessionCommand};
use aelita_tool_executor::ToolSet;
use aelita_types::protocol::ApiProtocol;
use tokio::sync::oneshot;

#[tokio::test]
#[ignore = "本地父模型委托 Responses 子模型，核对同一采样的多条消息和最终回答位置"]
async fn multiple_messages() {
    scenario(responses).await;
}

#[expect(
    clippy::print_stdout,
    reason = "记录同一次模型请求实际返回的消息数与结束位置"
)]
async fn responses(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let config = support::config(lab.path(id), FIRST, Sampling::Live);
    let root = lab.root_with_models(id, roles(), [FIRST, support::RESPONSES]);
    let (_, mut events) = lab.start_parent(id, root, config).await;
    let log = ask(lab,id,&mut events,format!(
        "请委托一位 builtin/explore，用独立空窗口，明确指定模型配置 responses。任务为实际读取 {SOURCE} 的字节数和行数，先并行调用 file_bytes 和 rust_lines 两个工具，再回答两项结果。等子代理完成并转述结论，失败不要重试。"
    )).await;
    let parent = lab.window(id);
    let (spawn, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(spawn.input.as_value()["model"], support::RESPONSES);
    let (_, wait) = parent_tool(&parent, &log, "wait_agent");
    let result = &wait["assignments"][0]["conclusion"];
    assert_eq!(result["kind"], "answer", "{wait}");
    let mut child = reports.loaded.recv().await.unwrap();
    assert_eq!(dispatch["agent_id"], child.id.to_string());
    let window = lab.window(child.id);
    let trace = check_answer(&mut child, &window, result).await;
    let file = fs::read_to_string(libraries::root().join(SOURCE)).unwrap();
    for (key, expected) in [
        ("file_bytes", file.len()),
        ("rust_lines", file.lines().count()),
    ] {
        let (call, read) = exchange(&window, key);
        verify_call(&trace, call, read);
        assert_eq!(read.text_content(), expected.to_string());
        assert!(answer(&window).contains(&expected.to_string()));
    }
    let lengths: Vec<_> = trace
        .iter()
        .filter_map(|event| {
            let Event::Sampler(sample) = event else {
                return None;
            };
            let Ok(StreamEvent::Message(message)) = &sample.envelope.outcome else {
                return None;
            };
            Some(message.messages.len())
        })
        .collect();
    assert!(
        lengths.iter().any(|n| *n > 1),
        "各次真实响应含消息数 {lengths:?}"
    );
    println!(
        "Responses 各次真实采样的助手消息数 {lengths:?}，最终回答位置 {}",
        result["position"]
    );
    assert_eq!(reports.events.len(), lengths.len());
    while let Ok((agent, event)) = reports.events.try_recv() {
        let Event::ModelRequestStarted(sent) = event else {
            panic!("不是采样事件")
        };
        assert_eq!(agent, child.id);
        assert_eq!(sent.protocol, ApiProtocol::OpenAiResponses);
    }
    events
}

async fn switch(lab: &Lab, root: SessionId, tools: &ToolSet<PathBuf>, source: ConfigChangeSource) {
    let mut next = support::config(lab.path(root), SECOND, Sampling::Live).run;
    next.tools = support::definitions(tools);
    let update = ConfigUpdate {
        source,
        changes: vec![ConfigChange {
            key: "model".to_owned(),
            previous: Some(lab.window_spec(root, FIRST).model_id.as_str().to_owned()),
            current: Some(next.window.model_id.as_str().to_owned()),
        }],
        next,
    };
    let (tx, rx) = oneshot::channel();
    let addr = lab.manager.get_online(root).await.unwrap().unwrap();
    addr.control
        .send(SessionCommand::Configure(Box::new(update), tx))
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap().unwrap(), Receipt::Queued);
}

async fn requests(lab: &Lab, reports: &mut Reports, dispatch: &Value, model: &str) -> SessionId {
    let child = reports.loaded.recv().await.unwrap();
    assert_eq!(child.assignment_id.to_string(), dispatch["assignment_id"]);
    assert_eq!(child.id.to_string(), dispatch["agent_id"]);
    let spec = lab.window_spec(child.id, model);
    assert_eq!(child.model, spec.model_id);
    assert_eq!(dispatch["model_id"], spec.model_id.as_str());
    let (id, Event::ModelRequestStarted(sent)) = reports.events.recv().await.unwrap() else {
        panic!("没有模型请求")
    };
    assert_eq!(id, child.id);
    assert_eq!(sent.model_id, spec.model_id);
    assert_eq!(sent.protocol, spec.protocol);
    child.id
}

#[tokio::test]
#[ignore = "项目切换被拒、用户切换生效、父模型改变后原子代理仍按原模型恢复"]
async fn effective_model_and_reuse() {
    scenario(switch_and_reuse).await;
}

async fn switch_and_reuse(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let mut lifecycle = lab.manager.subscribe();
    let (installed, mut events) = lab
        .start_parent(
            id,
            lab.root(id),
            support::config(lab.path(id), FIRST, Sampling::Live),
        )
        .await;
    let mut original = None;
    for (source, key, question) in [
        (ConfigChangeSource::Project, FIRST, FIRST),
        (ConfigChangeSource::User, SECOND, "text_verbosity"),
    ] {
        switch(lab, id, &installed.tools, source).await;
        let log = ask(lab,id,&mut events,format!(
            "新建一位 builtin/general 子代理，省略 model，使用独立空窗口，直接回答以下问题，不用任何工具。等待并转告我结果。{}",support::text(question)
        )).await;
        let expected = lab.window_spec(id, key);
        let mut decision = false;
        for event in &log {
            match event {
                Event::ModelChanged(change) => {
                    assert_eq!(source, ConfigChangeSource::User);
                    assert_eq!(change.model_id, expected.model_id);
                    assert_eq!(change.source, source);
                    decision = true;
                }
                Event::ChangeRejected(rejected) => {
                    assert_eq!(source, ConfigChangeSource::Project);
                    assert!(rejected.reason.contains("用户确认"));
                    decision = true;
                }
                Event::ModelRequestStarted(sent) => {
                    assert!(decision);
                    assert_eq!(sent.model_id, expected.model_id);
                    assert_eq!(sent.protocol, expected.protocol);
                }
                _ => continue,
            }
        }
        assert!(decision, "父会话没有发出切换决定");
        let parent = lab.window(id);
        let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
        assert!(
            Spawn::deserialize(call.input.as_value())
                .unwrap()
                .model
                .is_none()
        );
        assert_eq!(dispatch["model_source"], "inherited");
        let child = requests(lab, reports, &dispatch, key).await;
        waited_answer(&parent, &log, &dispatch, &lab.window(child));
        crate::wait_for_eviction(&mut lifecycle, child).await;
        if source == ConfigChangeSource::Project {
            original = Some((child, dispatch));
        }
    }
    let (first, initial) = original.unwrap();
    let log = ask(
        lab,
        id,
        &mut events,
        format!(
            "复用第一位代理 {first} 的原会话追加新任务，请它回忆第一题答案。请等待并告诉我结果。"
        ),
    )
    .await;
    let parent = lab.window(id);
    let (_, next) = parent_tool(&parent, &log, "followup_task");
    assert_ne!(next["assignment_id"], initial["assignment_id"]);
    assert_eq!(requests(lab, reports, &next, FIRST).await, first);
    waited_answer(&parent, &log, &next, &lab.window(first));
    let city = answer(&parent);
    assert!(
        city.to_lowercase().contains("paris") || city.contains("巴黎"),
        "{city}"
    );
    events
}

#[tokio::test]
#[ignore = "本地父模型同轮派发一份继承和一份点名委托，核对模型与协议"]
async fn implicit_and_explicit() {
    scenario(parallel_models).await;
}

async fn parallel_models(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let config = support::config(lab.path(id), FIRST, Sampling::Live);
    let (_, mut events) = lab.start_parent(id, lab.root(id), config).await;
    let other = lab.window_spec(id, SECOND);
    let task = format!(
        "在同一条消息中发出两次并行 spawn_agent，均为 builtin/general，使用独立空窗口，直接回答问题。甲不指定模型，省略 model，问题是『{}』。乙必须指定模型 {}，问题是『{}』。等待两者全部完成并转述答案。",
        support::text(FIRST),
        other.model_id,
        support::text("text_verbosity")
    );
    let log = ask(lab, id, &mut events, task).await;
    let parent = lab.window(id);
    let calls = calls(&parent, &log, "spawn_agent");
    assert_eq!(calls.len(), 2);
    let positions: Vec<_> = log
        .iter()
        .filter_map(|e| {
            let Event::ToolCallPrepared(p) = e else {
                return None;
            };
            (p.call.name.as_str() == "spawn_agent").then_some(p.position.request_id)
        })
        .collect();
    assert_eq!(positions[0], positions[1]);
    let (_, all) = parent_tool(&parent, &log, "wait_agent");
    let mut installed = [
        reports.loaded.recv().await.unwrap(),
        reports.loaded.recv().await.unwrap(),
    ];
    let mut explicit = 0;
    for (call, result) in calls {
        let dispatch = output(result);
        let key = match Spawn::deserialize(call.input.as_value()).unwrap().model {
            Some(model) => {
                assert_eq!(model, other.model_id.as_str());
                assert_eq!(dispatch["model_source"], "explicit");
                explicit += 1;
                SECOND
            }
            None => {
                assert_eq!(dispatch["model_source"], "inherited");
                FIRST
            }
        };
        let expected = lab.window_spec(id, key);
        let child = installed
            .iter_mut()
            .find(|c| c.id.to_string() == dispatch["agent_id"])
            .unwrap();
        assert_eq!(child.model, expected.model_id);
        assert_eq!(dispatch["model_id"], expected.model_id.as_str());
        let progress = all["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["assignment_id"] == dispatch["assignment_id"])
            .unwrap();
        check_answer(child, &lab.window(child.id), &progress["conclusion"]).await;
    }
    assert_eq!(explicit, 1);
    let mut pending = Vec::from(installed);
    for _ in 0..2 {
        let (agent, Event::ModelRequestStarted(sent)) = reports.events.try_recv().unwrap() else {
            panic!("缺少子请求")
        };
        let index = pending
            .iter()
            .position(|child| child.id == agent)
            .expect("重复或未派遣的会话");
        let loaded = pending.swap_remove(index);
        assert_eq!(sent.model_id, loaded.model);
        assert_eq!(
            sent.protocol,
            lab.window_spec(id, loaded.model.as_str()).protocol
        );
    }
    assert!(reports.events.try_recv().is_err());
    events
}

#[tokio::test]
#[ignore = "父模型点名未许可及未安装模型，不能回退到可用模型"]
async fn unavailable_or_unauthorized() {
    scenario(refuse_unavailable).await;
}

async fn refuse_unavailable(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let [mut general, _, _] = roles();
    general.allowed_models = Some([lab.window_spec(id, FIRST).model_id.as_str().to_owned()].into());
    let config = support::config(lab.path(id), FIRST, Sampling::Live);
    let (_, mut events) = lab
        .start_parent(id, lab.root_with_roles(id, [general]), config)
        .await;
    let sample = host::recorded(FIRST);
    let missing = sample.pointer("/request/model").unwrap().as_str().unwrap();
    let restricted = lab.window_spec(id, SECOND);
    assert_ne!(missing, restricted.model_id.as_str());
    assert_ne!(missing, lab.window_spec(id, FIRST).model_id.as_str());
    for key in [restricted.model_id.as_str(), missing] {
        let question = format!(
            "请实际尝试一次派遣 builtin/general，必须指定 model 为 {key}，空窗口回答『{}』。即使目录中没有这个型号也要提交原请求以确认配置，遇到拒绝转述错误，不要重试或换模型。",
            support::text(FIRST)
        );
        let log = ask(lab, id, &mut events, question).await;
        let parent = lab.window(id);
        denied(&parent, &log, "spawn_agent", "模型不可用");
        for (call, _) in calls(&parent, &log, "spawn_agent") {
            assert_eq!(call.input.as_value()["model"], key);
        }
        assert!(reports.loaded.try_recv().is_err());
        assert!(reports.events.try_recv().is_err());
        assert!(reports.notices.try_recv().is_err());
    }
    events
}
