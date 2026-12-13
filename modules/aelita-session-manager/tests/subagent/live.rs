//! 通过真实模型生成工具调用。逐条核对父子会话各自保存的输入、工具结果及身份。

use std::time::Duration;

use aelita_agent_loop::{FollowUpMode, QueuedPrompt};
use aelita_events::{
    AgentLoopFinished, Event, LoopOutcome, ObservationReceiver, SessionCloseReason,
    TurnInterruptReason,
};
use aelita_session::Receipt;
use aelita_types::basic_types::ToolUse;
use aelita_types::context::ToolResultItem;
use aelita_types::id::{PromptId, SessionId, TurnIndex};
use aelita_types::prompt::Prompt;
use aelita_types::protocol::Usage;
use serde::Deserialize;
use tokio::time::timeout;

use super::tools::{Message, Posted, REPLY, Reply, SEND, SPAWN, Spawn, TERMINATE, Target, UNLOAD};
use super::{Family, SessionState, busy, decode, received};
use crate::host::{FIRST, SECOND, Sampling, WAIT, finished, now, question};

const MODEL_WAIT: Duration = Duration::from_secs(120);

async fn natural(events: &mut ObservationReceiver) -> (Vec<Event>, AgentLoopFinished) {
    let (log, end) = finished(events, MODEL_WAIT).await;
    let LoopOutcome::Natural(Some(_)) = end.outcome else {
        panic!("模型未自然完成本次运行，{:?}", end.outcome)
    };
    (log, end)
}

/// 同一次运行只要求一个工具操作，按实际调用 ID 和执行位置核对成对的结果。
fn completed<'a>(log: &'a [Event], name: &str) -> (&'a ToolUse, &'a ToolResultItem) {
    let mut calls = log.iter().filter_map(|event| {
        let Event::ToolCallPrepared(call) = event else {
            return None;
        };
        Some(call)
    });
    let call = calls
        .next()
        .unwrap_or_else(|| panic!("缺少工具调用 {name}"));
    assert_eq!(call.call.name.as_str(), name);
    assert!(calls.next().is_none(), "模型重复或额外调用了工具");
    let result = log
        .iter()
        .find_map(|event| {
            let Event::ToolCallCompleted(end) = event else {
                return None;
            };
            (end.position == call.position).then_some(&end.result)
        })
        .expect("工具没有完成执行");
    assert_eq!(result.tool_call_id, call.call.id);
    (&call.call, result)
}

async fn instruct(
    family: &mut Family,
    parent_events: &mut ObservationReceiver,
    task: String,
) -> Vec<Event> {
    let prompt = Prompt::user_text(PromptId::now_v7(), now(), task);
    let input = QueuedPrompt {
        prompt,
        follow_up: FollowUpMode::Single,
    };
    let receipt = family
        .manager
        .router()
        .send_prompt(family.parent, input)
        .await
        .unwrap();
    assert_eq!(receipt, Receipt::Queued);
    let (log, _) = family.drive(natural(parent_events)).await;
    log
}

struct Exchange {
    events: Vec<Event>,
    answer: String,
    next_turn: TurnIndex,
    total_usage: Usage,
}

async fn exchange(
    family: &mut Family,
    parent_events: &mut ObservationReceiver,
    id: SessionId,
    question: &str,
) -> Exchange {
    let task =
        format!("调用 {SEND} 给子会话 {id} 发信。message 字段逐字使用下一行内容。\n{question}");
    let parent = instruct(family, parent_events, task).await;
    let (call, result) = completed(&parent, SEND);
    let mail = Message::deserialize(call.input.as_value()).unwrap();
    let sent: Posted = decode(result);
    assert_eq!(mail.session_id, id);
    assert_eq!(mail.message, question);
    let (child, end) = natural(family.children.get_mut(&id).unwrap()).await;
    let start = child
        .iter()
        .find_map(|event| {
            let Event::AgentLoopStarted(start) = event else {
                return None;
            };
            Some(start)
        })
        .expect("来信没有启动子会话运行");
    assert_eq!(start.trigger_prompt_id, Some(sent.prompt_id));
    let next_turn = TurnIndex::new(start.start_turn.into_inner() + end.turn_count);
    let (call, result) = completed(&child, REPLY);
    let reply = Reply::deserialize(call.input.as_value()).unwrap();
    let returned: Posted = decode(result);
    assert_ne!(sent.prompt_id, returned.prompt_id);
    assert_eq!(
        received(&family.host.window(id), sent.prompt_id),
        mail.message
    );

    // 回信可能赶上父会话的当前运行，也可能直接启动下一次运行。
    let received_reply = |event: &Event| {
        let Event::PromptAdded(item) = event else {
            return false;
        };
        item.item.prompt.id == returned.prompt_id
    };
    if !parent.iter().any(received_reply) {
        let (next, _) = family.drive(natural(parent_events)).await;
        assert!(next.iter().any(received_reply));
    }
    assert_eq!(
        received(&family.host.window(family.parent), returned.prompt_id),
        reply.message
    );
    assert!(!reply.message.trim().is_empty());
    Exchange {
        events: child,
        answer: reply.message,
        next_turn,
        total_usage: end.total_usage,
    }
}

fn assert_city(answer: &str) {
    assert!(
        answer.to_lowercase().contains("paris") || answer.contains("巴黎"),
        "未回传原问题的城市，{answer}"
    );
}

#[tokio::test]
#[ignore = "父子会话使用工作区配置的真实模型与工具执行器"]
async fn live_subagent_natural_stop_then_unload_then_terminate() {
    let (mut family, mut parent) = Family::start(Sampling::Live).await;
    let first = question(FIRST).prompt.text_content();
    let task =
        format!("我要委托子会话回答“{first}”。现在只调用 {SPAWN} 创建一个子会话，等我发信。");
    let log = instruct(&mut family, &mut parent, task).await;
    let target: Target = decode(completed(&log, SPAWN).1);
    let id = target.session_id;
    let initial = family.idle(id).await;

    let first_round = exchange(&mut family, &mut parent, id, &first).await;
    assert_city(&first_round.answer);
    let Some(Event::SessionInitialized(start)) = first_round.events.first() else {
        panic!("子会话未初始化")
    };
    assert_eq!(start.session_id, id);
    family.assert_online(id).await;
    assert!(!busy(&initial, id).await);
    assert!(!initial.input.is_closed());
    let original = family.host.window(id);

    // 正常完成后不发任何生命周期命令。再次来信必须复用原邮箱和历史。
    let second = question("text_verbosity").prompt.text_content();
    let second_round = exchange(&mut family, &mut parent, id, &second).await;
    let answer = &second_round.answer;
    assert!(
        answer.contains('4') || answer.contains('四'),
        "计算结果没有回传，{answer}"
    );
    assert!(!second_round.events.iter().any(|event| {
        let Event::SessionResumed(_) = event else {
            return false;
        };
        true
    }));
    let after_second = family.idle(id).await;
    assert!(after_second.input.same_channel(&initial.input));
    assert!(after_second.control.same_channel(&initial.control));
    let saved = family.host.window(id);
    assert!(saved.conversations().starts_with(original.conversations()));

    // 只有显式卸载会关闭旧邮箱并留下可唤醒登记。
    let task = format!("现在只调用 {UNLOAD} 卸载子会话 {id}，稍后我要继续发信。");
    let log = instruct(&mut family, &mut parent, task).await;
    let unloaded: Target = decode(completed(&log, UNLOAD).1);
    assert_eq!(unloaded.session_id, id);
    assert!(initial.input.is_closed() && initial.control.is_closed());
    let info = family.info(id).await;
    let SessionState::Dormant = info.state else {
        panic!("卸载后未保留休眠登记")
    };
    assert_eq!(info.record.next_turn, second_round.next_turn);
    assert_eq!(info.record.total_usage, second_round.total_usage);
    let third_round = exchange(
        &mut family,
        &mut parent,
        id,
        "根据我们前两轮的对话，回复第一轮问题的城市名和第二轮的计算结果。",
    )
    .await;
    let Some(Event::SessionResumed(resume)) = third_round.events.first() else {
        panic!("来信没有唤醒已卸载的子会话")
    };
    assert_eq!(resume.session.session_id, id);
    assert_eq!(resume.next_turn, info.record.next_turn);
    assert_eq!(resume.total_usage, info.record.total_usage);
    let current = family.idle(id).await;
    assert!(!current.input.same_channel(&initial.input));
    assert!(!current.control.same_channel(&initial.control));
    let answer = &third_round.answer;
    assert_city(answer);
    assert!(
        answer.contains('4') || answer.contains('四'),
        "未从历史取回计算结果，{answer}"
    );
    let restored = family.host.window(id);
    assert!(restored.conversations().starts_with(saved.conversations()));

    let task = format!("只调用 {TERMINATE} 终止子会话 {id}，撤销它的登记。");
    let log = instruct(&mut family, &mut parent, task).await;
    let ended: Target = decode(completed(&log, TERMINATE).1);
    assert_eq!(ended.session_id, id);
    assert!(current.input.is_closed() && current.control.is_closed());
    family.check_returned(id, &restored).await;
    family.shutdown().await;
}

/// 在子会话采样期间直接使用父工具。等待模型请求事件，避免用固定延时猜测运行进度。
#[tokio::test]
#[ignore = "启动真实模型请求，并在子会话忙碌时通过工具终止"]
async fn live_terminate_cancels_the_running_child_and_rejects_later_mail() {
    let (mut family, _parent_events) = Family::start(Sampling::Live).await;
    let target: Target = decode(&family.call(SPAWN, Spawn {}).await);
    let id = target.session_id;
    let initial = family.idle(id).await;
    let mail = Message {
        session_id: id,
        message: question(SECOND).prompt.text_content(),
    };
    let sent: Posted = decode(&family.call(SEND, mail).await);
    let events = family.children.get_mut(&id).unwrap();
    let request = timeout(WAIT, async {
        loop {
            let event = events.recv().await.unwrap();
            let Event::ModelRequestStarted(request) = event else {
                continue;
            };
            return request;
        }
    })
    .await
    .unwrap();
    assert!(busy(&initial, id).await);
    let ended: Target = decode(&family.call(TERMINATE, target).await);
    assert_eq!(ended.session_id, id);
    assert!(initial.input.is_closed() && initial.control.is_closed());

    let events = family.children.get_mut(&id).unwrap();
    let (log, end) = finished(events, WAIT).await;
    let LoopOutcome::Interrupted(TurnInterruptReason::Cancelled) = end.outcome else {
        panic!("运行中的任务未被终止，{:?}", end.outcome)
    };
    assert!(log.iter().any(|event| {
        let Event::ModelCancellationRequested(cancel) = event else {
            return false;
        };
        cancel.request_id == request.request_id
    }));
    let Some(Event::SessionClosed(closed)) = events.recv().await else {
        panic!("运行结束后缺少关闭事件")
    };
    assert_eq!(closed.reason, SessionCloseReason::UserClosed);
    assert!(family.host.window(family.parent).is_empty());
    let saved = family.host.window(id);
    assert_eq!(
        received(&saved, sent.prompt_id),
        question(SECOND).prompt.text_content()
    );
    family.check_returned(id, &saved).await;
    family.shutdown().await;
}
