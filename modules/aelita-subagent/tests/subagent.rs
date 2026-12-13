//! 宿主接口、配置和生命周期用例。由模型发起工具调用的验收见 live 模块。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[allow(dead_code)]
#[path = "../../aelita-tools/tests/support/libraries.rs"]
mod descriptors;
#[allow(dead_code)]
#[path = "../../aelita-session-manager/tests/host/mod.rs"]
mod host;
#[allow(dead_code)]
#[path = "../../aelita-tool-executor/tests/support/libraries.rs"]
mod libraries;
mod live;
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aelita_events::{ConfigChange, ConfigChangeSource, Event};
use aelita_permission::{
    AnalyzerRegistry, PermissionAnswer, PermissionMode, SubagentInteraction, SubagentPermissionSpec,
};
use aelita_session::{ConfigUpdate, MailError, Receipt, SessionCommand, SessionError};
use aelita_session_manager::{LifecycleEvent, ManagerError, SessionState};
use aelita_subagent::*;
use aelita_tool_executor::ToolSet;
use aelita_types::context::{Context as Window, ConversationItem};
use aelita_types::id::{PromptId, SessionId};
use aelita_types::prompt::{Delivery, TrustLevel};
use tokio::sync::{broadcast, oneshot};
use tokio::time::timeout;

use host::{FIRST, SECOND, Sampling, WAIT};
use libraries::name;
use support::{EXPLORE, GENERAL, Lab, permission, roles, text};

fn spawn(role: &str, context: Context, model: Option<&str>) -> Spawn {
    Spawn {
        role: role.to_owned(),
        context,
        model: model.map(str::to_owned),
        task: text(FIRST),
    }
}

fn wait(assignment_ids: Vec<PromptId>, mode: WaitMode, timeout_ms: u64) -> Wait {
    Wait {
        assignment_ids,
        mode,
        timeout_ms,
    }
}

fn check_input(window: &Window, job: PromptId) {
    let mut inputs = window.conversations().iter().filter_map(|item| {
        let ConversationItem::User(user) = item else {
            return None;
        };
        (user.prompt.id == job).then_some(&user.prompt)
    });
    let input = inputs.next().unwrap();
    assert_eq!(input.text_content(), text(FIRST));
    assert_eq!(input.trust, TrustLevel::External);
    assert_eq!(input.delivery, Delivery::Steering);
    assert!(inputs.next().is_none());
}

#[tokio::test]
async fn host_routes_results_by_owner_and_request_model() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let root = SessionId::now_v7();
        let parent = lab.register(root, lab.root(root)).await;
        let other = SessionId::now_v7();
        let stranger = lab.register(other, lab.root(other)).await;
        let dispatch = parent
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        let first = dispatch.assignment_id;
        let id = dispatch.agent_id;
        assert_eq!(dispatch.model_source, ModelSource::Inherited);
        let second = parent
            .spawn_agent(spawn(EXPLORE, Context::Full, Some(FIRST)))
            .await
            .unwrap();
        assert_eq!(second.model_source, ModelSource::Explicit);
        assert_ne!(dispatch.model_id, second.model_id);
        let a = reports.loaded.recv().await.unwrap();
        let b = reports.loaded.recv().await.unwrap();
        assert_eq!(a.id, id);
        assert_eq!(a.role.as_ref(), GENERAL);
        assert_eq!(a.mode, PermissionMode::DontAsk);
        assert_eq!(a.tools.registry().iter().count(), 3);
        assert_eq!(b.id, second.agent_id);
        assert_eq!(b.model, second.model_id);
        assert_eq!(b.mode, PermissionMode::ReadOnly);
        assert_eq!(b.tools.registry().iter().count(), 2);
        assert!(b.tools.registry().get("backup_source").is_none());
        let ids = vec![second.assignment_id, first, first];
        assert!(
            stranger
                .wait_agent(wait(ids.clone(), WaitMode::Any, 0))
                .await
                .is_err()
        );
        let results = parent
            .wait_agent(wait(ids.clone(), WaitMode::All, 10000))
            .await
            .unwrap();
        assert_eq!(results.reason, WaitReason::Ready);
        assert_eq!(results.assignments.len(), 2);
        assert_eq!(
            results.assignments.first().unwrap().dispatch.assignment_id,
            second.assignment_id
        );
        for item in &results.assignments {
            let end = item.conclusion.as_ref().unwrap();
            assert_eq!(end.kind, ResultKind::Failed);
            let error = end.problem.as_ref().unwrap();
            assert_eq!(error.stage, Stage::Model);
            assert_eq!(error.reason, "ContextLength");
            assert!(end.answer.is_none());
        }
        let mut completed = Vec::new();
        for _ in 0..2 {
            let (child, event) = reports.events.recv().await.unwrap();
            let Event::ModelRequestStarted(request) = event else {
                panic!("缺少采样器提交前的请求事件")
            };
            assert_eq!(
                request.model_id,
                if child == id {
                    a.model.clone()
                } else {
                    b.model.clone()
                }
            );
            let notice = reports.notices.recv().await.unwrap();
            assert_eq!(notice.parent_id, root);
            assert_eq!(notice.kind, ResultKind::Failed);
            completed.push(notice.assignment_id);
        }
        assert!(completed.contains(&first) && completed.contains(&second.assignment_id));
        assert!(reports.notices.try_recv().is_err());
        check_input(&lab.window(id), first);
        let late = parent
            .wait_agent(wait(ids.clone(), WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(late.reason, WaitReason::Ready);
        assert_eq!(late.assignments.len(), 2);
        assert!(parent.interrupt_agent(first).await.is_err());
        assert!(
            parent
                .spawn_agent(spawn(EXPLORE, Context::Empty, Some("economy")))
                .await
                .is_err()
        );
        assert!(
            parent
                .spawn_agent(spawn(GENERAL, Context::LastTurns(NonZeroUsize::MIN), None))
                .await
                .is_err()
        );
        assert_eq!(parent.list_agents().await.unwrap().len(), 2);

        // 下架所有类型后重新绑定，仍需保留读取旧委托和控制子会话的工具。
        let empty = Arc::new(Catalog::new(BTreeMap::new()).unwrap());
        let rebound = lab.factory.host.replace_catalog(root, empty).await.unwrap();
        let client = rebound.bind(&lab.window_spec(root, SECOND));
        assert!(parent.list_agents().await.is_err());
        let tools: Arc<ToolSet<PathBuf>> =
            ToolSet::build(bind_tools(&client, &mut AnalyzerRegistry::default()).unwrap()).unwrap();
        assert!(tools.registry().get("spawn_agent").is_none());
        assert!(tools.registry().get("followup_task").is_none());
        assert!(tools.registry().get("list_agents").is_some());
        assert!(tools.registry().get("wait_agent").is_some());
        assert!(tools.registry().get("terminate_agent").is_some());
        let retained = client
            .wait_agent(wait(ids, WaitMode::All, 0))
            .await
            .unwrap();
        assert_eq!(retained.reason, WaitReason::Ready);
        assert_eq!(
            serde_json::to_value(retained.assignments).unwrap(),
            serde_json::to_value(late.assignments).unwrap()
        );
        lab.factory.host.revoke(root).await.unwrap();
        assert!(client.list_agents().await.is_err());
        assert!(parent.list_agents().await.is_err());
        assert!(lab.manager.get(id).await.unwrap().is_none());
        assert!(lab.manager.get(root).await.unwrap().is_some());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn inherit_model_from_the_effective_parent_batch() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let root = SessionId::now_v7();
        let parent = lab.register(root, lab.root(root)).await;
        let record = lab.manager.get(root).await.unwrap().unwrap().record;
        let next = support::config(record.context_path.clone(), FIRST, Sampling::Limited).run;
        let initial = lab.window_spec(root, SECOND).model_id;
        let changed = next.window.model_id.clone();
        let addr = lab.manager.get_online(root).await.unwrap().unwrap();
        let update = ConfigUpdate {
            source: ConfigChangeSource::User,
            changes: vec![ConfigChange {
                key: "model".into(),
                previous: Some(initial.as_str().to_owned()),
                current: Some(changed.as_str().to_owned()),
            }],
            next,
        };
        let (tx, rx) = oneshot::channel();
        addr.control
            .send(SessionCommand::Configure(Box::new(update), tx))
            .await
            .unwrap();
        assert_eq!(rx.await.unwrap().unwrap(), Receipt::Queued);
        let before = parent
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        assert_eq!(before.model_id, initial);
        lab.manager
            .router()
            .send_prompt(root, host::question(FIRST))
            .await
            .unwrap();
        let active = reports.batches.recv().await.unwrap();
        let after = active
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        assert_eq!(after.model_source, ModelSource::Inherited);
        assert_eq!(after.model_id, changed);
        let mut models = BTreeMap::from([
            (before.agent_id, before.model_id),
            (after.agent_id, after.model_id),
        ]);
        for _ in 0..2 {
            let (id, Event::ModelRequestStarted(request)) = reports.events.recv().await.unwrap()
            else {
                panic!("未记录子模型请求")
            };
            assert_eq!(models.remove(&id).unwrap(), request.model_id);
        }
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn incompatible_fork_stops_before_sampling() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let id = SessionId::now_v7();
        let root = lab.root(id);
        let path = root.directory.join(format!("{id}.json"));
        let mut config = support::config(path, SECOND, Sampling::Limited);
        config.run.window.compaction_hash = Some(Arc::from(
            host::recorded(SECOND)
                .pointer("/response/id")
                .unwrap()
                .as_str()
                .unwrap(),
        ));
        let client = lab.register_with_config(id, root, config).await;
        let dispatch = client
            .spawn_agent(spawn(EXPLORE, Context::Full, Some(FIRST)))
            .await
            .unwrap();
        let result = client
            .wait_agent(wait(vec![dispatch.assignment_id], WaitMode::All, 10000))
            .await
            .unwrap();
        assert_eq!(result.reason, WaitReason::Ready, "{result:?}");
        let end = result
            .assignments
            .first()
            .unwrap()
            .conclusion
            .as_ref()
            .unwrap();
        assert_eq!(end.kind, ResultKind::Failed);
        assert!(
            end.problem.as_ref().unwrap().reason.contains("便携摘要"),
            "{end:?}"
        );
        assert!(reports.events.try_recv().is_err());
        // 同一模型选择改用独立窗口仍能发起采样。
        let empty = client
            .spawn_agent(spawn(EXPLORE, Context::Empty, Some(FIRST)))
            .await
            .unwrap();
        assert_eq!(reports.events.recv().await.unwrap().0, empty.agent_id);
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn one_slot_and_history_boundary() {
    let (lab, driver, _reports) = Lab::new(Sampling::Limited);
    let run = async {
        let id = SessionId::now_v7();
        let mut root = lab.root(id);
        root.limits.active = 1;
        root.limits.results = 1;
        let mut general = roles().into_iter().next().unwrap();
        general.contexts.insert(History::LastTurns);
        Arc::get_mut(&mut root.catalog)
            .unwrap()
            .insert(
                Origin::User(PathBuf::from("general.md")),
                general,
                lab.factory.library.registry(),
            )
            .unwrap();
        let client = lab.register(id, root).await;
        let (left, right) = tokio::join!(
            client.spawn_agent(spawn(GENERAL, Context::Empty, None)),
            client.spawn_agent(spawn(GENERAL, Context::Empty, None))
        );
        let first = match (left, right) {
            (Ok(d), Err(Error::Limit(_))) | (Err(Error::Limit(_)), Ok(d)) => d,
            result => panic!("最后一个名额分配错误 {result:?}"),
        };
        let mut lifecycle = lab.manager.subscribe();
        if lab.manager.get(first.agent_id).await.unwrap().is_some() {
            loop {
                let LifecycleEvent::Removed(removed) = lifecycle.recv().await.unwrap() else {
                    continue;
                };
                if removed == first.agent_id {
                    break;
                }
            }
        }
        let failed = client
            .spawn_agent(spawn(
                "user/general",
                Context::LastTurns(NonZeroUsize::MIN),
                None,
            ))
            .await
            .unwrap();
        let result = client
            .wait_agent(wait(vec![failed.assignment_id], WaitMode::All, 10000))
            .await
            .unwrap();
        let end = result
            .assignments
            .first()
            .unwrap()
            .conclusion
            .as_ref()
            .unwrap();
        assert_eq!(end.problem.as_ref().unwrap().stage, Stage::Fork);
        assert!(lab.manager.get(failed.agent_id).await.unwrap().is_none());
        assert!(
            client
                .wait_agent(wait(vec![first.assignment_id], WaitMode::Any, 0))
                .await
                .is_err()
        );
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn installed_tools_and_custom_permissions_share_the_same_gate() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let id = SessionId::now_v7();
        let mut root = lab.root(id);
        root.limits.sessions = 16;
        let catalog = Arc::get_mut(&mut root.catalog).unwrap();
        let registry = lab.factory.library.registry();
        let directory = lab.directory.path().join(".aelita/agents");
        fs::create_dir_all(&directory).unwrap();
        let [read, lines, backup] = ["file_bytes", "rust_lines", "backup_source"].map(name);
        let cases = [
            (
                None,
                vec![],
                vec![read.clone(), lines.clone(), backup.clone()],
            ),
            (
                None,
                vec![backup.clone()],
                vec![read.clone(), lines.clone()],
            ),
            (
                Some(vec![read.clone(), lines.clone()]),
                vec![],
                vec![read.clone(), lines.clone()],
            ),
            (
                Some(vec![read.clone(), lines.clone()]),
                vec![lines.clone()],
                vec![read.clone()],
            ),
            (Some(vec![read.clone()]), vec![read.clone()], vec![]),
            (Some(vec![]), vec![], vec![]),
        ];
        let mut expected = Vec::new();
        for (index, (allowed, denied, tools)) in cases.into_iter().enumerate() {
            let mut def = roles().into_iter().next().unwrap();
            def.name = format!("{}-{index}", def.name);
            def.permission = SubagentPermissionSpec {
                allowed_tools: allowed.map(|v| v.into_iter().collect()),
                disallowed_tools: denied.into_iter().collect(),
                ..SubagentPermissionSpec::default()
            };
            let path = directory.join(format!("{}.md", def.name));
            let spec = serde_yaml::to_string(&def.permission).unwrap();
            let contents = format!(
                "---\nname: {}\ndescription: {}\npermission:\n  {}\n---\n{}",
                def.name,
                def.description,
                spec.trim_end().replace('\n', "\n  "),
                def.instructions
            );
            fs::write(&path, &contents).unwrap();
            let contents = fs::read_to_string(&path).unwrap();
            catalog
                .add_markdown(Origin::User(path.clone()), &contents, registry)
                .unwrap();
            if index == 0 {
                catalog
                    .add_markdown(Origin::TrustedProject(path.clone()), &contents, registry)
                    .unwrap();
                assert!(
                    catalog
                        .add_markdown(Origin::User(path.clone()), &contents, registry)
                        .is_err()
                );
            }
            if index == 5 {
                let error = catalog
                    .add_markdown(
                        Origin::User(path.clone()),
                        &contents.replace("allowed_tools:", "alowed_tools:"),
                        registry,
                    )
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("alowed_tools") && error.contains("general-5.md"),
                    "{error}"
                );
            }
            expected.push((def.name.clone(), tools));
            catalog.insert(Origin::Builtin, def, registry).unwrap();
        }
        let client = lab.register(id, root).await;
        for (role, expected) in expected {
            for source in ["builtin", "user"] {
                let role = format!("{source}/{role}");
                let dispatch = client
                    .spawn_agent(spawn(&role, Context::Empty, None))
                    .await
                    .unwrap();
                let loaded = reports.loaded.recv().await.unwrap();
                assert_eq!(loaded.role.as_ref(), role);
                assert_eq!(loaded.id, dispatch.agent_id);
                let tools = loaded.tools.registry();
                assert_eq!(tools.direct().count(), expected.len());
                for call in lab.factory.calls.iter() {
                    assert_eq!(
                        tools.get(call.name.as_str()).is_some(),
                        expected.contains(&call.name)
                    );
                    assert_eq!(
                        loaded.executable.contains(&call.name),
                        expected.contains(&call.name) && call.name != backup
                    );
                }
                let results = client
                    .wait_agent(wait(vec![dispatch.assignment_id], WaitMode::All, 10000))
                    .await
                    .unwrap();
                assert_eq!(results.reason, WaitReason::Ready);
            }
        }
        client
            .spawn_agent(spawn("project/general-0", Context::Empty, None))
            .await
            .unwrap();
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn aliases_resolve_before_narrowing() {
    let registry = descriptors::local_tools();
    let spec = SubagentPermissionSpec {
        allowed_tools: Some([name("file_bytes")].into()),
        disallowed_tools: [name("size")].into(),
        ..SubagentPermissionSpec::default()
    };
    let authority =
        Authority::new(&permission(), PermissionMode::Default, spec, &registry).unwrap();
    let unknown = SubagentPermissionSpec {
        allowed_tools: Some([name("backup_source")].into()),
        ..SubagentPermissionSpec::default()
    };
    assert!(Authority::new(&permission(), PermissionMode::Default, unknown, &registry).is_err());
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let id = SessionId::now_v7();
        let mut root = lab.root(id);
        root.authority = authority;
        let client = lab.register(id, root).await;
        let job = client
            .spawn_agent(spawn(EXPLORE, Context::Full, None))
            .await
            .unwrap();
        let loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(job.agent_id, loaded.id);
        assert_eq!(loaded.tools.registry().iter().count(), 0);
        assert!(loaded.executable.is_empty());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

async fn wait_for_eviction(lifecycle: &mut broadcast::Receiver<LifecycleEvent>, id: SessionId) {
    loop {
        let LifecycleEvent::StateChanged(evicted, SessionState::Dormant) =
            lifecycle.recv().await.unwrap()
        else {
            continue;
        };
        if evicted == id {
            break;
        }
    }
}

#[tokio::test]
#[ignore = "宿主直接派遣两个已配置的模型，验证自然结束、自动卸载和恢复"]
async fn host_live_answer_idle_followup_and_late_wait() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Live);
    let run = async {
        let root = SessionId::now_v7();
        let mut config = lab.root(root);
        let mut original_role = roles().into_iter().next().unwrap();
        original_role
            .permission
            .disallowed_tools
            .insert(name("backup_source"));
        Arc::get_mut(&mut config.catalog)
            .unwrap()
            .insert(
                Origin::User(PathBuf::from("general.md")),
                original_role,
                lab.factory.library.registry(),
            )
            .unwrap();
        let client = lab.register(root, config).await;
        let mut lifecycle = lab.manager.subscribe();
        let first = client
            .spawn_agent(spawn("user/general", Context::Empty, None))
            .await
            .unwrap();
        let id = first.agent_id;
        let a = first.assignment_id;
        let original = reports.loaded.recv().await.unwrap();
        let alternate = lab.window_spec(root, FIRST).model_id;
        let b = client
            .spawn_agent(spawn(EXPLORE, Context::Empty, Some(alternate.as_str())))
            .await
            .unwrap();
        assert_ne!(first.model_id, b.model_id);
        assert_eq!(b.model_id, alternate);
        let ids = vec![a, b.assignment_id];
        let early = client
            .wait_agent(wait(ids.clone(), WaitMode::Any, 90000))
            .await
            .unwrap();
        assert_eq!(early.reason, WaitReason::Ready);
        let end = client
            .wait_agent(wait(ids, WaitMode::All, 90000))
            .await
            .unwrap();
        let result = end.assignments.first().unwrap();
        assert_eq!(end.reason, WaitReason::Ready, "{result:?}");
        let other = end.assignments.last().unwrap();
        assert_eq!(other.dispatch.assignment_id, b.assignment_id);
        assert_eq!(
            other.conclusion.as_ref().unwrap().kind,
            ResultKind::Answer,
            "{other:?}"
        );
        let conclusion = result.conclusion.as_ref().expect("没有最终结论");
        assert_eq!(conclusion.kind, ResultKind::Answer, "{result:?}");
        let answer = conclusion.answer.as_ref().unwrap();
        assert!(
            answer.to_lowercase().contains("paris") || answer.contains("巴黎"),
            "{answer}"
        );
        assert!(conclusion.position.is_some());
        assert!(result.usage.total_tokens > 0);
        let window = lab.window(id);
        check_input(&window, a);
        assert!(
            window
                .conversations()
                .iter()
                .any(|item| item.text_content() == answer.as_ref())
        );
        wait_for_eviction(&mut lifecycle, id).await;
        assert!(lab.manager.get_online(id).await.unwrap().is_none());
        // 目录重装后，旧绑定失效。新的派发使用新定义，原会话恢复仍使用创建时的模型和定义。
        let mut replacement = lab.root(root).catalog;
        let mut role = roles().into_iter().next().unwrap();
        role.permission.allowed_tools = Some(Default::default());
        Arc::get_mut(&mut replacement)
            .unwrap()
            .insert(
                Origin::User(PathBuf::from("general.md")),
                role,
                lab.factory.library.registry(),
            )
            .unwrap();
        let updated = lab
            .factory
            .host
            .replace_catalog(root, replacement)
            .await
            .unwrap();
        assert!(client.list_agents().await.is_err());
        let client = updated.bind(&lab.window_spec(root, FIRST));
        let next = client
            .followup_task(Followup {
                agent_id: id,
                task: text(FIRST),
            })
            .await
            .unwrap();
        assert_eq!(id, next.agent_id);
        assert_eq!(next.model_id, first.model_id);
        assert_ne!(a, next.assignment_id);
        assert!(client.interrupt_agent(a).await.is_err());
        assert!(
            client
                .terminate_agent(Terminate {
                    agent_id: id,
                    expected_assignment_id: Some(a)
                })
                .await
                .is_err()
        );
        let late = client
            .wait_agent(wait(vec![a], WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(
            late.assignments
                .first()
                .unwrap()
                .conclusion
                .as_ref()
                .unwrap()
                .answer
                .as_ref()
                .unwrap(),
            answer
        );
        let resumed = client
            .wait_agent(wait(vec![next.assignment_id], WaitMode::All, 90000))
            .await
            .unwrap();
        assert_eq!(
            resumed
                .assignments
                .first()
                .unwrap()
                .conclusion
                .as_ref()
                .unwrap()
                .kind,
            ResultKind::Answer
        );
        // 同一登记第二次完成也应自动卸载，恢复后无须重新设置策略。
        wait_for_eviction(&mut lifecycle, id).await;
        assert!(lab.manager.get_online(id).await.unwrap().is_none());
        check_input(&lab.window(id), next.assignment_id);
        let _other = reports.loaded.recv().await.unwrap();
        let restored = reports.loaded.recv().await.unwrap();
        assert_eq!(original.id, restored.id);
        assert_eq!(original.model, restored.model);
        assert_eq!(original.mode, restored.mode);
        assert!(restored.tools.registry().get("backup_source").is_none());
        assert_eq!(restored.tools.registry().direct().count(), 2);
        assert_eq!(
            original.tools.registry().direct().count(),
            restored.tools.registry().direct().count()
        );
        let fresh = client
            .spawn_agent(spawn("user/general", Context::Empty, None))
            .await
            .unwrap();
        let loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(loaded.id, fresh.agent_id);
        assert_eq!(loaded.tools.registry().iter().count(), 0);
        assert_eq!(fresh.model_source, ModelSource::Inherited);
        assert_eq!(fresh.model_id, b.model_id);
        // 新目录已经停用 user/general。旧委托仍可查询，复用请求不得重新起用该类型。
        let parent = lab
            .factory
            .host
            .replace_catalog(root, lab.root(root).catalog)
            .await
            .unwrap();
        let client = parent.bind(&lab.window_spec(root, FIRST));
        let reuse = client
            .followup_task(Followup {
                agent_id: id,
                task: text(FIRST),
            })
            .await;
        let Err(Error::Denied(_)) = reuse else {
            panic!("停用类型仍能复用")
        };
        assert!(
            !client
                .list_agents()
                .await
                .unwrap()
                .iter()
                .find(|agent| agent.agent_id == id)
                .unwrap()
                .reusable
        );
        assert_eq!(
            client
                .wait_agent(wait(vec![a], WaitMode::Any, 0))
                .await
                .unwrap()
                .reason,
            WaitReason::Ready
        );
        client
            .terminate_agent(Terminate {
                agent_id: id,
                expected_assignment_id: None,
            })
            .await
            .unwrap();
        assert!(lab.manager.get(id).await.unwrap().is_none());
        let archived = client
            .wait_agent(wait(vec![a], WaitMode::Any, 0))
            .await
            .unwrap();
        assert!(!archived.assignments.first().unwrap().reusable);
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(200), async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn lost_observer_requires_a_decision_without_resending() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let root = SessionId::now_v7();
        let client = lab.register(root, lab.root(root)).await;
        // 实际消费任务在首次模型请求处失去接收方，后续运行事件不会到达协调器。
        reports.events.close();
        let dispatch = client
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        let job = dispatch.assignment_id;
        let result = client
            .wait_agent(wait(vec![job], WaitMode::All, 10000))
            .await
            .unwrap();
        assert_eq!(result.reason, WaitReason::NeedsAction, "{result:?}");
        let state = result.assignments.first().unwrap();
        assert_eq!(state.dispatch.phase, Phase::Uncertain);
        assert_eq!(state.issue.as_ref().unwrap().stage, Stage::Observation);
        assert!(!state.usage_complete && !state.reusable && state.conclusion.is_none());
        assert!(client.continue_agent(job).await.is_err());
        let closed = client
            .terminate_agent(Terminate {
                agent_id: dispatch.agent_id,
                expected_assignment_id: Some(job),
            })
            .await;
        // Session 也会发现真实观测端关闭。保留它的退出错误，已撤销的登记不能继续接单。
        let Err(Error::Manager(ManagerError::ExitFailed(error))) = closed else {
            panic!("未保留会话退出错误 {closed:?}")
        };
        let SessionError::ObserverClosed = error.as_ref() else {
            panic!("错误退出原因 {error:?}")
        };
        assert!(lab.manager.get(dispatch.agent_id).await.unwrap().is_none());
        let stopped = client
            .wait_agent(wait(vec![job], WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(
            stopped
                .assignments
                .first()
                .unwrap()
                .issue
                .as_ref()
                .unwrap()
                .stage,
            Stage::Close
        );
        check_input(&lab.window(dispatch.agent_id), job);
        assert_eq!(
            reports.notices.recv().await.unwrap().kind,
            ResultKind::Terminated
        );
        assert!(reports.notices.try_recv().is_err());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
#[ignore = "宿主在子模型运行时追加问题，核对等待正文与超出预算的晚查询"]
async fn host_live_steering_completes_before_archiving_the_answer() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Live);
    let run = async {
        let root = SessionId::now_v7();
        let mut config = lab.root(root);
        config.limits.answer_bytes = 0;
        let client = lab.register(root, config).await;
        let dispatch = client
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        let job = dispatch.assignment_id;
        let (agent, Event::ModelRequestStarted(first)) = reports.events.recv().await.unwrap()
        else {
            panic!("没有收到首次请求")
        };
        assert_eq!(agent, dispatch.agent_id);
        let sent = client
            .send_message(Message {
                assignment_id: job,
                message: text("text_verbosity"),
            })
            .await
            .unwrap();
        assert_eq!(sent.status, DeliveryStatus::Queued);
        let (left, right) = tokio::join!(
            client.wait_agent(wait(vec![job], WaitMode::Any, 90000)),
            client.wait_agent(wait(vec![job], WaitMode::All, 90000))
        );
        let (id, Event::ModelRequestStarted(last)) = reports.events.recv().await.unwrap() else {
            panic!("补充输入没有触发下一次请求")
        };
        assert_eq!(id, agent);
        assert_ne!(first.request_id, last.request_id);
        let saved = lab.window(agent);
        check_input(&saved, job);
        assert!(saved.conversations().iter().any(|item| {
            let ConversationItem::User(user) = item else {
                return false;
            };
            user.prompt.id == sent.prompt_id && user.prompt.trust == TrustLevel::External
        }));
        for result in [left.unwrap(), right.unwrap()] {
            assert_eq!(result.reason, WaitReason::Ready, "{result:?}");
            let item = result.assignments.first().unwrap();
            assert!(item.pending_message.is_none() && item.rejected.is_empty());
            let answer = item.conclusion.as_ref().unwrap();
            assert_eq!(answer.kind, ResultKind::Answer, "{answer:?}");
            assert_eq!(answer.position.unwrap().request_id, last.request_id);
            let body = answer.answer.as_ref().unwrap();
            assert!(!body.is_empty() && !answer.omitted);
            assert!(
                saved
                    .conversations()
                    .iter()
                    .any(|item| item.text_content() == body.as_ref())
            );
        }
        let late = client
            .wait_agent(wait(vec![job], WaitMode::Any, 0))
            .await
            .unwrap();
        let answer = late
            .assignments
            .first()
            .unwrap()
            .conclusion
            .as_ref()
            .unwrap();
        assert!(answer.omitted && answer.answer.is_none());
        assert_eq!(answer.position.unwrap().request_id, last.request_id);
        assert_eq!(reports.notices.recv().await.unwrap().assignment_id, job);
        assert!(reports.notices.try_recv().is_err());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(110), async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
#[ignore = "宿主在子模型请求中补充和中断，核对续跑、等待与最终提交位置"]
async fn host_live_steering_interrupt_and_continue() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Live);
    let run = async {
        let root = SessionId::now_v7();
        let client = lab.register(root, lab.root(root)).await;
        let first = client
            .spawn_agent(spawn(GENERAL, Context::Full, None))
            .await
            .unwrap();
        let job = first.assignment_id;
        let (agent, Event::ModelRequestStarted(started)) = reports.events.recv().await.unwrap()
        else {
            panic!("没有收到首次请求");
        };
        assert_eq!(agent, first.agent_id);
        assert_eq!(started.model_id, first.model_id);
        assert_eq!(started.protocol, lab.window_spec(root, SECOND).protocol);
        let status = client
            .wait_agent(wait(vec![job], WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(status.reason, WaitReason::Timeout);
        assert_eq!(
            status.assignments.first().unwrap().dispatch.phase,
            Phase::Running
        );
        // 取消超过等待名额的请求。后续等待仍须能取回原委托。
        for _ in 0..5 {
            let waiting = client.wait_agent(wait(vec![job], WaitMode::All, 90000));
            tokio::pin!(waiting);
            assert!(futures::poll!(&mut waiting).is_pending());
            assert_eq!(client.list_agents().await.unwrap().len(), 1);
        }
        let message = text("text_verbosity");
        let sent = client
            .send_message(Message {
                assignment_id: job,
                message: message.clone(),
            })
            .await
            .unwrap();
        assert_eq!(sent.status, DeliveryStatus::Queued);
        let interrupted = client.interrupt_agent(job).await.unwrap();
        assert_eq!(interrupted.receipt, Receipt::Applied);
        let paused = client
            .wait_agent(wait(vec![job], WaitMode::Any, 10000))
            .await
            .unwrap();
        assert_eq!(paused.reason, WaitReason::NeedsAction, "{paused:?}");
        let item = paused.assignments.first().unwrap();
        assert!(item.can_continue);
        assert_eq!(item.pending_message, Some(sent.prompt_id));
        assert!(
            client
                .followup_task(Followup {
                    agent_id: agent,
                    task: text(FIRST)
                })
                .await
                .is_err()
        );
        let continued = client.continue_agent(job).await.unwrap();
        assert_eq!(continued.receipt, Receipt::Queued);
        let result = client
            .wait_agent(wait(vec![job], WaitMode::All, 90000))
            .await
            .unwrap();
        assert_eq!(result.reason, WaitReason::Ready, "{result:?}");
        let item = result.assignments.first().unwrap();
        assert_eq!(item.dispatch.assignment_id, job);
        assert!(item.pending_message.is_none() && item.rejected.is_empty());
        let answer = item.conclusion.as_ref().unwrap();
        assert_eq!(answer.kind, ResultKind::Answer, "{answer:?}");
        let (_, Event::ModelRequestStarted(resumed)) = reports.events.recv().await.unwrap() else {
            panic!("没有收到续跑请求");
        };
        assert_ne!(started.request_id, resumed.request_id);
        assert_eq!(answer.position.unwrap().request_id, resumed.request_id);
        let record = lab.manager.get(agent).await.unwrap().unwrap().record;
        let saved: Window =
            serde_json::from_slice(&fs::read(record.context_path.as_path()).unwrap()).unwrap();
        check_input(&saved, job);
        let input = saved
            .conversations()
            .iter()
            .find_map(|item| {
                let ConversationItem::User(user) = item else {
                    return None;
                };
                (user.prompt.id == sent.prompt_id).then_some(&user.prompt)
            })
            .unwrap();
        assert_eq!(input.text_content(), message);
        assert_eq!(input.trust, TrustLevel::External);
        assert_eq!(reports.notices.recv().await.unwrap().assignment_id, job);
        assert!(reports.notices.try_recv().is_err());
        // 没有待领取补充时，环境输入本身不构成待续历史。保留中断原因，禁止自动重发。
        let lone = client
            .spawn_agent(spawn(GENERAL, Context::Empty, None))
            .await
            .unwrap();
        assert_eq!(reports.events.recv().await.unwrap().0, lone.agent_id);
        assert_eq!(
            client
                .interrupt_agent(lone.assignment_id)
                .await
                .unwrap()
                .receipt,
            Receipt::Applied
        );
        let paused = client
            .wait_agent(wait(vec![lone.assignment_id], WaitMode::Any, 10000))
            .await
            .unwrap();
        assert_eq!(paused.reason, WaitReason::NeedsAction);
        let Err(Error::Control(MailError::NoPendingHistory)) =
            client.continue_agent(lone.assignment_id).await
        else {
            panic!("没有待续历史时不得重发首信")
        };
        let status = client
            .wait_agent(wait(vec![lone.assignment_id], WaitMode::Any, 0))
            .await
            .unwrap();
        assert!(!status.assignments.first().unwrap().can_continue);
        assert!(reports.events.try_recv().is_err());
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(120), async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}

#[tokio::test]
async fn approval_scope_and_termination_during_fork_activation() {
    let (lab, driver, mut reports) = Lab::new(Sampling::Limited);
    let run = async {
        let root = SessionId::now_v7();
        let mut config = lab.root(root);
        config.authority = Authority::new(
            &permission(),
            PermissionMode::Default,
            SubagentPermissionSpec {
                interaction: SubagentInteraction::BubbleAsk,
                ..SubagentPermissionSpec::default()
            },
            lab.factory.library.registry(),
        )
        .unwrap();
        let client = lab.register(root, config).await;
        let answer = async {
            let request = reports.approvals.recv().await.unwrap();
            assert_eq!(request.call.name, name("backup_source"));
            assert!(request.offers.iter().all(|offer| !offer.persistable));
            request
                .respond_to
                .send(PermissionAnswer::AllowOnce)
                .unwrap();
        };
        let (first, ()) = tokio::join!(
            client.spawn_agent(spawn(GENERAL, Context::Empty, None)),
            answer
        );
        let first = first.unwrap();
        let loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(first.agent_id, loaded.id);
        assert!(loaded.executable.contains(&name("backup_source")));
        let failed = client
            .wait_agent(wait(vec![first.assignment_id], WaitMode::All, 10000))
            .await
            .unwrap();
        assert_eq!(failed.reason, WaitReason::Ready);

        // 等到真实权限请求再终止。此时分支已登记，恢复工厂尚未交付实例。
        let mut lifecycle = lab.manager.subscribe();
        let stop = async {
            let request = reports.approvals.recv().await.unwrap();
            let row = client
                .list_agents()
                .await
                .unwrap()
                .into_iter()
                .find(|item| item.phase == Some(Phase::Preparing))
                .unwrap();
            let agent = row.agent_id;
            let record = lab.manager.get(agent).await.unwrap().unwrap().record;
            let release = async {
                loop {
                    let LifecycleEvent::StateChanged(id, SessionState::Closing) =
                        lifecycle.recv().await.unwrap()
                    else {
                        continue;
                    };
                    if id == agent {
                        break;
                    }
                }
                request.respond_to.send(PermissionAnswer::Cancel).unwrap();
            };
            let (stopped, ()) = tokio::join!(
                client.terminate_agent(Terminate {
                    agent_id: agent,
                    expected_assignment_id: row.current,
                }),
                release
            );
            stopped.unwrap();
            assert!(lab.manager.get(agent).await.unwrap().is_none());
            let saved: Window =
                serde_json::from_slice(&fs::read(record.context_path.as_path()).unwrap()).unwrap();
            assert!(saved.is_empty());
            assert!(
                !reports
                    .loaded
                    .recv()
                    .await
                    .unwrap()
                    .executable
                    .contains(&name("backup_source"))
            );
        };
        let (dispatch, ()) = tokio::join!(
            client.spawn_agent(spawn(GENERAL, Context::Full, None)),
            stop
        );
        let id = dispatch.unwrap().assignment_id;
        let result = client
            .wait_agent(wait(vec![id], WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(
            result
                .assignments
                .first()
                .unwrap()
                .conclusion
                .as_ref()
                .unwrap()
                .kind,
            ResultKind::Terminated
        );
        let read_only = client
            .spawn_agent(spawn(EXPLORE, Context::Empty, None))
            .await
            .unwrap();
        assert_eq!(reports.loaded.recv().await.unwrap().id, read_only.agent_id);
        assert!(reports.approvals.try_recv().is_err());
        // 独立创建尚未交给 Manager 时终止，无需先等审批答复。
        let cancel = async {
            let pending = reports.approvals.recv().await.unwrap();
            let item = client
                .list_agents()
                .await
                .unwrap()
                .into_iter()
                .find(|item| item.phase == Some(Phase::Preparing))
                .unwrap();
            client
                .terminate_agent(Terminate {
                    agent_id: item.agent_id,
                    expected_assignment_id: item.current,
                })
                .await
                .unwrap();
            assert!(pending.respond_to.is_closed());
            assert!(lab.manager.get(item.agent_id).await.unwrap().is_none());
        };
        let (created, ()) = tokio::join!(
            client.spawn_agent(spawn(GENERAL, Context::Empty, None)),
            cancel
        );
        let id = created.unwrap().assignment_id;
        let result = client
            .wait_agent(wait(vec![id], WaitMode::Any, 0))
            .await
            .unwrap();
        assert_eq!(
            result
                .assignments
                .first()
                .unwrap()
                .conclusion
                .as_ref()
                .unwrap()
                .kind,
            ResultKind::Terminated
        );
        lab.factory.host.shutdown().await.unwrap();
    };
    let (result, ()) = timeout(WAIT, async {
        tokio::join!(driver.run(&lab.manager, &lab.factory), run)
    })
    .await
    .unwrap();
    result.unwrap();
    lab.finish().await;
}
