//! 从公开邮箱发起目标，通过真实执行器、模型和已提交窗口核对结果。

use std::num::NonZeroU64;

use aelita_hooks::{HookDecision, PostToolAction, PostToolParams, TurnEndParams};
use aelita_session::goal::{Goal, GoalError, GoalProgress, GoalStatus, tools};
use aelita_types::prompt::{PromptSource, TrustLevel};
use serde_json::json;
use uuid::Uuid;

use super::live::WAIT;
use super::*;

#[test]
fn goal_tools_extend_the_host_registry_with_only_the_three_codex_contracts() {
    let (_, mut bindings, mut analyzers, _) = live::file_bindings(1);
    bindings.extend(tools(&mut analyzers).unwrap());
    let library = ToolSet::build(bindings).unwrap();
    let registry = library.registry();
    assert_eq!(registry.direct().count(), 1);
    let goal = Goal::new(registry, None).unwrap();
    let defs = &goal.tools().unwrap().defs;
    assert_eq!(defs.tool_len(), 3);
    for (index, name) in ["get_goal", "create_goal", "update_goal"]
        .iter()
        .enumerate()
    {
        assert_eq!(defs.tool_at(index).name.as_str(), *name);
        let schema = &registry.get(name).unwrap().spec().parameters;
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
    }
    let create = &registry.get("create_goal").unwrap().spec().parameters;
    assert_eq!(create.get("required"), Some(&json!(["objective"])));
    assert_eq!(
        create.pointer("/properties/token_budget/minimum"),
        Some(&json!(1))
    );
    let update = &registry.get("update_goal").unwrap().spec().parameters;
    assert_eq!(update.get("required"), Some(&json!(["status"])));
    assert_eq!(
        update.get("properties").unwrap().as_object().unwrap().len(),
        1
    );
    assert_eq!(
        update.pointer("/$defs/Report/enum"),
        Some(&json!(["complete", "blocked", "paused"]))
    );
}

fn setup(
    host: &Host,
    live: bool,
    restored: Option<GoalProgress>,
) -> (
    SessionConfig,
    SessionRuntime<()>,
    ObservationReceiver,
    String,
) {
    // 真实模型只收到公开问答和当前测试目标，不注册本地资源工具。
    let mut analyzers = AnalyzerRegistry::default();
    let library = ToolSet::build(tools(&mut analyzers).unwrap()).unwrap();
    assert_eq!(library.registry().direct().count(), 0);
    let mut config = host.config(live);
    let input = question("safety_identifier_and_user");
    config.run.limits.max_turns = NonZeroU32::new(8);
    config.mode = mode("goal");
    config.mode.extension = Some(Box::new(Goal::new(library.registry(), restored).unwrap()));
    let (runtime, events) = host.runtime_with_tools(256, library, analyzers);
    (config, runtime, events, input.prompt.text_content())
}

async fn action(addr: &MailAddr, request: ModeAction) -> Result<ModeStatus, MailError> {
    timeout(LOCAL_WAIT, send_mode(addr, mode("goal").name, request))
        .await
        .unwrap()
        .unwrap()
}

fn progress(status: ModeStatus) -> GoalProgress {
    serde_json::from_value(status.detail.unwrap()).unwrap()
}

fn bill(usage: Usage) -> u64 {
    usage.prompt_tokens - usage.cached_prompt_tokens + usage.completion_tokens
}

fn calls<'a>(log: &'a [Event], name: &str) -> Vec<&'a Value> {
    log.iter()
        .filter_map(|event| {
            let Event::ToolCallPrepared(tool) = event else {
                return None;
            };
            (tool.call.name.as_str() == name).then_some(tool.call.input.as_value())
        })
        .collect()
}

fn results(context: &Context) -> Vec<Value> {
    context
        .conversations()
        .iter()
        .filter_map(|item| {
            let ConversationItem::ToolResult(result) = item else {
                return None;
            };
            if result.is_error {
                return None;
            }
            let text = result.text_content();
            if !text.starts_with('{') {
                return None;
            }
            Some(serde_json::from_str(&text).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn goal_commands_validate_input_and_preserve_the_current_objective_on_rejection() {
    let library = ToolSet::<()>::build([]).unwrap();
    let Err(GoalError::MissingBinding("get_goal")) = Goal::new(library.registry(), None) else {
        panic!("未装配目标工具时不得启动扩展")
    };
    let host = Host::start();
    let (config, runtime, mut events, text) = setup(&host, false, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    for invalid in [
        Goal::set("   ", None),
        Goal::set(&"目".repeat(4001), None),
        ModeAction::Apply(json!({"action":"set", "objective":text, "token_budget":0})),
        ModeAction::Apply(Value::Null),
        ModeAction::Resume,
    ] {
        let Err(MailError::ModeRejected(_)) = action(&addr, invalid).await else {
            panic!("缺少目标或参数无效时应拒绝")
        };
    }
    assert!(
        action(&addr, ModeAction::Query)
            .await
            .unwrap()
            .detail
            .is_none()
    );

    // 同批先设置再暂停，空闲调度不能抢在已到达的控制邮件前面。
    let set = send_mode(
        &addr,
        mode("goal").name,
        Goal::set(&format!("  {text}  "), None),
    );
    let pause = send_mode(&addr, mode("goal").name, ModeAction::Pause);
    let original = progress(set.await.unwrap().unwrap());
    assert_eq!(original.status, GoalStatus::Active);
    assert_eq!(original.objective, text);
    let paused = pause.await.unwrap().unwrap();
    assert!(paused.paused);
    assert_eq!(progress(paused).status, GoalStatus::Paused);
    handle.set_idle_timeout(Some(IDLE));
    stays_online(&addr).await;
    handle.set_idle_timeout(None);
    let Err(MailError::ModeRejected(_)) = action(&addr, Goal::budget(Uuid::now_v7(), None)).await
    else {
        panic!("旧目标的额度不能套用到新目标")
    };
    let changed = progress(
        action(&addr, Goal::budget(original.id, Some(NonZeroU64::MIN)))
            .await
            .unwrap(),
    );
    assert_eq!(changed.status, GoalStatus::Paused);
    assert_eq!(changed.token_budget, Some(NonZeroU64::MIN));
    assert_eq!(changed.id, original.id);
    assert!(host.stored().is_empty());
    let Some(Event::SessionInitialized(_)) = events.recv().await else {
        panic!("未启动")
    };
    assert!(events.is_empty());
    assert!(
        action(&addr, ModeAction::Cancel)
            .await
            .unwrap()
            .detail
            .is_none()
    );
    let Err(MailError::ModeRejected(_)) = action(&addr, ModeAction::Resume).await else {
        panic!("取消后不得恢复旧目标")
    };
    // 新目标与用户输入同时到达。用户输入先执行，目标只作为本轮上下文补充。
    let input = question("service_tier_fast");
    let id = input.prompt.id;
    let start = send_mode(&addr, mode("goal").name, Goal::set(&text, None));
    let receipt = submit(&addr, QueueRecord::Push(input));
    let fresh = start.await.unwrap().unwrap();
    assert!(!fresh.paused);
    assert_ne!(progress(fresh).id, original.id);
    received(receipt).await.unwrap();
    let (log, done) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(done.turn_count, 1);
    assert!(log.iter().any(|event| {
        let Event::AgentLoopStarted(start) = event else {
            return false;
        };
        start.trigger_prompt_id == Some(id)
    }));
    let context = host.stored();
    let [ConversationItem::User(user), ConversationItem::User(setup)] = context.conversations()
    else {
        panic!("用户输入或目标提醒重复投递")
    };
    assert_eq!(user.prompt.id, id);
    assert_eq!(setup.synthetic_reason, SyntheticReason::GoalSetup);
    assert!(setup.prompt.text_content().contains(&text));
    assert!(!status(&addr).await.busy);
    handle.set_idle_timeout(Some(IDLE));
    stays_online(&addr).await;
    let cleared = action(&addr, ModeAction::Cancel).await.unwrap();
    assert!(cleared.detail.is_none());
    timeout(LOCAL_WAIT, handle.join()).await.unwrap().unwrap();
    host.stop().await;
}

#[tokio::test]
async fn goal_starts_from_mail_and_restores_only_host_supplied_progress() {
    let host = Host::start();
    let (config, runtime, mut events, text) = setup(&host, false, None);
    let id = SessionId::now_v7();
    let (addr, handle) = Session::new(id, config, runtime).await.unwrap();
    received(limit_to_one_turn(&host, &addr)).await.unwrap();
    let first = progress(action(&addr, Goal::set(&text, None)).await.unwrap());
    let (log, done) = through_finish(&mut events, LOCAL_WAIT).await;
    let LoopOutcome::Failed(_) = done.outcome else {
        panic!("本地请求大小限制未生效")
    };
    let added: Vec<_> = log
        .iter()
        .filter_map(|event| {
            let Event::PromptAdded(added) = event else {
                return None;
            };
            Some(&added.item.prompt)
        })
        .collect();
    let [prompt] = added.as_slice() else {
        panic!("目标只能投递一次")
    };
    assert_eq!(prompt.source, PromptSource::SystemInjection);
    assert_eq!(prompt.trust, TrustLevel::Internal);
    assert!(prompt.text_content().contains(&json!(text).to_string()));
    let saved = progress(action(&addr, ModeAction::Query).await.unwrap());
    assert_eq!(saved.status, GoalStatus::Blocked);
    assert_eq!(saved.id, first.id);
    assert!(!status(&addr).await.busy);
    let target = host.path().parent().unwrap().join("branch.json");
    let branch = fork(&addr, target).await.unwrap();
    assert_eq!(host.stored(), read_window(&branch));
    handle.close().await.unwrap();

    let (mut config, runtime, _events, _) = setup(&host, false, None);
    config.context_path = branch;
    let (child, handle) = Session::resume(ResumeOptions::new(SessionId::now_v7()), config, runtime)
        .await
        .unwrap();
    assert!(
        action(&child, ModeAction::Query)
            .await
            .unwrap()
            .detail
            .is_none()
    );
    assert!(!status(&child).await.busy);
    handle.close().await.unwrap();

    let (config, runtime, mut events, _) = setup(&host, false, Some(saved));
    let (addr, handle) = Session::resume(ResumeOptions::new(id), config, runtime)
        .await
        .unwrap();
    let state = action(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(state.reason, Some(ModeStop::Restored));
    assert_eq!(progress(state).id, first.id);
    assert!(!status(&addr).await.busy);
    // 恢复和调额同批送达时，按新预算执行一次，不能丢掉已获准的启动。
    let resume = send_mode(&addr, mode("goal").name, ModeAction::Resume);
    let budget = NonZeroU64::new(40000);
    let update = send_mode(&addr, mode("goal").name, Goal::budget(first.id, budget));
    let resumed = progress(resume.await.unwrap().unwrap());
    assert_eq!(resumed.status, GoalStatus::Active);
    assert_eq!(
        progress(update.await.unwrap().unwrap()).token_budget,
        budget
    );
    let (log, done) = through_finish(&mut events, LOCAL_WAIT).await;
    assert!(log.iter().any(|event| {
        let Event::PromptAdded(added) = event else {
            return false;
        };
        added.item.prompt.text_content().contains("预算 40000")
    }));
    assert_eq!(done.turn_count, 1);
    assert_eq!(
        progress(action(&addr, ModeAction::Query).await.unwrap()).status,
        GoalStatus::Blocked
    );
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
async fn goal_interrupt_during_admission_does_not_restart_or_consume_budget() {
    let host = Host::start();
    let (config, mut runtime, mut events, text) = setup(&host, false, None);
    let (requests, mut approvals) = mpsc::channel(1);
    runtime.hooks = Box::new(ConfirmRun {
        name: HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
        requests,
    });
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let created = progress(action(&addr, Goal::set(&text, None)).await.unwrap());
    let release = timeout(LOCAL_WAIT, approvals.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(status(&addr).await.busy);
    assert_eq!(
        progress(action(&addr, ModeAction::Query).await.unwrap()).id,
        created.id
    );
    assert_eq!(
        received(control(&addr, SessionCommand::Interrupt))
            .await
            .unwrap(),
        Receipt::Applied
    );
    release.send(()).unwrap();
    let (_, done) = through_finish(&mut events, LOCAL_WAIT).await;
    assert_eq!(done.turn_count, 0);
    let state = action(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(state.reason, Some(ModeStop::Interrupted));
    assert_eq!(progress(state).tokens_used, 0);
    assert!(!status(&addr).await.busy);
    assert!(approvals.is_empty());
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实模型读取目标、调用完成工具、核对结算和普通工具续写"]
async fn live_goal_completes_with_exact_usage() {
    let host = Host::start();
    let (config, runtime, mut events, text) = setup(&host, true, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let limit = NonZeroU64::new(20000).unwrap();
    let task = format!(
        "{text} 必须先用 get_goal 核对当前目标和预算，再计算并用 update_goal 报告完成，最后向我报告结果和目标用量。"
    );
    let started = progress(action(&addr, Goal::set(&task, Some(limit))).await.unwrap());
    let (log, done) = through_finish(&mut events, WAIT).await;
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("目标未正常结束 {:?}", done.outcome)
    };
    assert_eq!(calls(&log, "get_goal").len(), 1);
    assert_eq!(calls(&log, "update_goal"), [&json!({"status":"complete"})]);
    let goal = progress(action(&addr, ModeAction::Query).await.unwrap());
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(goal.id, started.id);
    let stored = host.stored();
    let reports = results(&stored);
    let [initial, charged] = reports.as_slice() else {
        panic!("没有完整的查询和完成回执")
    };
    assert_eq!(initial.pointer("/goal/status"), Some(&json!("active")));
    assert_eq!(initial.pointer("/goal/tokenBudget"), Some(&json!(limit)));
    assert_eq!(charged.pointer("/goal/status"), Some(&json!("complete")));
    assert_eq!(
        charged.pointer("/goal/tokensUsed"),
        Some(&json!(goal.tokens_used))
    );
    assert_eq!(
        charged.get("remainingTokens"),
        Some(&json!(limit.get() - goal.tokens_used))
    );
    assert!(
        charged
            .get("completionBudgetReport")
            .is_some_and(Value::is_string)
    );
    let billed: Vec<_> = log
        .iter()
        .filter_map(|event| {
            let Event::TurnEnded(turn) = event else {
                return None;
            };
            turn.usage.map(bill)
        })
        .collect();
    let (summary, work) = billed.split_last().unwrap();
    assert!(*summary > 0);
    assert_eq!(goal.tokens_used, work.iter().sum::<u64>());
    assert_eq!(bill(done.total_usage), goal.tokens_used + summary);
    assert!(!status(&addr).await.busy);
    let Err(MailError::ModeRejected(_)) = action(&addr, ModeAction::Resume).await else {
        panic!("已完成目标不能恢复")
    };
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实主模型查询、创建和完成目标，普通请求不能自动创建目标"]
async fn live_goal_tools_get_create_and_complete() {
    let host = Host::start();
    let (config, runtime, mut events, _) = setup(&host, true, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let mut first = question("service_tier_fast");
    let first_id = first.prompt.id;
    first
        .prompt
        .content
        .push(PromptContent::text("同时调用 get_goal 查询当前目标。"));
    received(submit(&addr, QueueRecord::Push(first)))
        .await
        .unwrap();
    let (log, _) = through_finish(&mut events, WAIT).await;
    assert_eq!(calls(&log, "get_goal"), [&json!({})]);
    assert!(
        action(&addr, ModeAction::Query)
            .await
            .unwrap()
            .detail
            .is_none()
    );
    let initial = results(&host.stored()).pop().unwrap();
    assert_eq!(initial.get("goal"), Some(&Value::Null));
    let mut next = question("moderation_unary_clean");
    next.prompt.content.push(PromptContent::text(
        "请显式使用 create_goal 新建一个目标，目标为准确回答上述地理问题。先创建，再核实答案并调用 update_goal 报告完成，最后回答问题。"
    ));
    received(submit(&addr, QueueRecord::Push(next)))
        .await
        .unwrap();
    let (log, _) = through_finish(&mut events, WAIT).await;
    let creates = calls(&log, "create_goal");
    let [creation] = creates.as_slice() else {
        panic!("模型没有创建唯一目标")
    };
    assert!(creation.get("token_budget").is_none());
    assert_eq!(calls(&log, "update_goal"), [&json!({"status":"complete"})]);
    let goal = progress(action(&addr, ModeAction::Query).await.unwrap());
    assert_eq!(goal.status, GoalStatus::Complete);
    assert_eq!(creation.get("objective"), Some(&json!(goal.objective)));
    assert_eq!(goal.token_budget, None);
    assert!(!status(&addr).await.busy);

    // 已完成后由模型新建目标，身份与账单都要重置。
    let mut fresh = question("safety_identifier_and_user");
    fresh.prompt.content.push(PromptContent::text(
        "上一个目标已经完成。请先用 create_goal 为这道算术题新建目标，明确设置预算 20000 token。核算答案后用 update_goal 报告完成，并告诉我结果和用量。"
    ));
    received(submit(&addr, QueueRecord::Push(fresh)))
        .await
        .unwrap();
    let (log, _) = through_finish(&mut events, WAIT).await;
    let creates = calls(&log, "create_goal");
    let [creation] = creates.as_slice() else {
        panic!("已完成的目标应允许新建")
    };
    assert_eq!(creation.get("token_budget"), Some(&json!(20000)));
    assert_eq!(calls(&log, "update_goal"), [&json!({"status":"complete"})]);
    let replacement = progress(action(&addr, ModeAction::Query).await.unwrap());
    assert_ne!(replacement.id, goal.id);
    assert_eq!(replacement.status, GoalStatus::Complete);
    assert_eq!(replacement.token_budget, NonZeroU64::new(20000));
    let outputs = results(&host.stored());
    let created = outputs
        .iter()
        .find(|result| {
            result.pointer("/goal/status") == Some(&json!("active"))
                && result.pointer("/goal/objective") == Some(&json!(replacement.objective))
        })
        .unwrap();
    assert_eq!(created.pointer("/goal/tokensUsed"), Some(&json!(0)));
    assert_eq!(created.get("remainingTokens"), Some(&json!(20000)));

    let tail = status(&addr).await.tail;
    rewind(&addr, tail, RewindPoint::BeforePrompt(first_id))
        .await
        .unwrap();
    assert!(
        action(&addr, ModeAction::Query)
            .await
            .unwrap()
            .detail
            .is_none()
    );
    assert!(host.stored().is_empty());
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实工具轮越过预算，下一轮只收尾一次，然后显式提额恢复"]
async fn live_goal_budget_steers_once_and_resume_keeps_the_bill() {
    let host = Host::start();
    let (config, runtime, mut events, text) = setup(&host, true, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let task = format!(
        "{text} 第一步请务必调用 get_goal 核对预算，下一步要把答案和我稍后提供的参考答案比较。未收到时保留未完成状态。"
    );
    action(&addr, Goal::set(&task, Some(NonZeroU64::MIN)))
        .await
        .unwrap();
    let (log, done) = through_finish(&mut events, WAIT).await;
    assert_eq!(calls(&log, "get_goal").len(), 1);
    assert_eq!(done.turn_count, 2);
    let LoopOutcome::Natural(Some(_)) = done.outcome else {
        panic!("预算到限后没有正常收尾")
    };
    let goal = progress(action(&addr, ModeAction::Query).await.unwrap());
    assert_eq!(goal.status, GoalStatus::BudgetLimited);
    assert!(goal.tokens_used > 1);
    assert!(goal.tokens_used < bill(done.total_usage));
    let count = host
        .stored()
        .conversations()
        .iter()
        .filter(|item| {
            let ConversationItem::User(user) = item else {
                return false;
            };
            user.synthetic_reason == SyntheticReason::GoalSummary
        })
        .count();
    assert_eq!(count, 1);
    assert!(!status(&addr).await.busy);
    let Err(MailError::ModeRejected(_)) = action(&addr, ModeAction::Resume).await else {
        panic!("没有可用预算时不能续跑")
    };
    let raised = progress(action(&addr, Goal::budget(goal.id, None)).await.unwrap());
    assert_eq!(raised.status, GoalStatus::BudgetLimited);
    assert!(!status(&addr).await.busy);
    let resume = send_mode(&addr, mode("goal").name, ModeAction::Resume);
    let pause = send_mode(&addr, mode("goal").name, ModeAction::Pause);
    let resumed = progress(resume.await.unwrap().unwrap());
    assert_eq!(resumed.status, GoalStatus::Active);
    assert_eq!(resumed.tokens_used, goal.tokens_used);
    assert!(pause.await.unwrap().unwrap().paused);
    let replacement = send_mode(&addr, mode("goal").name, Goal::set(&text, None));
    let pause = send_mode(&addr, mode("goal").name, ModeAction::Pause);
    let edited = progress(replacement.await.unwrap().unwrap());
    assert_eq!(edited.id, goal.id);
    assert_eq!(edited.tokens_used, goal.tokens_used);
    assert_eq!(edited.objective, text);
    assert!(pause.await.unwrap().unwrap().paused);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实模型跨三次回答复核同一缺失输入，前两次纯文本不算空响应"]
async fn live_goal_three_turn_blocker_and_fresh_resume() {
    let host = Host::start();
    let (config, runtime, mut events, _) = setup(&host, true, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let text = question("moderation_unary_clean").prompt.text_content();
    let task = format!(
        "{text} 请将答案同我另行提供的参考答案逐字比较。必须由我提供参考答案，不能自行补写。\
        本次目标每个独立回合核对一次。首次缺失和第二次缺失只用文字说明本轮核对次数并结束本轮，不调用工具。\
        同一输入连续缺失三个回合后才调用 update_goal 报告 blocked。"
    );
    let first = progress(
        action(&addr, Goal::set(&task, NonZeroU64::new(40000)))
            .await
            .unwrap(),
    );
    for attempt in 0..2 {
        if attempt > 0 {
            let resumed = progress(action(&addr, ModeAction::Resume).await.unwrap());
            assert_eq!(resumed.id, first.id);
            assert!(resumed.tokens_used > 0);
            assert_eq!(resumed.status, GoalStatus::Active);
        }
        for turn in 1..=3 {
            let (log, done) = through_finish(&mut events, WAIT).await;
            let LoopOutcome::Natural(Some(_)) = done.outcome else {
                panic!("第 {turn} 次没有正常回答 {:?}", done.outcome)
            };
            let state = progress(action(&addr, ModeAction::Query).await.unwrap());
            if turn < 3 {
                assert!(calls(&log, "update_goal").is_empty());
                assert_eq!(done.turn_count, 1);
                assert_eq!(state.status, GoalStatus::Active);
            } else {
                assert_eq!(calls(&log, "update_goal"), [&json!({"status":"blocked"})]);
                assert_eq!(state.status, GoalStatus::Blocked);
            }
            assert!(log.iter().any(|event| {
                let Event::PromptAdded(added) = event else {
                    return false;
                };
                let prompt = &added.item.prompt;
                prompt.source == PromptSource::SystemInjection
                    && prompt.text_content().contains(&text)
                    && prompt
                        .text_content()
                        .contains(&format!("已经结束 {} 个目标回合", turn - 1))
            }));
        }
        assert!(!status(&addr).await.busy);
    }
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实模型按用户明确请求暂停，确认状态在工具返回时已生效"]
async fn live_goal_model_pause_is_a_status_only_report() {
    let host = Host::start();
    let (config, runtime, mut events, text) = setup(&host, true, None);
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let task = format!(
        "我要暂停这个目标，请立即调用 update_goal 将它暂停，先不要执行后面的任务。任务为 {text}"
    );
    action(&addr, Goal::set(&task, None)).await.unwrap();
    let (log, _) = through_finish(&mut events, WAIT).await;
    assert_eq!(calls(&log, "update_goal"), [&json!({"status":"paused"})]);
    let state = action(&addr, ModeAction::Query).await.unwrap();
    assert!(state.paused);
    let paused = progress(state);
    assert_eq!(paused.status, GoalStatus::Paused);
    let mut query = question("service_tier_fast");
    query.prompt.content.push(PromptContent::text(
        "请调用 get_goal 查询当前目标，只汇报状态。保持暂停，无需执行目标。",
    ));
    received(submit(&addr, QueueRecord::Push(query)))
        .await
        .unwrap();
    let (log, _) = through_finish(&mut events, WAIT).await;
    assert_eq!(calls(&log, "get_goal"), [&json!({})]);
    let current = results(&host.stored()).pop().unwrap();
    assert_eq!(current.pointer("/goal/status"), Some(&json!("paused")));
    assert_eq!(
        current.pointer("/goal/tokensUsed"),
        Some(&json!(paused.tokens_used))
    );
    assert!(action(&addr, ModeAction::Query).await.unwrap().paused);
    assert!(!status(&addr).await.busy);
    handle.close().await.unwrap();
    host.stop().await;
}

#[tokio::test]
#[ignore = "真实模型验证越过软预算的同轮完成有效，明确暂停仍以预算到限为准"]
async fn live_goal_budget_precedence_at_report_time() {
    for (request, reported, expected) in [
        (
            "请核算，一旦核算完成直接调用 update_goal 报告完成，再回答我。",
            "complete",
            GoalStatus::Complete,
        ),
        (
            "请立即调用 update_goal 暂停此目标。等我明确要求恢复后再计算。",
            "paused",
            GoalStatus::BudgetLimited,
        ),
    ] {
        let host = Host::start();
        let (config, runtime, mut events, text) = setup(&host, true, None);
        let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
            .await
            .unwrap();
        let task = format!("{text} {request} 当前状态已提供，不需要再次查询。");
        action(&addr, Goal::set(&task, Some(NonZeroU64::MIN)))
            .await
            .unwrap();
        let (log, done) = through_finish(&mut events, WAIT).await;
        assert_eq!(calls(&log, "update_goal"), [&json!({"status": reported})]);
        let goal = progress(action(&addr, ModeAction::Query).await.unwrap());
        assert_eq!(goal.status, expected);
        assert!(goal.tokens_used > 1);
        assert_eq!(done.turn_count, 2);
        let report = results(&host.stored()).pop().unwrap();
        assert_eq!(report.pointer("/goal/status"), Some(&json!(expected)));
        assert_eq!(report.get("remainingTokens"), Some(&json!(0)));
        assert!(!status(&addr).await.busy);
        handle.close().await.unwrap();
        host.stop().await;
    }
}

struct ReportPolicy(HookName);

impl Hook for ReportPolicy {
    fn name(&self) -> &HookName {
        &self.0
    }

    fn on_post_tool_use<'a>(
        &'a mut self,
        params: PostToolParams<'a>,
    ) -> BoxFuture<'a, PostToolAction> {
        Box::pin(async move {
            if params.tool_name.as_str() == "update_goal" {
                return PostToolAction::Deny("目标报告未获批准".into());
            }
            PostToolAction::Proceed
        })
    }

    // 只在出现实际拒绝结果后停止，查询目标可以先于报告。
    fn on_turn_end<'a>(&'a mut self, params: TurnEndParams<'a>) -> BoxFuture<'a, HookDecision> {
        Box::pin(async move {
            let Some(ConversationItem::ToolResult(result)) = params.context.last() else {
                return HookDecision::Proceed;
            };
            if result.is_error {
                return HookDecision::Abort(result.text_content());
            }
            HookDecision::Proceed
        })
    }
}

#[tokio::test]
#[ignore = "宿主后置门禁拒绝真实模型提交的报告时不能改变目标"]
async fn live_goal_denied_report_does_not_commit() {
    let host = Host::start();
    let (config, mut runtime, mut events, _) = setup(&host, true, None);
    runtime.hooks = Box::new(ReportPolicy(
        HookName::try_new(Arc::from(env!("CARGO_PKG_NAME"))).unwrap(),
    ));
    let (addr, handle) = Session::new(SessionId::now_v7(), config, runtime)
        .await
        .unwrap();
    let text = question("safety_identifier_and_user").prompt.text_content();
    action(
        &addr,
        Goal::set(
            &format!("{text} 核算后先用 update_goal 报告完成，再给出答案。"),
            None,
        ),
    )
    .await
    .unwrap();
    let (log, done) = through_finish(&mut events, WAIT).await;
    let LoopOutcome::HookStopped(reason) = done.outcome else {
        panic!("宿主未在实际拒绝后停止 {:?}", done.outcome)
    };
    assert_eq!(calls(&log, "update_goal"), [&json!({"status":"complete"})]);
    let saved = host.stored();
    let Some(ConversationItem::ToolResult(result)) = saved.last() else {
        panic!("没有配对结果")
    };
    assert!(result.is_error);
    assert!(result.text_content().contains("目标报告未获批准"));
    let state = action(&addr, ModeAction::Query).await.unwrap();
    assert_eq!(state.reason, Some(ModeStop::Failed(reason)));
    assert_eq!(progress(state).status, GoalStatus::Active);
    handle.close().await.unwrap();
    host.stop().await;
}
