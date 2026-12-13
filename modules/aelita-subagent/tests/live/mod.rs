//! 只给根会话发送用户消息。派遣、等待和读取文件的参数全部来自模型输出。
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_events::{Event, LoopOutcome, ObservationReceiver, StreamEvent, ToolCall};
use aelita_permission::{PermissionMode, SubagentInteraction, SubagentPermissionSpec};
use aelita_session::Receipt;
use aelita_subagent::{Authority, Followup, Message, Origin, ResultKind, Spawn, Wait};
use aelita_types::basic_types::ToolUse;
use aelita_types::context::{Context, ConversationItem, ToolResultItem};
use aelita_types::id::{PromptId, SessionId};
use aelita_types::prompt::{Prompt, TrustLevel};
use serde::Deserialize;
use serde_json::Value;
use tokio::time::timeout;

use crate::host::{self, FIRST, SECOND, Sampling};
use crate::libraries;
use crate::support::{self, EXPLORE, Lab, Reports, roles};

mod history;
mod lifecycle;
mod models;
mod permissions;
mod timing;

const MODEL_WAIT: Duration = Duration::from_secs(120);

/// 关停期间仍由宿主接收根会话的最终事件。
async fn finish(lab: Lab, mut events: ObservationReceiver) {
    lab.finish().await;
    let Some(Event::SessionClosed(closed)) = events.recv().await else {
        panic!("根会话没有正常关闭")
    };
    assert!(closed.message.is_none(), "{closed:?}");
}

fn waited_answer(parent: &Context, log: &[Event], dispatch: &Value, child: &Context) -> Value {
    let job = PromptId::deserialize(&dispatch["assignment_id"]).unwrap();
    let (call, waited) = parent_tool(parent, log, "wait_agent");
    let wait = Wait::deserialize(call.input.as_value()).unwrap();
    assert_eq!(wait.assignment_ids, [job]);
    assert_eq!(waited["reason"], "ready", "{waited}");
    let item = &waited["assignments"][0];
    assert_eq!(item["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(item["agent_id"], dispatch["agent_id"]);
    let result = &item["conclusion"];
    assert_eq!(result["kind"], "answer", "{result}");
    assert_eq!(result["answer"], answer(child));
    result["position"]["request_id"].clone()
}

fn result_for<'a>(window: &'a Context, call: &ToolUse) -> &'a ToolResultItem {
    window
        .conversations()
        .iter()
        .find_map(|item| {
            let ConversationItem::ToolResult(result) = item else {
                return None;
            };
            (result.tool_call_id == call.id).then_some(result)
        })
        .unwrap_or_else(|| panic!("{} 没有对应的落盘结果", call.name))
}

/// 只从助手的落盘消息查找调用，再用模型生成的 ID 查找这次调用提交的结果。
fn exchange<'a>(window: &'a Context, key: &str) -> (&'a ToolUse, &'a ToolResultItem) {
    let call = window
        .conversations()
        .iter()
        .rev()
        .find_map(|item| {
            let ConversationItem::Assistant(message) = item else {
                return None;
            };
            message.tool_uses().find(|call| call.name.as_str() == key)
        })
        .unwrap_or_else(|| panic!("助手没有调用 {key}，末条记录为 {:?}", window.last()));
    let result = result_for(window, call);
    assert!(
        !result.is_error,
        "{key} 参数 {} 执行失败，{}",
        call.input.as_value(),
        result.text_content()
    );
    (call, result)
}

fn answer(window: &Context) -> String {
    let Some(ConversationItem::Assistant(message)) = window.last() else {
        panic!("末条消息不是助手的回答")
    };
    assert!(!message.has_tool_uses());
    message.text_content()
}

/// 结论和引用的工具依据可以重复同一读数。每个读数都须完整且与磁盘一致。
fn check_byte_count(window: &Context, bytes: &str) {
    let body = answer(window);
    let mut numbers = body
        .split(|c: char| !c.is_ascii_digit() && c != ',')
        .map(|part| part.trim_matches(','))
        .filter(|part| !part.is_empty())
        .peekable();
    assert!(numbers.peek().is_some(), "没有报告字节数，{body}");
    for number in numbers {
        if number.contains(',') {
            let mut groups = number.split(',');
            assert!(groups.next().unwrap().len() <= 3, "{body}");
            assert!(groups.all(|group| group.len() == 3), "{body}");
        }
        assert_eq!(number.replace(',', ""), bytes, "{body}");
    }
}

/// 核对模型原始输出、执行事件与落盘结果，避免把启动请求当成成功执行。
fn parent_tool<'a>(window: &'a Context, log: &[Event], key: &str) -> (&'a ToolUse, Value) {
    let (call, result) = exchange(window, key);
    verify_call(log, call, result);
    (call, serde_json::from_str(&result.text_content()).unwrap())
}

fn verify_proposal(log: &[Event], prepare: &ToolCall) {
    let call = &prepare.call;
    assert!(
        log.iter().any(|event| {
            let Event::Sampler(sample) = event else {
                return false;
            };
            let Ok(StreamEvent::Message(message)) = &sample.envelope.outcome else {
                return false;
            };
            sample.envelope.request_id == prepare.position.request_id
                && message
                    .messages
                    .iter()
                    .any(|item| item.tool_uses().any(|entry| entry == call))
        }),
        "{} 缺少模型原始调用",
        call.name
    );
}

fn verify_call(log: &[Event], call: &ToolUse, result: &ToolResultItem) {
    let key = &call.name;
    let prepare = log
        .iter()
        .find_map(|event| {
            let Event::ToolCallPrepared(prepared) = event else {
                return None;
            };
            (prepared.call == *call).then_some(prepared)
        })
        .expect("未收到与模型调用相符的工具准备事件");
    verify_proposal(log, prepare);
    assert!(
        log.iter().any(|event| {
            let Event::ToolCallCompleted(done) = event else {
                return false;
            };
            done.position == prepare.position && done.result == *result
        }),
        "{key} 缺少匹配的完成事件，准备 {:?}，落盘 {:?}，观测 {:?}",
        prepare.position,
        result,
        log.iter()
            .filter_map(|event| {
                let Event::ToolCallCompleted(done) = event else {
                    return None;
                };
                Some(done)
            })
            .collect::<Vec<_>>()
    );
}

/// 同一轮可以并行派发，也可以被拒。按这次采样的调用 ID 取回所有结果。
fn calls<'a>(
    window: &'a Context,
    log: &'a [Event],
    key: &str,
) -> Vec<(&'a ToolUse, &'a ToolResultItem)> {
    let calls: Vec<_> = log
        .iter()
        .filter_map(|event| {
            let Event::ToolCallPrepared(prepared) = event else {
                return None;
            };
            if prepared.call.name.as_str() != key {
                return None;
            }
            let call = &prepared.call;
            let result = result_for(window, call);
            verify_call(log, call, result);
            Some((call, result))
        })
        .collect();
    assert!(
        !calls.is_empty(),
        "本轮没有调用 {key}，父模型回答为 {}",
        answer(window)
    );
    calls
}

fn output(result: &ToolResultItem) -> Value {
    assert!(!result.is_error, "{}", result.text_content());
    serde_json::from_str(&result.text_content()).unwrap()
}

fn denied(window: &Context, log: &[Event], key: &str, reason: &str) {
    for (_, result) in calls(window, log, key) {
        assert!(
            result.is_error && result.text_content().contains(reason),
            "{key} 返回 {}",
            result.text_content()
        );
    }
}

async fn scenario(test: impl AsyncFnOnce(&Lab, &mut Reports) -> ObservationReceiver) {
    run_live(Lab::new(Sampling::Live), test).await;
}

async fn run_live(
    (lab, driver, mut reports): (Lab, aelita_subagent::Driver, Reports),
    test: impl AsyncFnOnce(&Lab, &mut Reports) -> ObservationReceiver,
) {
    let run = async {
        let receiver = test(&lab, &mut reports).await;
        lab.factory.host.shutdown().await.unwrap();
        receiver
    };
    let (result, events) = timeout(4 * MODEL_WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .expect("真实模型验收超时");
    result.unwrap();
    finish(lab, events).await;
}

/// 用已提交的子会话和本次采样信封独立核对回答位置。
async fn check_answer(
    loaded: &mut support::Loaded,
    child: &Context,
    conclusion: &Value,
) -> Vec<Event> {
    let (log, end) = host::finished(&mut loaded.trace, MODEL_WAIT).await;
    let LoopOutcome::Natural(Some(position)) = end.outcome else {
        panic!("子模型没有给出最终回答，{:?}", end.outcome)
    };
    let raw = log
        .iter()
        .find_map(|event| {
            let Event::Sampler(sample) = event else {
                return None;
            };
            let Ok(StreamEvent::Message(message)) = &sample.envelope.outcome else {
                return None;
            };
            (sample.envelope.request_id == position.request_id)
                .then(|| &message.messages[position.message_index])
        })
        .expect("缺少子模型原始回答");
    assert_eq!(conclusion["kind"], "answer", "{conclusion}");
    assert_eq!(conclusion["answer"], raw.text_content());
    assert_eq!(conclusion["answer"], answer(child));
    assert_eq!(
        conclusion["position"]["request_id"],
        position.request_id.to_string()
    );
    assert_eq!(
        conclusion["position"]["message_index"],
        position.message_index
    );
    assert!(log.iter().any(|event| {
        let Event::AssistantCommitted(id) = event else {
            return false;
        };
        *id == position.request_id
    }));
    log
}

async fn ask(
    lab: &Lab,
    id: SessionId,
    events: &mut ObservationReceiver,
    task: impl Into<Arc<str>>,
) -> Vec<Event> {
    submit(lab, id, task).await;
    let (log, end) = host::finished(events, MODEL_WAIT).await;
    completed(log, end.outcome)
}

async fn submit(lab: &Lab, id: SessionId, task: impl Into<Arc<str>>) {
    let input = QueuedPrompt {
        prompt: Prompt::user_text(PromptId::now_v7(), host::now(), task),
        follow_up: FollowUpMode::Single,
    };
    let receipt = lab.manager.router().send_prompt(id, input).await.unwrap();
    assert_eq!(receipt, Receipt::Queued);
}

fn completed(log: Vec<Event>, outcome: LoopOutcome) -> Vec<Event> {
    let LoopOutcome::Natural(Some(position)) = outcome else {
        let calls = log
            .iter()
            .filter_map(|event| match event {
                Event::ToolCallPrepared(item) => {
                    Some(format!("{} {}", item.call.name, item.call.input.as_value()))
                }
                Event::ToolCallCompleted(item) => Some(item.result.text_content()),
                _ => None,
            })
            .collect::<Vec<_>>();
        panic!("父模型没有自然结束，{outcome:?}，实际调用 {calls:?}")
    };
    assert!(log.iter().any(|event| {
        let Event::AssistantCommitted(request) = event else {
            return false;
        };
        *request == position.request_id
    }));
    log
}

const SOURCE: &str = "src/lib.rs";

#[tokio::test]
#[ignore = "父模型委派只读代理，子模型读取真实文件，父模型等待并回答"]
async fn parent_delegates_and_uses_child_answer() {
    scenario(read_source).await;
}

#[expect(
    clippy::print_stdout,
    reason = "单项实跑时提供模型调用和会话标识，供用户核对"
)]
async fn read_source(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let config = support::config(lab.path(root), FIRST, Sampling::Live);
    let parent_model = config.run.window.model_id.clone();
    let (_, mut events) = lab.start_parent(root, lab.root(root), config).await;
    let path = SOURCE;
    let task = format!(
        "请委托内置的只读探索子代理，派遣时省略 model 字段以使用默认继承，在独立空窗口里只查 {path} 这一个文件有多少字节。要求用 file_bytes 实际读取。等它回复后，向我报告十进制字节数。"
    );
    let log = ask(lab, root, &mut events, task).await;
    let parent = lab.window(root);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    let spawn = Spawn::deserialize(call.input.as_value()).unwrap();
    assert_eq!(spawn.role, EXPLORE);
    assert!(
        spawn.model.is_none(),
        "模型实际派遣参数为 {}",
        call.input.as_value()
    );
    assert_eq!(dispatch["model_source"], "inherited");
    let id = SessionId::deserialize(&dispatch["agent_id"]).unwrap();
    let job = PromptId::deserialize(&dispatch["assignment_id"]).unwrap();
    let child = lab.window(id);
    let final_request = waited_answer(&parent, &log, &dispatch, &child);
    let mut loaded = reports.loaded.recv().await.unwrap();
    assert_eq!((loaded.id, loaded.assignment_id), (id, job));
    assert_eq!(loaded.model, parent_model);
    let notice = reports.notices.recv().await.unwrap();
    assert_eq!(
        (notice.parent_id, notice.agent_id, notice.assignment_id),
        (root, id, job)
    );
    assert_eq!(notice.kind, ResultKind::Answer);
    assert!(child.conversations().iter().any(|entry| {
        let ConversationItem::User(input) = entry else {
            return false;
        };
        input.prompt.id == job
            && input.prompt.text_content() == spawn.task
            && input.prompt.trust == TrustLevel::External
    }));
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let child_log =
        check_answer(&mut loaded, &child, &waited["assignments"][0]["conclusion"]).await;
    let (read, output) = exchange(&child, "file_bytes");
    verify_call(&child_log, read, output);
    assert_eq!(read.input.as_value()["path"], path);
    // 用磁盘元数据独立核对模型调用文件工具实际读出的字节数。
    let bytes = fs::metadata(libraries::root().join(path))
        .unwrap()
        .len()
        .to_string();
    assert_eq!(output.text_content(), bytes);
    println!(
        "父 Session {root}，模型 {parent_model}，用户请求 {task_text}，模型调用 {call_id} spawn_agent {params}，子 Session {id}，委托 {job}，子模型调用 {read_id} file_bytes {args}，实际读数 {bytes}，最终回答请求 {final_request}",
        task_text = parent
            .conversations()
            .iter()
            .find_map(|item| {
                let ConversationItem::User(user) = item else {
                    return None;
                };
                Some(user.prompt.text_content())
            })
            .unwrap(),
        call_id = call.id,
        params = call.input.as_value(),
        read_id = read.id,
        args = read.input.as_value()
    );
    check_byte_count(&child, &bytes);
    check_byte_count(&parent, &bytes);
    let count = reports.events.len();
    assert!(count >= 2, "缺少读取工具执行后的回答请求");
    for index in 1..=count {
        let (agent, Event::ModelRequestStarted(request)) = reports.events.try_recv().unwrap()
        else {
            panic!("缺少子模型请求")
        };
        assert_eq!(agent, id);
        assert_eq!(request.model_id, parent_model);
        if index == count {
            assert_eq!(final_request, request.request_id.to_string());
        }
    }
    events
}

#[tokio::test]
#[ignore = "真实备份审批挂起时，父模型补充、中断、查看、继续并终止子会话"]
async fn parent_controls_a_child_during_approval() {
    scenario(change_during_approval).await;
}

async fn change_during_approval(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let registration = permissions::interactive(lab, root);
    let config = support::config(lab.path(root), SECOND, Sampling::Live);
    let (_, mut events) = lab.start_parent(root, registration, config).await;
    let path = SOURCE;
    let backup = lab.directory.path().join("backup.rs");
    let task = format!(
        "用当前模型和空窗口，把实际备份 {path} 的任务交给一个内置通用子代理，使用它的源文件备份工具。派出后立即告诉我，先不用等它完成。"
    );
    let log = ask(lab, root, &mut events, task).await;
    let parent = lab.window(root);
    let (_, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    let agent = SessionId::deserialize(&dispatch["agent_id"]).unwrap();
    let job = PromptId::deserialize(&dispatch["assignment_id"]).unwrap();
    // 真实写入请求进入权限引擎后一直不批准，给用户留下介入机会。
    let approval = tokio::select! {
        request = reports.approvals.recv() => request.unwrap(),
        end = reports.notices.recv() => panic!("子任务没有请求备份审批就结束了，{end:?}"),
    };
    assert_eq!(approval.call.name.as_str(), "backup_source");
    assert_eq!(approval.call.input.as_value()["path"], path);
    assert!(!approval.respond_to.is_closed());
    assert!(!backup.exists());

    let change = format!(
        "给正在运行的子代理发一条补充消息，取消备份，不再写文件，改为只读取 {path} 的字节数。发完即返回，先不要等待。"
    );
    let log = ask(lab, root, &mut events, change).await;
    let parent = lab.window(root);
    let (call, sent) = parent_tool(&parent, &log, "send_message");
    let message = Message::deserialize(call.input.as_value()).unwrap();
    assert_eq!(message.assignment_id, job);
    assert_eq!(sent["status"], "queued");
    let supplement = PromptId::deserialize(&sent["prompt_id"]).unwrap();

    // 子会话仍在处理上一次工具审批，第一条补充尚未被领取。
    let log = ask(lab, root, &mut events, format!(
        "请再调用一次 send_message，追加一个独立要求，统计 {path} 的行数。若消息被拒绝则只转述错误，不要重试或等待。"
    )).await;
    let parent = lab.window(root);
    denied(&parent, &log, "send_message", "待确认补充");
    let attempts = calls(&parent, &log, "send_message");
    assert_eq!(attempts.len(), 1);
    let rejected = Message::deserialize(attempts[0].0.input.as_value()).unwrap();
    assert_eq!(rejected.assignment_id, job);
    assert_ne!(rejected.message, message.message);
    assert!(!approval.respond_to.is_closed());

    let log = ask(
        lab,
        root,
        &mut events,
        "现在中断刚才的委托，保留子代理以便稍后继续。",
    )
    .await;
    let (_, interrupted) = parent_tool(&lab.window(root), &log, "interrupt_agent");
    assert_eq!(interrupted["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(interrupted["receipt"], "applied");
    assert!(approval.respond_to.is_closed());
    let log = ask(
        lab,
        root,
        &mut events,
        "查询子代理列表，告诉我当前状态，先别继续。",
    )
    .await;
    let (_, listed) = parent_tool(&lab.window(root), &log, "list_agents");
    assert_eq!(listed[0]["agent_id"], dispatch["agent_id"]);
    assert_eq!(listed[0]["current"], dispatch["assignment_id"]);
    assert_eq!(listed[0]["phase"], "interrupted");

    let resume = ask(
        lab,
        root,
        &mut events,
        "继续刚才中断的同一份委托，等它完成后向我报告文件的十进制字节数。",
    );
    let log = tokio::select! {
        log = resume => log,
        request = reports.approvals.recv() => panic!("只读任务又发起审批，{:?}", request.unwrap().call.name),
    };
    let parent = lab.window(root);
    let (_, continued) = parent_tool(&parent, &log, "continue_agent");
    assert_eq!(continued["assignment_id"], dispatch["assignment_id"]);
    assert_eq!(continued["receipt"], "queued");
    let child = lab.window(agent);
    waited_answer(&parent, &log, &dispatch, &child);
    let inputs: Vec<_> = child
        .conversations()
        .iter()
        .filter_map(|entry| {
            let ConversationItem::User(input) = entry else {
                return None;
            };
            Some(&input.prompt)
        })
        .collect();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].id, job);
    assert_eq!(inputs[1].id, supplement);
    assert_eq!(inputs[1].text_content(), message.message);
    assert_ne!(inputs[1].text_content(), rejected.message);
    let (read, output) = exchange(&child, "file_bytes");
    assert_eq!(read.input.as_value()["path"], path);
    let bytes = fs::metadata(libraries::root().join(path))
        .unwrap()
        .len()
        .to_string();
    assert_eq!(output.text_content(), bytes);
    check_byte_count(&parent, &bytes);
    let log = ask(
        lab,
        root,
        &mut events,
        "现在终止这位已经完成工作的子代理，关闭它的会话。",
    )
    .await;
    let (_, closed) = parent_tool(&lab.window(root), &log, "terminate_agent");
    assert_eq!(closed, dispatch["agent_id"]);
    assert!(lab.manager.get(agent).await.unwrap().is_none());
    assert!(!backup.exists());
    events
}

#[tokio::test]
#[ignore = "父模型点名另一模型，空闲卸载后由父模型续派给同一子会话"]
async fn parent_selects_model_and_reuses_dormant_child() {
    scenario(reuse_after_eviction).await;
}

async fn reuse_after_eviction(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let config = support::config(lab.path(root), SECOND, Sampling::Live);
    let alternate = lab.window_spec(root, FIRST);
    assert_ne!(config.run.window.model_id, alternate.model_id);
    let (_, mut events) = lab.start_parent(root, lab.root(root), config).await;
    let mut lifecycle = lab.manager.subscribe();
    let question = format!(
        "请委托内置通用子代理在空白窗口用模型 {} 回答以下问题，等它完成后转告我答案。\n{}",
        alternate.model_id,
        support::text(FIRST)
    );
    let log = ask(lab, root, &mut events, question).await;
    let parent = lab.window(root);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    let spawn = Spawn::deserialize(call.input.as_value()).unwrap();
    assert_eq!(spawn.model.as_deref(), Some(alternate.model_id.as_str()));
    assert_eq!(dispatch["model_source"], "explicit");
    assert_eq!(dispatch["model_id"], alternate.model_id.as_str());
    let id = SessionId::deserialize(&dispatch["agent_id"]).unwrap();
    let initial = lab.window(id);
    let first = waited_answer(&parent, &log, &dispatch, &initial);
    for window in [&parent, &initial] {
        let body = answer(window);
        assert!(
            body.to_lowercase().contains("paris") || body.contains("巴黎"),
            "{body}"
        );
    }
    crate::wait_for_eviction(&mut lifecycle, id).await;
    assert!(lab.manager.get_online(id).await.unwrap().is_none());

    // 下一条用户消息没有会话 ID，子会话也只能从保留的历史取回上题答案。
    let followup = format!(
        "请让刚才那位子代理继续回答下面的问题，并让它一起返回上题的城市名。等它完成后转告我两项答案。\n{}",
        support::text("text_verbosity")
    );
    let log = ask(lab, root, &mut events, followup).await;
    let parent = lab.window(root);
    let (call, next) = parent_tool(&parent, &log, "followup_task");
    let follow = Followup::deserialize(call.input.as_value()).unwrap();
    assert_eq!(follow.agent_id, id);
    assert!(!follow.task.to_lowercase().contains("paris") && !follow.task.contains("巴黎"));
    assert_eq!(next["agent_id"], dispatch["agent_id"]);
    assert_ne!(next["assignment_id"], dispatch["assignment_id"]);
    let restored = lab.window(id);
    assert!(
        restored
            .conversations()
            .starts_with(initial.conversations())
    );
    let second = waited_answer(&parent, &log, &next, &restored);
    assert_ne!(first, second);
    for window in [&parent, &restored] {
        let body = answer(window);
        assert!(
            body.to_lowercase().contains("paris") || body.contains("巴黎"),
            "{body}"
        );
        assert!(body.contains('4') || body.contains('四'), "{body}");
    }
    for request in [first, second] {
        let (agent, Event::ModelRequestStarted(sent)) = reports.events.recv().await.unwrap() else {
            panic!("缺少子会话采样事件")
        };
        assert_eq!(agent, id);
        assert_eq!(sent.model_id, alternate.model_id);
        assert_eq!(sent.protocol, alternate.protocol);
        assert_eq!(request, sent.request_id.to_string());
    }
    crate::wait_for_eviction(&mut lifecycle, id).await;
    events
}

#[tokio::test]
#[ignore = "父、子模型逐层委派，宿主在孙会话开始采样后终止整棵子树"]
async fn nested_delegation_and_host_termination() {
    scenario(nested).await;
}

async fn nested(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let [mut role, mut explore, _] = roles();
    role.allowed_children.insert(EXPLORE.to_owned());
    role.allowed_models = Some([lab.window_spec(root, SECOND).model_id.as_str().to_owned()].into());
    role.permission.allowed_tools = Some(["spawn_agent", "wait_agent"].map(libraries::name).into());
    // 让角色自身允许继续向下派遣，验证深度上限确实移除了下一级入口。
    explore.allowed_children.insert(EXPLORE.to_owned());
    explore.permission.allowed_tools = role.permission.allowed_tools.clone();
    let registration = lab.root_with_roles(root, [role, explore]);
    let config = support::config(lab.path(root), FIRST, Sampling::Live);
    let selected = lab.window_spec(root, SECOND);
    let (_, mut events) = lab.start_parent(root, registration, config).await;
    let task = format!(
        "请交给 builtin/general 子代理，必须明确指定模型 {}，并要求它再用 spawn_agent 委托 builtin/explore 子代理解决这个问题，第二级省略模型选项。两级都用独立空窗口，等结果返回。若任务被终止就停止。问题是『{}』",
        selected.model_id,
        support::text(host::FIRST)
    );
    let stop = async {
        let direct = reports.loaded.recv().await.unwrap();
        assert_eq!(direct.role.as_ref(), "builtin/general");
        assert_eq!(direct.model, selected.model_id);
        assert!(direct.tools.registry().get("spawn_agent").is_some());
        let nested = reports.loaded.recv().await.unwrap();
        assert_eq!(nested.role.as_ref(), EXPLORE);
        assert_eq!(nested.model, direct.model);
        assert!(nested.tools.registry().get("spawn_agent").is_none());
        assert!(nested.tools.registry().get("backup_source").is_none());
        loop {
            let (id, Event::ModelRequestStarted(sent)) = reports.events.recv().await.unwrap()
            else {
                panic!("缺少子会话的请求事件")
            };
            assert_eq!(sent.model_id, selected.model_id);
            assert_eq!(sent.protocol, selected.protocol);
            if id == nested.id {
                break;
            }
            assert_eq!(id, direct.id);
        }
        // 撤销根授权是宿主操作，实际派遣与嵌套工具调用均由模型产生。
        lab.factory.host.revoke(root).await.unwrap();
        for agent in [&nested, &direct] {
            assert!(lab.manager.get(agent.id).await.unwrap().is_none());
            let completed = reports.notices.recv().await.unwrap();
            assert_eq!(
                (completed.agent_id, completed.assignment_id),
                (agent.id, agent.assignment_id)
            );
            assert_eq!(completed.kind, ResultKind::Terminated);
        }
        (direct, nested)
    };
    let (log, (direct, nested)) = tokio::join!(ask(lab, root, &mut events, task), stop);
    let parent = lab.window(root);
    let (_, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(dispatch["model_source"], "explicit");
    assert_eq!(dispatch["model_id"], selected.model_id.as_str());
    assert_eq!(dispatch["assignment_id"], direct.assignment_id.to_string());
    let child = lab.window(direct.id);
    let (call, output) = exchange(&child, "spawn_agent");
    let sub = Spawn::deserialize(call.input.as_value()).unwrap();
    assert_eq!(sub.role, EXPLORE);
    assert!(sub.model.is_none());
    let receipt: Value = serde_json::from_str(&output.text_content()).unwrap();
    assert_eq!(receipt["assignment_id"], nested.assignment_id.to_string());
    assert_eq!(receipt["agent_id"], nested.id.to_string());
    assert_eq!(receipt["model_source"], "inherited");
    let grandchild = lab.window(nested.id);
    assert!(grandchild.conversations().iter().any(|entry| {
        let ConversationItem::User(input) = entry else {
            return false;
        };
        input.prompt.id == nested.assignment_id && input.prompt.text_content() == sub.task
    }));
    events
}
