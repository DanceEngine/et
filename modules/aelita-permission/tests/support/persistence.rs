//! 用独立临时目录保存真实授权，跨会话重读并撤销；借助文件系统错误验证写入顺序。

use std::path::PathBuf;

use futures::future::BoxFuture;
use tokio::fs;
use uuid::Uuid;

use super::*;

struct DirectoryStore(PathBuf);

impl PermissionStore for DirectoryStore {
    fn load_rules<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Vec<PermissionRule>, StoreError>> {
        Box::pin(async move {
            let mut entries = fs::read_dir(&self.0).await?;
            let mut rules = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                if cancel.is_cancelled() {
                    return Err(StoreError::Cancelled);
                }
                let record: PersistedGrant =
                    serde_json::from_slice(&fs::read(entry.path()).await?)?;
                rules.push(record.rule);
            }
            Ok(rules)
        })
    }

    fn save_grant<'a>(
        &'a self,
        grant: &'a PersistedGrant,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(StoreError::Cancelled);
            }
            fs::write(
                self.0.join(grant.id.to_string()),
                serde_json::to_vec(grant)?,
            )
            .await?;
            Ok(())
        })
    }

    fn revoke_grant<'a>(
        &'a self,
        id: Uuid,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(StoreError::Cancelled);
            }
            fs::remove_file(self.0.join(id.to_string())).await?;
            Ok(())
        })
    }
}

#[tokio::test]
async fn permanent_answer_survives_reopen_and_reload_preserves_static_user_rules() {
    let directory = execution::workspace_temp();
    let store: Arc<dyn PermissionStore> = Arc::new(DirectoryStore(directory.path().to_owned()));
    let tools = execution::tools();
    let [bytes, _, backup] = recorded_calls();
    let mut static_rule = rule(RuleAction::Deny, ToolSelector::Exact(bytes.name.clone()));
    static_rule.layer = RuleLayer::User;
    let open = || {
        PermissionSession::try_new(
            PermissionConfig::default(),
            [static_rule.clone()],
            analyzers(),
            Some(Arc::clone(&store)),
        )
        .unwrap()
    };
    let mut first = open();
    let (result, offers) = answer(
        &mut first,
        tools.registry(),
        &backup,
        PermissionAnswer::AllowAlways(0),
    )
    .await;
    assert_eq!(result.unwrap(), Decision::Execute(ApprovedBy::UserAlways));
    assert!(offers.first().unwrap().persistable);

    let cancel = CancellationToken::new();
    let mut second = open();
    assert_eq!(
        check(&mut second, tools.registry(), &backup).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::User))
    );
    assert_eq!(
        denial(check(&mut second, tools.registry(), &bytes).await).source,
        ToolDenialSource::PermissionCheck
    );
    let mut files = fs::read_dir(directory.path()).await.unwrap();
    let file = files.next_entry().await.unwrap().unwrap();
    let saved: PersistedGrant =
        serde_json::from_slice(&fs::read(file.path()).await.unwrap()).unwrap();
    assert_eq!(saved.rule.target, offers.first().unwrap().target);
    assert_eq!(
        saved.rule.tool,
        ToolSelector::Grant(ToolSource::Builtin, backup.name.clone(), Access::Edit)
    );
    store.revoke_grant(saved.id, &cancel).await.unwrap();
    assert_eq!(second.reload_from_store(&cancel).await.unwrap(), 0);
    assert_eq!(
        denial(check(&mut second, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    assert_eq!(
        denial(check(&mut second, tools.registry(), &bytes).await).source,
        ToolDenialSource::PermissionCheck
    );
    let restriction = rule(RuleAction::Deny, ToolSelector::Exact(backup.name.clone()));
    let saved = second
        .add_persistent_deny_rule(restriction, &cancel)
        .await
        .unwrap();
    second.set_mode(PermissionMode::Bypass).unwrap();
    assert_eq!(
        denial(check(&mut second, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );
    store.revoke_grant(saved.id, &cancel).await.unwrap();
    assert_eq!(second.reload_from_store(&cancel).await.unwrap(), 0);
    assert_eq!(
        check(&mut second, tools.registry(), &backup).await,
        Decision::Execute(ApprovedBy::Mode(PermissionMode::Bypass))
    );
}

#[tokio::test]
async fn a_grant_cannot_follow_a_new_provider_or_a_changed_target_contract() {
    let directory = execution::workspace_temp();
    let store: Arc<dyn PermissionStore> = Arc::new(DirectoryStore(directory.path().to_owned()));
    let [bytes, mut lines, _] = recorded_calls();
    lines.input = bytes.input;
    let original = libraries::local_tools();
    let mut metadata = libraries::builtin("rust", "lines", "源码行数");
    let dynamic = ToolSource::Dynamic(Namespace::try_new(Arc::from("rust")).unwrap());
    metadata.source = dynamic.clone();
    let replacement = ToolRegistry::build([libraries::rust::with_metadata(metadata)]).unwrap();
    let open = |registry| {
        PermissionSession::try_new(
            PermissionConfig {
                auto_allow_read_only: false,
                ..PermissionConfig::default()
            },
            [],
            registry,
            Some(Arc::clone(&store)),
        )
        .unwrap()
    };

    // 首次按整个工具授权。改为按文件授权后，不得扩大旧授权的范围。
    let mut initial = AnalyzerRegistry::default();
    initial.register(
        ToolSource::Builtin,
        lines.name.clone(),
        Arc::new(InputAnalyzer {
            access: Access::ReadOnly,
            fields: Box::new([]),
        }),
    );
    let mut session = open(initial);
    let (result, offers) = answer(
        &mut session,
        &original,
        &lines,
        PermissionAnswer::AllowAlways(0),
    )
    .await;
    assert_eq!(result.unwrap(), Decision::Execute(ApprovedBy::UserAlways));
    assert!(offers.first().unwrap().target.is_none());
    assert_eq!(
        check(&mut session, &original, &lines).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::User))
    );

    let mut registry = analyzers();
    registry.register(dynamic, lines.name.clone(), path_analyzer(Access::ReadOnly));
    let mut scoped = open(registry);
    assert_eq!(
        denial(check(&mut scoped, &original, &lines).await).source,
        ToolDenialSource::PermissionCheck
    );
    let (result, offers) = answer(
        &mut scoped,
        &original,
        &lines,
        PermissionAnswer::AllowSession(0),
    )
    .await;
    assert_eq!(result.unwrap(), Decision::Execute(ApprovedBy::UserSession));
    assert!(offers.first().unwrap().target.is_some());
    assert_eq!(
        check(&mut scoped, &original, &lines).await,
        Decision::Execute(ApprovedBy::Rule(RuleLayer::Session))
    );
    assert_eq!(
        denial(check(&mut scoped, &replacement, &lines).await).source,
        ToolDenialSource::PermissionCheck
    );
}

#[tokio::test]
async fn storage_failure_cannot_create_an_allow_or_remove_a_deny() {
    let directory = execution::workspace_temp();
    let path = directory.path().join("grants");
    fs::create_dir(&path).await.unwrap();
    let store = Arc::new(DirectoryStore(path.clone()));
    let cancel = CancellationToken::new();
    let tools = execution::tools();
    let [bytes, _, backup] = recorded_calls();
    let mut permission =
        PermissionSession::try_new(PermissionConfig::default(), [], analyzers(), Some(store))
            .unwrap();
    assert_eq!(permission.reload_from_store(&cancel).await.unwrap(), 0);
    // 模拟外部环境变化只需让实际存储目录离线，后续均为操作系统返回的 I/O 错误。
    fs::rename(&path, directory.path().join("offline"))
        .await
        .unwrap();
    let (result, _) = answer(
        &mut permission,
        tools.registry(),
        &backup,
        PermissionAnswer::AllowAlways(0),
    )
    .await;
    let Err(ToolPermissionError::StoreWrite(StoreError::Io(_))) = result else {
        panic!("永久允许必须先写入成功")
    };
    assert_eq!(
        denial(check(&mut permission, tools.registry(), &backup).await).source,
        ToolDenialSource::PermissionCheck
    );

    let restrict = rule(RuleAction::Deny, ToolSelector::Exact(bytes.name.clone()));
    let Err(ToolPermissionError::StoreWrite(StoreError::Io(_))) =
        permission.add_persistent_deny_rule(restrict, &cancel).await
    else {
        panic!("必须报告写入失败")
    };
    assert_eq!(
        denial(check(&mut permission, tools.registry(), &bytes).await).source,
        ToolDenialSource::PermissionCheck
    );
    let Err(ToolPermissionError::StoreQuery(StoreError::Io(_))) =
        permission.reload_from_store(&cancel).await
    else {
        panic!("必须报告读取失败")
    };
}

#[tokio::test]
async fn locked_child_and_missing_store_cannot_report_persistence_success() {
    let [_, _, backup] = recorded_calls();
    let tools = execution::tools();
    let mut parent = session(PermissionMode::Default, []);
    let restrict = rule(RuleAction::Deny, ToolSelector::Exact(backup.name.clone()));
    let cancel = CancellationToken::new();
    let Err(ToolPermissionError::NoStore) = parent
        .add_persistent_deny_rule(restrict.clone(), &cancel)
        .await
    else {
        panic!("未配置存储时不能声称永久拒绝")
    };
    let (result, offers) = answer(
        &mut parent,
        tools.registry(),
        &backup,
        PermissionAnswer::AllowAlways(0),
    )
    .await;
    assert!(!offers.first().unwrap().persistable);
    let Err(ToolPermissionError::GrantNotPersistable(0)) = result else {
        panic!("不得接受未签发的永久授权")
    };
    let mut child = parent
        .fork_for_subagent(&SubagentPermissionSpec::default())
        .unwrap();
    let Err(ToolPermissionError::PolicyLocked(_)) =
        child.add_persistent_deny_rule(restrict, &cancel).await
    else {
        panic!("子会话不能写入共享持久策略")
    };
}
