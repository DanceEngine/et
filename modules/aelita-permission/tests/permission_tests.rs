//! 从真实 Qwen 工具调用、目录和执行器公开入口验证权限边界。
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aelita_permission::*;
use aelita_tool_executor::ToolExecutor;
use aelita_tools::{ToolRegistry, ToolSource};
use aelita_types::basic_types::{ToolCallResult, ToolDenialSource, ToolInput, ToolUse};
use aelita_types::context::Context;
use aelita_types::id::{Namespace, ToolName};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[path = "../../aelita-tools/tests/support/allocation.rs"]
mod allocation;
#[path = "../../aelita-tool-executor/tests/support/libraries.rs"]
mod execution;
#[path = "../../aelita-tools/tests/support/libraries.rs"]
mod libraries;
#[path = "support/persistence.rs"]
mod persistence;
#[cfg(feature = "llm-reviewer")]
#[path = "support/review.rs"]
mod review;

fn recorded_calls() -> [ToolUse; 3] {
    include_str!("../../aelita-tool-executor/tests/fixtures/qwen-tool-uses.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

fn path_analyzer(access: Access) -> Arc<InputAnalyzer> {
    Arc::new(InputAnalyzer {
        access,
        fields: Box::new([TargetField {
            kind: Arc::from("path"),
            pointer: Arc::from("/path"),
        }]),
    })
}

/// 在装配工具库时声明契约。检查时仅交付模型调用，不向裁决入口提供权限类别或目标。
fn analyzers() -> AnalyzerRegistry {
    let [bytes, lines, backup] = recorded_calls();
    let mut registry = AnalyzerRegistry::default();
    let read: Arc<dyn ToolAnalyzer> = path_analyzer(Access::ReadOnly);
    registry.register(ToolSource::Builtin, bytes.name, Arc::clone(&read));
    registry.register(ToolSource::Builtin, lines.name, read);
    registry.register(
        ToolSource::Builtin,
        backup.name,
        path_analyzer(Access::Edit),
    );
    registry
}

fn session(
    mode: PermissionMode,
    rules: impl IntoIterator<Item = PermissionRule>,
) -> PermissionSession {
    PermissionSession::try_new(
        PermissionConfig {
            mode,
            ..PermissionConfig::default()
        },
        rules,
        analyzers(),
        None,
    )
    .unwrap()
}

fn rule(action: RuleAction, tool: ToolSelector) -> PermissionRule {
    PermissionRule {
        layer: RuleLayer::Project,
        action,
        tool,
        target: None,
        reason: None,
    }
}

fn target(kind: &str, pattern: TargetPattern) -> TargetMatcher {
    TargetMatcher {
        kind: Some(Arc::from(kind)),
        pattern,
    }
}

async fn check(session: &mut PermissionSession, tools: &ToolRegistry, call: &ToolUse) -> Decision {
    PermissionEngine {
        session,
        tools,
        history: &Context::new(),
        cancel: &CancellationToken::new(),
        approvals: None,
        reviewer: None,
    }
    .check(call)
    .await
    .unwrap()
}

fn denial(result: Decision) -> Denial {
    let Decision::DoNotExecute(denial) = result else {
        panic!("调用本应被拒绝，实际为 {result:?}");
    };
    denial
}

/// 通过真实审批通道消费请求。检查 future 必须一直等到答复，不能泄漏中间决策。
async fn answer(
    session: &mut PermissionSession,
    tools: &ToolRegistry,
    call: &ToolUse,
    choice: PermissionAnswer,
) -> (Result<Decision, ToolPermissionError>, Arc<[GrantOffer]>) {
    let (sender, mut requests) = mpsc::channel(1);
    let mut engine = PermissionEngine {
        session,
        tools,
        history: &Context::new(),
        cancel: &CancellationToken::new(),
        approvals: Some(&sender),
        reviewer: None,
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(engine.check(call), async {
            let request = requests.recv().await.unwrap();
            assert_eq!(request.call.id, call.id);
            assert_eq!(request.call.input, call.input);
            assert_eq!(
                request.call.name,
                tools.get(call.name.as_str()).unwrap().spec().name
            );
            request.respond_to.send(choice).unwrap();
            request.offers
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn only_allowed_recorded_call_reaches_the_executor() {
    let set = execution::tools();
    let dir = execution::workspace_temp();
    let mut permission = session(PermissionMode::ReadOnly, []);
    let [bytes, _, backup] = recorded_calls();
    let (tx, mut notices) = mpsc::unbounded_channel();
    let mut executor = ToolExecutor::new(
        execution::config(Arc::clone(&set), dir.path()),
        move |info| {
            tx.send(info.order).unwrap();
        },
    );
    let mut refused = Vec::new();
    for call in [&bytes, &backup] {
        match check(&mut permission, set.registry(), call).await {
            Decision::Execute(_) => {
                executor.add(call.clone()).await.unwrap();
            }
            Decision::DoNotExecute(blocked) => {
                refused.push(ToolCallResult::deny(
                    call.id.clone(),
                    blocked.source,
                    &blocked.reason,
                ));
            }
        }
    }
    let results = executor.wait_all().await.unwrap();
    let [record] = results.as_slice() else {
        panic!("应只执行一次文件读取")
    };
    assert_eq!(record.tool_use, bytes);
    assert!(!record.tool_result.is_error);
    let expected = fs::metadata(execution::root().join("src/lib.rs"))
        .unwrap()
        .len();
    assert_eq!(record.tool_result.text_content(), expected.to_string());
    let [blocked] = refused.as_slice() else {
        panic!("应拒绝备份")
    };
    assert_eq!(blocked.is_error, Some(true));
    assert_eq!(blocked.tool_use_id, backup.id);
    assert!(!dir.path().join("backup.rs").exists());
    assert_eq!(notices.recv().await, Some(0));
    assert_eq!(notices.recv().await, Some(0));
    assert_eq!(notices.recv().await, None);
}

#[tokio::test]
async fn canonical_identity_and_final_arguments_govern_every_mode() {
    let tools = libraries::local_tools();
    let [mut bytes, mut lines, backup] = recorded_calls();
    let descriptor = tools.get(bytes.name.as_str()).unwrap();
    let alias = descriptor.metadata().aliases.first().unwrap();
    bytes.name = ToolName::try_new(Arc::from(alias.as_str())).unwrap();
    let mut block = rule(
        RuleAction::Deny,
        ToolSelector::Exact(descriptor.spec().name.clone()),
    );
    block.layer = RuleLayer::Managed;
    block.reason = descriptor.spec().description.clone();
    let allow = rule(RuleAction::Allow, ToolSelector::Any);
    let mut permission = session(PermissionMode::Bypass, [block.clone(), allow.clone()]);
    assert!(!permission.allows_tool(descriptor));
    assert_eq!(
        denial(check(&mut permission, &tools, &bytes).await).reason,
        block.reason.unwrap().as_ref()
    );
    assert_eq!(
        denial(check(&mut permission, &tools, &backup).await).source,
        ToolDenialSource::PermissionCheck
    );

    // 本次改写使用另一次录制的合法输入。raw_arguments 保留模型原文，拒绝必须依据最终参数。
    let mut restriction = rule(RuleAction::Deny, ToolSelector::Glob(Arc::from("rust_*")));
    restriction.target = Some(target(
        "path",
        TargetPattern::Glob(Arc::from(r"src\**\l?b.[r]s")),
    ));
    permission
        .replace_static_rules([allow, restriction])
        .unwrap();
    assert_eq!(
        check(&mut permission, &tools, &lines).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Project))
    );
    lines.input = bytes.input.clone();
    assert_eq!(
        denial(check(&mut permission, &tools, &lines).await).source,
        ToolDenialSource::PermissionCheck
    );
    let malformed = rule(RuleAction::Allow, ToolSelector::Glob(Arc::from("[")));
    assert!(permission.replace_static_rules([malformed]).is_err());
    assert_eq!(
        denial(check(&mut permission, &tools, &lines).await).source,
        ToolDenialSource::PermissionCheck
    );

    permission.replace_static_rules([]).unwrap();
    permission.set_mode(PermissionMode::ReadOnly).unwrap();
    for call in [&bytes, &lines] {
        assert_eq!(
            check(&mut permission, &tools, call).await,
            Decision::Execute(ApprovedBy::Mode(PermissionMode::ReadOnly))
        );
    }
    let file = serde_json::from_value(bytes.input.as_value().clone()).unwrap();
    let source = serde_json::from_value(lines.input.as_value().clone()).unwrap();
    assert_eq!(
        libraries::files::read(file).unwrap(),
        fs::read("src/lib.rs").unwrap().len()
    );
    assert_eq!(
        libraries::rust::count(source).unwrap(),
        fs::read_to_string("src/lib.rs").unwrap().lines().count()
    );
}

#[tokio::test]
async fn confirmation_is_single_use_even_with_bypass_and_a_previous_grant() {
    let set = execution::tools();
    let tools = set.registry();
    let [_, _, backup] = recorded_calls();
    let mut permission = session(PermissionMode::Default, []);
    let (first, offers) = answer(
        &mut permission,
        tools,
        &backup,
        PermissionAnswer::AllowSession(0),
    )
    .await;
    assert_eq!(first.unwrap(), Decision::Execute(ApprovedBy::UserSession));
    assert_eq!(offers.len(), 1);
    assert_eq!(
        check(&mut permission, tools, &backup).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Session))
    );
    permission
        .replace_static_rules([rule(
            RuleAction::HumanOnly,
            ToolSelector::Source(ToolSource::Builtin),
        )])
        .unwrap();
    for mode in [
        PermissionMode::Auto,
        PermissionMode::Bypass,
        PermissionMode::AcceptEdits,
    ] {
        permission.set_mode(mode).unwrap();
        let (once, offers) =
            answer(&mut permission, tools, &backup, PermissionAnswer::AllowOnce).await;
        assert!(offers.is_empty());
        assert_eq!(once.unwrap(), Decision::Execute(ApprovedBy::UserOnce));
        let (forged, _) = answer(
            &mut permission,
            tools,
            &backup,
            PermissionAnswer::AllowSession(0),
        )
        .await;
        let Err(ToolPermissionError::InvalidGrantOffer(0, 0)) = forged else {
            panic!("拒绝未签发选项")
        };
        assert_eq!(
            denial(check(&mut permission, tools, &backup).await).source,
            ToolDenialSource::PermissionCheck
        );
    }
    permission.set_mode(PermissionMode::DontAsk).unwrap();
    assert_eq!(
        denial(check(&mut permission, tools, &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
}

#[tokio::test]
async fn session_grants_bind_source_and_target_and_children_cannot_widen() {
    let set = execution::tools();
    let tools = set.registry();
    let [bytes, lines, mut backup] = recorded_calls();
    let mut parent = session(PermissionMode::Default, []);
    let spec = SubagentPermissionSpec {
        allowed_tools: Some([bytes.name.clone(), backup.name.clone()].into()),
        mode: Some(PermissionMode::Bypass),
        interaction: SubagentInteraction::BubbleAsk,
        ..SubagentPermissionSpec::default()
    };
    let mut child = parent.fork_for_subagent(&spec).unwrap();
    assert!(child.set_mode(PermissionMode::Bypass).is_err());
    assert!(child.replace_static_rules([]).is_err());
    let (result, offers) = answer(
        &mut child,
        tools,
        &backup,
        PermissionAnswer::AllowSession(0),
    )
    .await;
    assert_eq!(result.unwrap(), Decision::Execute(ApprovedBy::UserSession));
    assert!(!offers.first().unwrap().persistable);
    assert_eq!(
        check(&mut child, tools, &backup).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Session))
    );
    assert_eq!(
        denial(check(&mut parent, tools, &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    backup.input = bytes.input.clone();
    assert_eq!(
        denial(check(&mut child, tools, &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    let mut nested = child
        .fork_for_subagent(&SubagentPermissionSpec {
            allowed_tools: Some([bytes.name.clone(), lines.name.clone()].into()),
            disallowed_tools: [bytes.name.clone()].into(),
            ..SubagentPermissionSpec::default()
        })
        .unwrap();
    assert!(nested.set_mode(PermissionMode::Default).is_err());
    for call in [&bytes, &lines, &backup] {
        assert_eq!(
            denial(check(&mut nested, tools, call).await).source,
            ToolDenialSource::PermissionCheck
        );
    }

    let mut noninteractive = parent
        .fork_for_subagent(&SubagentPermissionSpec::default())
        .unwrap();
    assert_eq!(
        check(&mut noninteractive, tools, &bytes).await,
        Decision::Execute(ApprovedBy::Mode(PermissionMode::DontAsk))
    );
    parent.set_mode(PermissionMode::AcceptEdits).unwrap();
    assert_eq!(
        check(&mut parent, tools, &backup).await,
        Decision::Execute(ApprovedBy::Mode(PermissionMode::AcceptEdits))
    );

    // 刷新目录后，同名的动态来源不能继承内置工具的只读豁免。
    let mut metadata = libraries::builtin("rust", "lines", "源码行数");
    metadata.source = ToolSource::Dynamic(Namespace::try_new(Arc::from("rust")).unwrap());
    let updated = ToolRegistry::build([libraries::rust::with_metadata(metadata)]).unwrap();
    assert_eq!(
        denial(check(&mut parent, &updated, &lines).await).source,
        ToolDenialSource::PermissionCheck
    );
}

#[tokio::test]
async fn multiple_scopes_require_full_coverage_and_respect_boundaries() {
    let [_, _, backup] = recorded_calls();
    let set = execution::tools();
    let mut registry = analyzers();
    // 同一相对路径在源码读取和备份归档两个权限范围分别匹配。
    registry.register(
        ToolSource::Builtin,
        backup.name.clone(),
        Arc::new(InputAnalyzer {
            access: Access::Edit,
            fields: ["source", "archive"]
                .map(|kind| TargetField {
                    kind: Arc::from(kind),
                    pointer: Arc::from("/path"),
                })
                .into(),
        }),
    );
    let mut source = rule(RuleAction::Allow, ToolSelector::Access(Access::Edit));
    source.target = Some(target(
        "source",
        TargetPattern::BoundaryPrefix(Arc::from("src")),
    ));
    let mut archive = source.clone();
    archive.target = Some(target(
        "archive",
        TargetPattern::BoundaryPrefix(Arc::from("sr")),
    ));
    let mut permission = PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::DontAsk,
            ..PermissionConfig::default()
        },
        [source.clone(), archive.clone()],
        registry,
        None,
    )
    .unwrap();
    assert_eq!(
        denial(check(&mut permission, set.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    archive.target = Some(target("archive", TargetPattern::Glob(Arc::from("**/*.rs"))));
    permission
        .replace_static_rules([archive.clone(), source.clone()])
        .unwrap();
    assert_eq!(
        check(&mut permission, set.registry(), &backup).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Project))
    );
    archive.action = RuleAction::Deny;
    permission.replace_static_rules([archive, source]).unwrap();
    permission.set_mode(PermissionMode::Bypass).unwrap();
    assert_eq!(
        denial(check(&mut permission, set.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
}

#[tokio::test]
async fn cancellation_during_approval_wins_over_an_already_queued_answer() {
    let [_, _, backup] = recorded_calls();
    let tools = execution::tools();
    let mut permission = session(PermissionMode::Default, []);
    let (sender, mut requests) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    let mut engine = PermissionEngine {
        session: &mut permission,
        tools: tools.registry(),
        history: &Context::new(),
        cancel: &cancel,
        approvals: Some(&sender),
        reviewer: None,
    };
    let (result, ()) = tokio::join!(engine.check(&backup), async {
        let request = requests.recv().await.unwrap();
        request
            .respond_to
            .send(PermissionAnswer::AllowSession(0))
            .unwrap();
        cancel.cancel();
    });
    assert_eq!(denial(result.unwrap()).source, ToolDenialSource::Cancelled);
    assert_eq!(
        denial(check(&mut permission, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    let (result, _) = answer(
        &mut permission,
        tools.registry(),
        &backup,
        PermissionAnswer::Deny(UserDenial {
            feedback: Some(include_str!("../README.md").to_owned()),
            ends_turn: true,
        }),
    )
    .await;
    let refusal = denial(result.unwrap());
    assert_eq!(refusal.source, ToolDenialSource::User);
    assert!(refusal.ends_turn);
    assert_eq!(
        refusal.reason,
        aelita_types::truncate_bytes(include_str!("../README.md").trim(), 1024)
    );
}

#[tokio::test]
async fn path_rules_follow_the_actual_file_across_parent_components() {
    let tools = libraries::local_tools();
    let [mut bytes, _, _] = recorded_calls();
    let file = Path::new(bytes.input.as_value()["path"].as_str().unwrap());
    let source = file.parent().unwrap();
    let readme = Path::new("README.md");
    // 使用同一个真实文件的两种写法，模拟调用参数被改写后仍指向目录外的文件。
    let redirected = source.join("..").join(readme);
    assert_eq!(
        redirected.canonicalize().unwrap(),
        readme.canonicalize().unwrap()
    );
    let mut allow = rule(RuleAction::Allow, ToolSelector::Exact(bytes.name.clone()));
    allow.target = Some(target(
        "path",
        TargetPattern::BoundaryPrefix(Arc::from(source.to_str().unwrap())),
    ));
    // 关闭只读豁免后，能否执行只取决于实际路径是否命中。
    let mut permission = PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::DontAsk,
            auto_allow_read_only: false,
            ..PermissionConfig::default()
        },
        [allow],
        analyzers(),
        None,
    )
    .unwrap();
    assert_eq!(
        check(&mut permission, &tools, &bytes).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Project))
    );
    let mut input = bytes.input.as_value().clone();
    input["path"] = serde_json::to_value(&redirected).unwrap();
    bytes.input = ToolInput::new(input);
    assert_eq!(
        denial(check(&mut permission, &tools, &bytes).await).source,
        ToolDenialSource::PermissionCheck
    );
    permission.set_mode(PermissionMode::Bypass).unwrap();
    for pattern in [
        TargetPattern::Exact(Arc::from(readme.to_str().unwrap())),
        TargetPattern::Glob(Arc::from("README.*")),
    ] {
        let mut block = rule(RuleAction::Deny, ToolSelector::Any);
        block.target = Some(target("path", pattern));
        permission.replace_static_rules([block]).unwrap();
        assert_eq!(
            denial(check(&mut permission, &tools, &bytes).await).source,
            ToolDenialSource::PermissionCheck
        );
    }
    #[cfg(windows)]
    {
        let mut input = bytes.input.as_value().clone();
        input["path"] = redirected
            .to_str()
            .unwrap()
            .replace("\\..", "/..")
            .to_ascii_lowercase()
            .into();
        bytes.input = ToolInput::new(input);
        assert_eq!(
            denial(check(&mut permission, &tools, &bytes).await).source,
            ToolDenialSource::PermissionCheck
        );
        let mut block = rule(RuleAction::Deny, ToolSelector::Any);
        block.target = Some(TargetMatcher {
            kind: None,
            pattern: TargetPattern::Glob(Arc::from("README.*")),
        });
        permission.replace_static_rules([block]).unwrap();
        assert_eq!(
            denial(check(&mut permission, &tools, &bytes).await).source,
            ToolDenialSource::PermissionCheck
        );
    }
}

#[tokio::test]
async fn missing_semantics_and_invalid_target_do_not_bypass_a_restriction() {
    let tools = execution::tools();
    let [bytes, _, _] = recorded_calls();
    let mut block = rule(RuleAction::Deny, ToolSelector::Exact(bytes.name.clone()));
    block.target = Some(target(
        "path",
        TargetPattern::Exact(Arc::from(bytes.input.as_value()["path"].as_str().unwrap())),
    ));
    let mut unclassified = PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::Bypass,
            ..PermissionConfig::default()
        },
        [block],
        AnalyzerRegistry::default(),
        None,
    )
    .unwrap();
    assert_eq!(
        denial(check(&mut unclassified, tools.registry(), &bytes).await).source,
        ToolDenialSource::PermissionCheck
    );

    // 真实录制输入是对象。将工具配置为要求根节点为字符串时必须报告契约错误。
    let mut analyzers = AnalyzerRegistry::default();
    analyzers.register_source(
        ToolSource::Builtin,
        Arc::new(InputAnalyzer {
            access: Access::ReadOnly,
            fields: Box::new([TargetField {
                kind: Arc::from("path"),
                pointer: Arc::from(""),
            }]),
        }),
    );
    let mut session =
        PermissionSession::try_new(PermissionConfig::default(), [], analyzers, None).unwrap();
    let mut engine = PermissionEngine {
        session: &mut session,
        tools: tools.registry(),
        history: &Context::new(),
        cancel: &CancellationToken::new(),
        approvals: None,
        reviewer: None,
    };
    let Err(ToolPermissionError::InvalidTarget(name, pointer)) = engine.check(&bytes).await else {
        panic!("目标提取失败时不得享受只读豁免")
    };
    assert_eq!(name, bytes.name);
    assert!(pointer.is_empty());
}

#[tokio::test]
async fn approval_disconnect_and_explicit_cancel_cannot_create_grants() {
    let tools = execution::tools();
    let [_, _, backup] = recorded_calls();
    let mut permission = session(PermissionMode::Default, []);
    let (sender, mut requests) = mpsc::channel(1);
    let mut engine = PermissionEngine {
        session: &mut permission,
        tools: tools.registry(),
        history: &Context::new(),
        cancel: &CancellationToken::new(),
        approvals: Some(&sender),
        reviewer: None,
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(engine.check(&backup), async {
            drop(requests.recv().await.unwrap());
        })
    })
    .await
    .unwrap();
    let Err(ToolPermissionError::AnswerDropped(_)) = result else {
        panic!("审批端未回复就退出时必须保留错误")
    };
    drop(requests);
    let Err(ToolPermissionError::ApprovalClosed) = engine.check(&backup).await else {
        panic!("已关闭的审批通道不能发起新审批")
    };
    let (cancelled, _) = answer(
        &mut permission,
        tools.registry(),
        &backup,
        PermissionAnswer::Cancel,
    )
    .await;
    assert_eq!(
        denial(cancelled.unwrap()).source,
        ToolDenialSource::Cancelled
    );
    assert_eq!(
        denial(check(&mut permission, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
}

#[test]
fn child_mode_is_bounded_after_policy_intersection() {
    let lock = PolicyLock {
        max_mode: Some(PermissionMode::Auto),
        ..PolicyLock::default()
    }
    .tighten(PolicyLock {
        forbid_auto: true,
        ..PolicyLock::default()
    });
    let clamped = lock.clamp_mode(PermissionMode::Bypass);
    assert_eq!(clamped, PermissionMode::Default);
    lock.check_mode(clamped).unwrap();
    let parent = PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::Bypass,
            policy_lock: PolicyLock {
                forbid_auto: true,
                ..PolicyLock::default()
            },
            ..PermissionConfig::default()
        },
        [],
        analyzers(),
        None,
    )
    .unwrap();
    let mut child = parent
        .fork_for_subagent(&SubagentPermissionSpec {
            mode: Some(PermissionMode::Auto),
            interaction: SubagentInteraction::BubbleAsk,
            ..SubagentPermissionSpec::default()
        })
        .unwrap();
    assert!(child.set_mode(PermissionMode::Auto).is_err());
    assert!(child.set_mode(PermissionMode::AcceptEdits).is_err());
    assert_eq!(
        PermissionMode::Auto.meet(PermissionMode::AcceptEdits),
        PermissionMode::Default
    );
}

#[tokio::test]
async fn overwrite_requires_confirmation_before_it_reaches_the_executor() {
    let tools = execution::tools();
    let [bytes, _, mut backup] = recorded_calls();
    let dir = execution::workspace_temp();
    let destination = dir.path().join("backup.rs");
    fs::copy("README.md", &destination).unwrap();
    backup.input = bytes.input;
    let mut registry = analyzers();
    // 当前工具库会覆盖已存在的备份。按覆盖操作配置后不能使用一般编辑豁免。
    registry.register(
        ToolSource::Builtin,
        backup.name.clone(),
        path_analyzer(Access::Destructive),
    );
    let mut permission = PermissionSession::try_new(
        PermissionConfig {
            mode: PermissionMode::AcceptEdits,
            ..PermissionConfig::default()
        },
        [],
        registry,
        None,
    )
    .unwrap();
    assert_eq!(
        denial(check(&mut permission, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    permission.set_mode(PermissionMode::Auto).unwrap();
    let (decision, offers) = answer(
        &mut permission,
        tools.registry(),
        &backup,
        PermissionAnswer::AllowOnce,
    )
    .await;
    assert_eq!(decision.unwrap(), Decision::Execute(ApprovedBy::UserOnce));
    assert!(offers.is_empty());
    let (tx, mut notices) = mpsc::unbounded_channel();
    let mut executor = ToolExecutor::new(
        execution::config(Arc::clone(&tools), dir.path()),
        move |info| {
            tx.send(info.order).unwrap();
        },
    );
    executor.add(backup).await.unwrap();
    let results = executor.wait_all().await.unwrap();
    assert!(!results.first().unwrap().tool_result.is_error);
    assert_eq!(notices.recv().await, Some(0));
    assert_eq!(
        fs::read(destination).unwrap(),
        fs::read("src/lib.rs").unwrap()
    );
}

#[tokio::test]
async fn registered_read_only_call_has_no_per_check_heap_allocation() {
    let [bytes, _, _] = recorded_calls();
    let tools = execution::tools();
    let mut permission = session(
        PermissionMode::Default,
        [rule(
            RuleAction::Allow,
            ToolSelector::Exact(bytes.name.clone()),
        )],
    );
    let mut engine = PermissionEngine {
        session: &mut permission,
        tools: tools.registry(),
        history: &Context::new(),
        cancel: &CancellationToken::new(),
        approvals: None,
        reviewer: None,
    };
    let measurement = allocation::Measurement::start();
    for _ in 0..1024 {
        assert_eq!(
            engine.check(&bytes).await.unwrap(),
            Decision::Execute(ApprovedBy::Rule(RuleLayer::Project))
        );
    }
    assert_eq!(measurement.report("工具目录解析、参数检测与权限裁决"), 0);
}
