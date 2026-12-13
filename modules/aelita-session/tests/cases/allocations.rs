//! 单线程运行真实 Session，计量邮箱调用方和 Actor 向系统分配器提交的请求。
//! 阻塞文件线程不在这个计量区间内。录制解析、样本准备和磁盘回读在计数区间外。

#[path = "../../../aelita-tools/tests/support/allocation.rs"]
#[expect(
    clippy::print_stdout,
    reason = "复用工具库的分配计数器，按测量区间输出次数和字节数"
)]
mod counter;

use aelita_session::goal::{Goal, tools};
use counter::Measurement;

use super::*;

#[tokio::test]
async fn goal_mail_allocations() {
    let host = Host::start();
    let mut analyzers = AnalyzerRegistry::default();
    let library = ToolSet::build(tools(&mut analyzers).unwrap()).unwrap();
    let mut config = host.config(false);
    config.mode.extension = Some(Box::new(Goal::new(library.registry(), None).unwrap()));
    let (runtime, mut events) = host.runtime_with_tools(8, library, analyzers);
    let start = Session::new(SessionId::now_v7(), config, runtime);
    println!(
        "Session={} RunConfig={} ConfigUpdate={} SessionCommand={} SessionMail={} Event={} ConversationItem={} new future={}",
        size_of::<Session>(),
        size_of::<RunConfig>(),
        size_of::<ConfigUpdate>(),
        size_of::<SessionCommand>(),
        size_of::<SessionMail>(),
        size_of::<Event>(),
        size_of::<ConversationItem>(),
        size_of_val(&start)
    );
    assert!(size_of::<SessionCommand>() < size_of::<ConfigUpdate>());
    let measured = Measurement::start();
    let (addr, handle) = start.await.unwrap();
    let Some(Event::SessionInitialized(_)) = events.recv().await else {
        panic!("未初始化")
    };
    measured.report("创建 Session");
    let text = question("safety_identifier_and_user").prompt.text_content();
    let name = mode("exec").name;
    let measured = Measurement::start();
    for _ in 0..128 {
        let start = send_mode(&addr, name.clone(), Goal::set(&text, None));
        let pause = send_mode(&addr, name.clone(), ModeAction::Pause);
        assert!(!start.await.unwrap().unwrap().paused);
        assert!(pause.await.unwrap().unwrap().paused);
    }
    let calls = measured.report("128 组设置目标后同批暂停");
    assert!(events.is_empty());
    assert!(host.stored().is_empty());
    let measured = Measurement::start();
    for _ in 0..128 {
        let status = send_mode(&addr, name.clone(), ModeAction::Query)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status
                .detail
                .as_ref()
                .unwrap()
                .get("objective")
                .and_then(Value::as_str),
            Some(text.as_str())
        );
    }
    measured.report("128 次查询目标");
    handle.close().await.unwrap();
    host.stop().await;
    assert!(calls < 128 * 32, "未交付的自动提示不应提前构造");
}

#[tokio::test]
async fn window_allocations() {
    let host = Host::start();
    let mut original = Context::new();
    let mut answers = Vec::with_capacity(32);
    // 每份录制只准备一次，复用同一内容时仍为输入和响应生成独立身份。
    let samples = [
        "web_search_options_user_location",
        "annotations_unary",
        "annotations_unary_non_ascii",
        "moderation_unary_clean",
    ]
    .map(|name| (question(name).prompt, answer(name, ResponseId::now_v7())));
    for (prompt, reply) in samples.iter().cycle().take(32) {
        let mut user = prompt.clone();
        user.id = PromptId::now_v7();
        let response_id = ResponseId::now_v7();
        let ConversationItem::Assistant(mut message) = reply.clone() else {
            panic!("录制中缺少助手回答")
        };
        message.response_id = response_id;
        answers.push(AnswerBoundary {
            first: user.id,
            last: user.id,
            response_id,
        });
        original.push(ConversationItem::User(UserItem::from_prompt(user)));
        original.push(ConversationItem::Assistant(message));
    }
    let file = serde_json::to_vec(&original).unwrap();
    println!("{} 条录制消息，窗口 {} 字节", original.len(), file.len());
    fs::write(host.path().as_path(), file).unwrap();
    let (addr, handle, mut events) = restore(&host, host.config(false), &answers).await;
    let point = answers.get(30).unwrap().last;
    let path = host.path().parent().unwrap().join("prefix.json");
    let request = ForkRequest::new(path, ForkRange::ThroughPrompt(point));
    let measured = Measurement::start();
    let path = branch(&addr, request).await.unwrap();
    let fork_calls = measured.report("保留 31 组的范围 Fork");
    original.truncate(62);
    let expected = serde_json::to_vec(&original).unwrap();
    assert_eq!(fs::read(path.as_path()).unwrap(), expected);
    let tail = status(&addr).await.tail;
    let measured = Measurement::start();
    let receipt = rewind(&addr, tail, RewindPoint::ThroughPrompt(point))
        .await
        .unwrap();
    let rewind_calls = measured.report("保留 31 组的回退");
    assert_eq!(receipt.removed, 2);
    assert_eq!(fs::read(host.path().as_path()).unwrap(), expected);
    let input = question("service_tier_fast");
    let inputs: Vec<_> = (0..8)
        .map(|_| {
            let mut prompt = input.prompt.clone();
            prompt.id = PromptId::now_v7();
            QueuedPrompt {
                prompt,
                follow_up: input.follow_up,
            }
        })
        .collect();
    let measured = Measurement::start();
    for input in inputs {
        received(submit(&addr, QueueRecord::Push(input)))
            .await
            .unwrap();
        let done = timeout(LOCAL_WAIT, async {
            loop {
                let Some(event) = events.recv().await else {
                    panic!("会话提前关闭")
                };
                let Event::AgentLoopFinished(done) = event else {
                    continue;
                };
                break done;
            }
        })
        .await
        .unwrap();
        let LoopOutcome::Failed(_) = done.outcome else {
            panic!("本地请求上限未生效")
        };
    }
    let saves = measured.report("8 次追加输入、采样前拒绝超限及保存活跃窗口");
    assert_eq!(host.stored().len(), 70);
    handle.close().await.unwrap();
    host.stop().await;
    // 同一窗口修复前请求分配 598 次，预留和复用编码空间后为 526 次。
    assert!(saves < 8 * 71, "每次保存不应从空缓冲区重新扩容");
    assert!(
        fork_calls < original.len() && rewind_calls < original.len(),
        "裁剪不应逐条克隆消息"
    );
}
