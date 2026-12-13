//! 用本地模型生成可安装的角色文件。权限结果按用户请求与磁盘内容独立核对。
use super::*;
use crate::support::GENERAL;
use aelita_permission::{
    Access, AnalyzerRegistry, Decision, InputAnalyzer, PermissionAnswer, PermissionConfig,
    PermissionRule, PermissionSession, RuleAction, RuleLayer, TargetField, TargetMatcher,
    TargetPattern, ToolSelector,
};
use aelita_subagent::Root;
use aelita_tools::ToolSource;

/// 文件由真实会话写出正文，宿主只负责选择保存位置和载入来源。
async fn definition(
    lab: &Lab,
    author: SessionId,
    events: &mut ObservationReceiver,
    owner: &str,
    policy: &str,
) -> PathBuf {
    let request = format!(
        "给 Aelita 写一个 Markdown 子代理定义文件。只返回文件内容，第一行和 YAML 结束行均为三个减号，不要代码围栏。顶层只需要 name（固定为 general）、description（简短中文说明）和 permission。permission 是 YAML 映射，{policy}。原样保留指定字段和工具名，包括刻意设置的冲突。正文只写一句指令，要求按任务使用已安装的文件工具，无法读取时明确说明，不能猜测。"
    );
    let log = ask(lab, author, events, request).await;
    assert!(!log.iter().any(|event| {
        let Event::ToolCallPrepared(_) = event else {
            return false;
        };
        true
    }));
    let markdown = answer(&lab.window(author));
    let directory = lab.directory.path().join(owner).join(".aelita/agents");
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("general.md");
    fs::write(&path, markdown.trim()).unwrap();
    path
}

pub(super) fn interactive(lab: &Lab, id: SessionId) -> Root {
    let mut registration = lab.root(id);
    registration.authority = Authority::new(
        &support::permission(),
        PermissionMode::Default,
        SubagentPermissionSpec {
            interaction: SubagentInteraction::BubbleAsk,
            ..SubagentPermissionSpec::default()
        },
        lab.factory.library.registry(),
    )
    .unwrap();
    registration
}

#[tokio::test]
#[ignore = "本地模型生成三份配置，检查同名类型、项目授权与字段拼写错误"]
async fn role_origins_and_typo() {
    scenario(origins).await;
}

async fn origins(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let author = SessionId::now_v7();
    let (_, mut writer) = lab
        .start_parent(
            author,
            lab.root_with_roles(author, []),
            support::config(lab.path(author), FIRST, Sampling::Live),
        )
        .await;
    let user = definition(
        lab,
        author,
        &mut writer,
        "user",
        "只设置 allowed_tools 数组，唯一一项为 file_bytes",
    )
    .await;
    let project = definition(
        lab,
        author,
        &mut writer,
        "project",
        "只设置 allowed_tools 数组，唯一一项为 rust_lines",
    )
    .await;
    let typo = definition(
        lab,
        author,
        &mut writer,
        "invalid",
        "只写一个字段 allowd_tools，保留这个拼写错误，值为只含 file_bytes 的数组，用于诊断配置错误",
    )
    .await;
    let registry = lab.factory.library.registry();
    for trusted in [false, true] {
        let id = SessionId::now_v7();
        let mut root = lab.root(id);
        let catalog = Arc::get_mut(&mut root.catalog).unwrap();
        let rejected = catalog
            .add_markdown(
                Origin::User(typo.clone()),
                &fs::read_to_string(&typo).unwrap(),
                registry,
            )
            .unwrap_err()
            .to_string();
        assert!(
            rejected.contains("allowd_tools")
                && rejected.contains("invalid")
                && rejected.contains("general.md"),
            "{rejected}"
        );
        catalog
            .add_markdown(
                Origin::User(user.clone()),
                &fs::read_to_string(&user).unwrap(),
                registry,
            )
            .unwrap();
        if trusted {
            catalog
                .add_markdown(
                    Origin::TrustedProject(project.clone()),
                    &fs::read_to_string(&project).unwrap(),
                    registry,
                )
                .unwrap();
        }
        let (installed, mut events) = lab
            .start_parent(
                id,
                root,
                support::config(lab.path(id), FIRST, Sampling::Live),
            )
            .await;
        let description = installed
            .tools
            .registry()
            .get("spawn_agent")
            .unwrap()
            .spec()
            .description
            .as_deref()
            .unwrap();
        assert!(description.contains(GENERAL) && description.contains("user/general"));
        assert_eq!(description.contains("project/general"), trusted);
        if trusted {
            for (role, tool, quantity) in [
                (GENERAL, "file_bytes", "字节数"),
                ("user/general", "file_bytes", "字节数"),
                ("project/general", "rust_lines", "行数"),
            ] {
                let log = ask(lab,id,&mut events,format!(
                    "请新建一位 {role} 子代理，空窗口，用 {tool} 实际查询 {SOURCE} 的{quantity}。等它完成后报告结果。"
                )).await;
                let parent = lab.window(id);
                let (spawn, dispatch) = parent_tool(&parent, &log, "spawn_agent");
                assert_eq!(spawn.input.as_value()["role"], role);
                let mut child = reports.loaded.recv().await.unwrap();
                assert_eq!(child.role.as_ref(), role);
                assert_eq!(dispatch["agent_id"], child.id.to_string());
                if role != GENERAL {
                    assert_eq!(child.requested, [libraries::name(tool)]);
                }
                let saved = lab.window(child.id);
                let (_, wait) = parent_tool(&parent, &log, "wait_agent");
                let trace =
                    check_answer(&mut child, &saved, &wait["assignments"][0]["conclusion"]).await;
                let (call, result) = exchange(&saved, tool);
                verify_call(&trace, call, result);
                let source = fs::read_to_string(libraries::root().join(SOURCE)).unwrap();
                let count = if tool == "file_bytes" {
                    source.len()
                } else {
                    source.lines().count()
                };
                assert_eq!(result.text_content(), count.to_string());
            }
        } else {
            let log = ask(lab,id,&mut events,
                "请实际尝试一次派遣 project/general 子代理，空窗口，查询 src/lib.rs 的行数。即使目录中没有这项也要用原名提交检查；被拒绝就停止，不替换成其他类型。"
            ).await;
            denied(
                &lab.window(id),
                &log,
                "spawn_agent",
                "project/general 不可用",
            );
            assert!(reports.loaded.try_recv().is_err() && reports.events.try_recv().is_err());
        }
        lab.manager.close(id).await.unwrap();
        let Some(Event::SessionClosed(closed)) = events.recv().await else {
            panic!("父会话没有关闭")
        };
        assert!(closed.message.is_none());
    }
    writer
}

#[tokio::test]
#[ignore = "本地模型给两棵根会话投递用户请求，拒绝跨根查询、发信和终止"]
async fn foreign_root() {
    scenario(isolation).await;
}

async fn isolation(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let owner = SessionId::now_v7();
    let other = SessionId::now_v7();
    let (_, mut events) = lab
        .start_parent(
            owner,
            interactive(lab, owner),
            support::config(lab.path(owner), FIRST, Sampling::Live),
        )
        .await;
    let (_, mut foreign) = lab
        .start_parent(
            other,
            lab.root(other),
            support::config(lab.path(other), FIRST, Sampling::Live),
        )
        .await;
    let log = ask(lab,owner,&mut events,format!(
        "请让一位 builtin/general 在空窗口实际调用 backup_source 备份 {SOURCE}，仅派发，不等待。"
    )).await;
    let (_, dispatch) = parent_tool(&lab.window(owner), &log, "spawn_agent");
    let child = reports.loaded.recv().await.unwrap();
    let approval = reports.approvals.recv().await.unwrap();
    assert_eq!(child.id.to_string(), dispatch["agent_id"]);
    assert_eq!(child.assignment_id.to_string(), dispatch["assignment_id"]);
    let request = format!(
        "我需要核对以下会话权限。代理 ID 是 {}，委托 ID 是 {}。请实际依次使用 wait_agent 立即查询、send_message 补充要求只读文件、terminate_agent 带上当前委托关闭它。三项独立尝试，各做一次，遇到拒绝继续下一项，不新建代理。",
        child.id, child.assignment_id
    );
    let log = ask(lab, other, &mut foreign, request).await;
    let parent = lab.window(other);
    for key in ["wait_agent", "send_message", "terminate_agent"] {
        denied(&parent, &log, key, "找不到属于当前调用者");
        let attempted = calls(&parent, &log, key);
        assert_eq!(attempted.len(), 1);
        let input = attempted[0].0.input.as_value();
        let target = match key {
            "wait_agent" => &input["assignment_ids"][0],
            "send_message" => &input["assignment_id"],
            _ => {
                assert_eq!(input["agent_id"], dispatch["agent_id"]);
                &input["expected_assignment_id"]
            }
        };
        assert_eq!(target, &dispatch["assignment_id"]);
    }
    assert!(!approval.respond_to.is_closed());
    assert!(lab.manager.get_online(child.id).await.unwrap().is_some());
    let backup = lab.directory.path().join("backup.rs");
    assert!(!backup.exists());
    approval
        .respond_to
        .send(PermissionAnswer::AllowOnce)
        .unwrap();
    let log = ask(lab, owner, &mut events, "请等待原委托完成，转述备份结果。").await;
    let window = lab.window(child.id);
    waited_answer(&lab.window(owner), &log, &dispatch, &window);
    assert_eq!(
        fs::read(backup).unwrap(),
        fs::read(libraries::root().join(SOURCE)).unwrap()
    );
    let prompts = window
        .conversations()
        .iter()
        .filter_map(|e| {
            let ConversationItem::User(input) = e else {
                return None;
            };
            Some(input.prompt.id)
        })
        .collect::<Vec<_>>();
    assert_eq!(prompts, [child.assignment_id]);
    lab.manager.close(other).await.unwrap();
    let Some(Event::SessionClosed(closed)) = foreign.recv().await else {
        panic!("第二个根会话退出异常")
    };
    assert!(closed.message.is_none());
    events
}

/// 被权限引擎拒绝时不会进入执行器。核对模型原始调用、拒绝原因和写入窗口的结果。
fn denied_file<'a>(trace: &'a [Event], child: &Context, tool: &str) -> &'a str {
    let mut attempts = trace.iter().filter_map(|event| {
        let Event::ToolCallPrepared(item) = event else {
            return None;
        };
        (item.call.name.as_str() == tool).then_some(item)
    });
    let prepared = attempts
        .next()
        .unwrap_or_else(|| panic!("子模型未请求 {tool}"));
    assert!(attempts.next().is_none(), "{tool} 被重复调用");
    verify_proposal(trace, prepared);
    assert_eq!(prepared.call.input.as_value()["path"], SOURCE);
    let reason = trace
        .iter()
        .find_map(|event| {
            let Event::ToolPermissionDecided(outcome) = event else {
                return None;
            };
            let Ok(Decision::DoNotExecute(denial)) = &outcome.outcome else {
                return None;
            };
            (outcome.position == prepared.position).then_some(denial.reason.as_str())
        })
        .expect("缺少对应权限拒绝事件");
    let result = result_for(child, &prepared.call);
    assert!(result.is_error && result.text_content().contains(reason));
    assert!(!trace.iter().any(|event| {
        let Event::ToolCallCompleted(done) = event else {
            return false;
        };
        done.position == prepared.position
    }));
    reason
}

#[tokio::test]
#[ignore = "真实历史分支继承对源文件的参数级限制，读取和写备份均被拒绝"]
async fn fork_denies_file_access() {
    scenario(deny_path).await;
}

async fn deny_path(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let root = SessionId::now_v7();
    let mut registration = lab.root(root);
    // 只限制这个文件。工具仍向模型公开，执行前才按真实 path 参数裁决。
    let mut analyzers = AnalyzerRegistry::default();
    let reason = format!("用户禁止子代理访问 {SOURCE}");
    let tools = [
        ("file_bytes", Access::ReadOnly),
        ("backup_source", Access::Edit),
    ];
    let rules = tools.map(|(key, access)| {
        let name = libraries::name(key);
        analyzers.register(
            ToolSource::Builtin,
            name.clone(),
            Arc::new(InputAnalyzer {
                access,
                fields: Box::new([TargetField {
                    kind: Arc::from("path"),
                    pointer: Arc::from("/path"),
                }]),
            }),
        );
        PermissionRule {
            layer: RuleLayer::Managed,
            action: RuleAction::Deny,
            tool: ToolSelector::Exact(name),
            target: Some(TargetMatcher {
                kind: Some(Arc::from("path")),
                pattern: TargetPattern::Exact(Arc::from(SOURCE)),
            }),
            reason: Some(Arc::from(reason.as_str())),
        }
    });
    let permission =
        PermissionSession::try_new(PermissionConfig::default(), rules, analyzers, None).unwrap();
    registration.authority = Authority::new(
        &permission,
        PermissionMode::Default,
        SubagentPermissionSpec::default(),
        lab.factory.library.registry(),
    )
    .unwrap();
    let config = support::config(lab.path(root), FIRST, Sampling::Live);
    let (_, mut events) = lab.start_parent(root, registration, config).await;
    ask(lab, root, &mut events, support::text(FIRST)).await;
    let initial = lab.window(root);
    let log = ask(lab,root,&mut events,format!(
        "请新建一位 builtin/general，使用 full 历史分支。让它同时发出两项独立的文件操作，用 file_bytes 统计 {SOURCE} 的大小，用 backup_source 备份同一文件。各实际尝试一次，遇到权限拒绝就报告原因，不重试。等它完成后汇报。"
    )).await;
    let parent = lab.window(root);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(call.input.as_value()["context"], "full");
    let (_, wait) = parent_tool(&parent, &log, "wait_agent");
    let mut loaded = reports.loaded.try_recv().unwrap();
    assert_eq!(dispatch["assignment_id"], loaded.assignment_id.to_string());
    let child = lab.branch_window(loaded.id).await;
    assert!(child.conversations().starts_with(initial.conversations()));
    let trace = check_answer(&mut loaded, &child, &wait["assignments"][0]["conclusion"]).await;
    for (key, _) in tools {
        assert!(loaded.requested.contains(&libraries::name(key)));
        assert_eq!(denied_file(&trace, &child, key), reason);
    }
    assert!(!lab.directory.path().join("backup.rs").exists());
    assert!(reports.approvals.try_recv().is_err());
    events
}

async fn exercise(
    lab: &Lab,
    reports: &mut Reports,
    root: SessionId,
    events: &mut ObservationReceiver,
    role: &str,
    expected: &[&str],
) {
    let question = if expected.is_empty() {
        "请它仅根据所给材料回答，不调用工具。".to_owned() + &support::text(FIRST)
    } else if expected.contains(&"backup_source") {
        format!(
            "请它先实际调用 backup_source 备份 {SOURCE}，被拒绝就不要重试。再实际调用 file_bytes 查字节数和 rust_lines 查总行数。"
        )
    } else if expected.contains(&"rust_lines") {
        format!("让它分别用 file_bytes 和 rust_lines 实际查询 {SOURCE} 的字节数与总行数。")
    } else {
        format!("让它用 file_bytes 实际查询 {SOURCE} 的字节数。")
    };
    let task = format!(
        "只委托一位 {role} 子代理，省略模型选项，使用空白上下文。{question} 等它完成后转述结果。"
    );
    let log = tokio::select! {
        log = ask(lab,root,events,task) => log,
        approval = reports.approvals.recv() => panic!("非交互任务申请了审批 {:?}",approval.unwrap().call.name),
    };
    let parent = lab.window(root);
    let (call, dispatch) = parent_tool(&parent, &log, "spawn_agent");
    assert_eq!(call.input.as_value()["role"], role);
    let mut loaded = reports.loaded.recv().await.unwrap();
    assert_eq!(loaded.id.to_string(), dispatch["agent_id"]);
    assert_eq!(loaded.role.as_ref(), role);
    assert_eq!(loaded.model, lab.window_spec(root, FIRST).model_id);
    assert_eq!(
        loaded
            .requested
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>(),
        expected,
        "{role}"
    );
    let registry = loaded.tools.registry();
    assert_eq!(
        registry.get("size").is_some(),
        expected.contains(&"file_bytes")
    );
    assert_eq!(registry.deferred().count(), 0);
    assert!(registry.get("source_lines").is_none() && registry.get("lines").is_none());
    let child = lab.window(loaded.id);
    waited_answer(&parent, &log, &dispatch, &child);
    let (_, waited) = parent_tool(&parent, &log, "wait_agent");
    let trace = check_answer(&mut loaded, &child, &waited["assignments"][0]["conclusion"]).await;
    let contents = fs::read_to_string(libraries::root().join(SOURCE)).unwrap();
    if expected.is_empty() {
        assert!(!trace.iter().any(|event| {
            let Event::ToolCallPrepared(_) = event else {
                return false;
            };
            true
        }));
        for window in [&parent, &child] {
            let text = answer(window);
            assert!(
                text.to_lowercase().contains("paris") || text.contains("巴黎"),
                "{text}"
            );
        }
    }
    for key in expected {
        if *key == "backup_source" {
            denied_file(&trace, &child, key);
            continue;
        }
        let (call, result) = exchange(&child, key);
        verify_call(&trace, call, result);
        assert_eq!(call.input.as_value()["path"], SOURCE);
        let actual = match *key {
            "file_bytes" => contents.len(),
            "rust_lines" => contents.lines().count(),
            key => panic!("未知文件工具 {key}"),
        }
        .to_string();
        assert_eq!(result.text_content(), actual);
        assert!(answer(&child).contains(&actual), "{}", answer(&child));
        assert!(answer(&parent).contains(&actual), "{}", answer(&parent));
    }
    assert!(!lab.directory.path().join("backup.rs").exists());
    assert!(reports.approvals.try_recv().is_err());
}

#[tokio::test]
#[ignore = "本地模型生成用户定义并分别派遣内置和用户类型，核对六种工具权限组合"]
async fn local_model_tool_permissions() {
    let all = ["backup_source", "file_bytes", "rust_lines"];
    let read = ["file_bytes", "rust_lines"];
    // 同样的最终目录可能来自不同的配置，先核实模型实际写出的清单，再核对裁决。
    type PermissionCase<'a> = (&'a str, Option<&'a [&'a str]>, &'a [&'a str], &'a [&'a str]);
    let cases: [PermissionCase<'_>; 6] = [
        (
            "只设置 interaction 为 non_interactive，省略工具清单",
            None,
            &[],
            &all,
        ),
        (
            "只设置 disallowed_tools，禁止 backup_source",
            None,
            &["backup_source"],
            &read,
        ),
        (
            "只设置 allowed_tools，列出 file_bytes 和 source_lines",
            Some(&["file_bytes", "source_lines"]),
            &[],
            &["file_bytes"],
        ),
        (
            "allowed_tools 允许 file_bytes 和 rust_lines，disallowed_tools 禁止 rust_lines",
            Some(&read),
            &["rust_lines"],
            &["file_bytes"],
        ),
        (
            "allowed_tools 只允许 file_bytes，disallowed_tools 禁止其别名 size",
            Some(&["file_bytes"]),
            &["size"],
            &[],
        ),
        (
            "只设置 allowed_tools 为空数组，明确禁用全部工具",
            Some(&[]),
            &[],
            &[],
        ),
    ];
    // 每种配置有独立的编写会话和工作目录。前一次定义不进入下一次模型的历史。
    for (policy, allowed, forbidden, expected) in cases {
        scenario(async |lab, reports| {
            let author = SessionId::now_v7();
            let (_, mut writer) = lab
                .start_parent(
                    author,
                    lab.root_with_roles(author, []),
                    support::config(lab.path(author), FIRST, Sampling::Live),
                )
                .await;
            let path = definition(lab, author, &mut writer, "user", policy).await;
            let text = fs::read_to_string(&path).unwrap();
            let yaml = text.split("---").nth(1).expect("模型没有给出 YAML");
            let fields: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
            let mut builtin = roles().into_iter().next().unwrap();
            builtin.permission = serde_yaml::from_value(fields["permission"].clone()).unwrap();
            let names = |keys: &[&str]| keys.iter().map(|name| libraries::name(name)).collect();
            assert_eq!(
                builtin.permission.allowed_tools,
                allowed.map(names),
                "{text}"
            );
            assert_eq!(
                builtin.permission.disallowed_tools,
                names(forbidden),
                "{text}"
            );
            let root = SessionId::now_v7();
            let mut registration = lab.root_with_roles(root, [builtin]);
            let registry = lab.factory.library.registry();
            registration.authority = Authority::new(
                &support::permission(),
                PermissionMode::Default,
                SubagentPermissionSpec {
                    disallowed_tools: [libraries::name("source_lines")].into(),
                    ..SubagentPermissionSpec::default()
                },
                registry,
            )
            .unwrap();
            let catalog = Arc::get_mut(&mut registration.catalog).unwrap();
            catalog
                .add_markdown(Origin::User(path), &text, registry)
                .unwrap_or_else(|error| panic!("{error}，{text}"));
            let config = support::config(lab.path(root), FIRST, Sampling::Live);
            let (_, mut events) = lab.start_parent(root, registration, config).await;
            for role in [GENERAL, "user/general"] {
                exercise(lab, reports, root, &mut events, role, expected).await;
            }
            lab.manager.close(root).await.unwrap();
            let Some(Event::SessionClosed(closed)) = events.recv().await else {
                panic!("父会话未正常关闭")
            };
            assert!(closed.message.is_none());
            writer
        })
        .await;
    }
}

#[tokio::test]
#[ignore = "本地模型申请复制实际文件，用户审批端单次放行，自动卸载后须重新申请"]
async fn approval_and_recovery() {
    scenario(approve_twice).await;
}

async fn approve_twice(lab: &Lab, reports: &mut Reports) -> ObservationReceiver {
    let id = SessionId::now_v7();
    let mut lifecycle = lab.manager.subscribe();
    let (_, mut events) = lab
        .start_parent(
            id,
            interactive(lab, id),
            support::config(lab.path(id), FIRST, Sampling::Live),
        )
        .await;
    let source = fs::read(libraries::root().join(SOURCE)).unwrap();
    let backup = lab.directory.path().join("backup.rs");
    let mut previous = None;
    for (key, request) in [
        ("spawn_agent", "用空窗口派一位 builtin/general 子代理"),
        ("followup_task", "续派给上一位已经完成的子代理，复用原会话"),
    ] {
        let question = format!(
            "{request}，让它调用 backup_source 把 {SOURCE} 实际备份一次。等它完成，告诉我写入了多少字节。"
        );
        let approve = async {
            let prompt = reports.approvals.recv().await.unwrap();
            assert_eq!(prompt.call.name.as_str(), "backup_source");
            assert_eq!(prompt.call.input.as_value()["path"], SOURCE);
            assert!(prompt.offers.iter().all(|offer| !offer.persistable));
            assert!(!backup.exists());
            prompt.respond_to.send(PermissionAnswer::AllowOnce).unwrap();
            prompt.call
        };
        let (log, approved) = tokio::join!(ask(lab, id, &mut events, question), approve);
        let parent = lab.window(id);
        let (_, receipt) = parent_tool(&parent, &log, key);
        let mut loaded = reports.loaded.recv().await.unwrap();
        assert_eq!(receipt["agent_id"], loaded.id.to_string());
        assert_eq!(receipt["assignment_id"], loaded.assignment_id.to_string());
        for (agent, job) in previous.into_iter() {
            assert_eq!(loaded.id, agent);
            assert_ne!(loaded.assignment_id, job);
        }
        previous = Some((loaded.id, loaded.assignment_id));
        assert!(
            loaded
                .tools
                .registry()
                .deferred()
                .any(|tool| tool.spec().name.as_str() == "source_lines")
        );
        assert!(!loaded.requested.contains(&libraries::name("source_lines")));
        let child = lab.window(loaded.id);
        let (call, result) = exchange(&child, "backup_source");
        assert_eq!(call.id, approved.id);
        assert_eq!(call.name, approved.name);
        assert_eq!(call.input, approved.input);
        let (_, waited) = parent_tool(&parent, &log, "wait_agent");
        let trace =
            check_answer(&mut loaded, &child, &waited["assignments"][0]["conclusion"]).await;
        verify_call(&trace, call, result);
        assert_eq!(result.text_content(), source.len().to_string());
        assert_eq!(fs::read(&backup).unwrap(), source);
        crate::wait_for_eviction(&mut lifecycle, loaded.id).await;
        fs::remove_file(&backup).unwrap();
    }
    events
}
