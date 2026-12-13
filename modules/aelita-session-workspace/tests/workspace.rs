use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_permission::PermissionMode;
use aelita_session_workspace::{
    DEFAULT_PROJECT_ROOT_MARKERS, RegistryOptions, SessionScope, TrustConfirmation, TrustDecision,
    Workspace, WorkspaceAccessRequest, WorkspaceError, WorkspacePolicy, WorkspaceRegistration,
    WorkspaceRegistry,
};
use aelita_types::id::{PromptSegmentSource, SessionId};
use aelita_types::prompt::SystemPromptSegment;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct Project {
    _temp: TempDir,
    home: AbsolutePathBuf,
    state: AbsolutePathBuf,
    main: AbsolutePathBuf,
    linked: AbsolutePathBuf,
}

impl Project {
    fn new() -> TestResult<Self> {
        let temp = tempfile::tempdir()?;
        let base = AbsolutePathBuf::from_absolute_path_checked(temp.path())?.canonicalize()?;
        let home = base.join("home");
        let state = base.join("state");
        let main = base.join("aelita");
        let linked = base.join("aelita-worktree");
        fs::create_dir(&home)?;
        fs::create_dir(&state)?;
        init_repo(&main)?;
        git(
            &main,
            &["add", "--", "AGENTS.md", "modules/README.md"].map(OsStr::new),
        )?;
        git(
            &main,
            &["commit", "--quiet", "-m", "Aelita project files"].map(OsStr::new),
        )?;
        git(
            &main,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--quiet"),
                OsStr::new("--detach"),
                linked.as_os_str(),
            ],
        )?;
        Ok(Self {
            _temp: temp,
            home,
            state,
            main,
            linked,
        })
    }

    fn open(&self, markers: &[&str]) -> Result<WorkspaceRegistry, WorkspaceError> {
        WorkspaceRegistry::open(RegistryOptions {
            user_state_dir: &self.state,
            home_dir: &self.home,
            project_root_markers: markers,
            busy_timeout: Duration::from_secs(5),
        })
    }
}

fn repo_root() -> AbsolutePathBuf {
    AbsolutePathBuf::resolve_path_against_base("../..", env!("CARGO_MANIFEST_DIR"))
}

fn init_repo(path: &Path) -> TestResult {
    fs::create_dir_all(path.join("modules"))?;
    let source = repo_root();
    fs::copy(source.join("AGENTS.md"), path.join("AGENTS.md"))?;
    fs::copy(
        source.join("modules/README.md"),
        path.join("modules/README.md"),
    )?;
    git(path, &["init", "--quiet", "--template="].map(OsStr::new))
}

fn git(path: &Path, arguments: &[&OsStr]) -> TestResult {
    // 使用 Git 本身创建 checkout 与管理文件，并在临时目录内隔离全局 Git 设置。
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .args([
            "-c",
            "user.name=Aelita",
            "-c",
            "user.email=workspace-tests@aelita.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(arguments)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(())
}

fn register(registry: &WorkspaceRegistry, directory: &AbsolutePathBuf) -> TestResult<Workspace> {
    Ok(registry.register(WorkspaceRegistration {
        working_directory: directory,
        additional_roots: &[],
    })?)
}

#[test]
fn checkout_bindings_and_archive_survive_reopen() -> TestResult {
    let project = Project::new()?;
    let main_session = SessionId::now_v7();
    let linked_session = SessionId::now_v7();
    {
        let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
        let registered = registry.register(WorkspaceRegistration {
            working_directory: &project.main.join("modules"),
            additional_roots: &[
                project.main.clone(),
                project.linked.clone(),
                project.linked.clone(),
            ],
        })?;
        assert_eq!(registered.location.root, project.main);
        assert_eq!(
            registered.additional_roots,
            BTreeSet::from([project.linked.clone()])
        );
        let linked = register(&registry, &project.linked)?;
        assert_eq!(
            linked.location.main_repository.as_ref(),
            Some(&project.main)
        );
        assert_eq!(
            registry.workspace_for_path(&project.linked.join("modules/README.md"))?,
            Some(linked),
        );

        registry.bind_session(main_session, &project.main.join("modules"))?;
        registry.bind_session(linked_session, &project.linked)?;
        registry.set_archived(linked_session, true)?;
        registry.bind_session(linked_session, &project.linked.join("modules"))?;
        match registry.bind_session(linked_session, &project.main) {
            Err(WorkspaceError::SessionAlreadyBound(id)) => assert_eq!(id, linked_session),
            other => return Err(io::Error::other(format!("绑定冲突结果 {other:?}")).into()),
        }
    }
    let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    assert_eq!(registry.workspaces()?.len(), 2);
    assert_eq!(
        registry
            .sessions(SessionScope::Workspace(&project.linked), Some(false))?
            .len(),
        0
    );
    let archived = registry.sessions(SessionScope::Repository(&project.main), Some(true))?;
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].session_id, linked_session);
    assert_eq!(archived[0].workspace_root, project.linked);
    assert_eq!(
        registry
            .sessions(SessionScope::Repository(&project.linked), None)?
            .len(),
        2
    );
    match registry.unregister(&project.linked) {
        Err(WorkspaceError::WorkspaceInUse(root, _)) => assert_eq!(root, project.linked),
        other => return Err(io::Error::other(format!("注销结果 {other:?}")).into()),
    }
    assert_eq!(registry.session(linked_session)?.as_ref(), archived.first());
    assert!(registry.unbind_session(linked_session)?);
    assert!(registry.unregister(&project.linked)?);
    Ok(())
}

#[test]
fn project_policy_follows_live_checkout_trust() -> TestResult {
    let project = Project::new()?;
    let nested = project.main.join("modules");
    init_repo(&nested)?;
    let other = project.home.join("checkout-with-copied-pointer");
    fs::create_dir(&other)?;
    fs::copy(project.linked.join(".git"), other.join(".git"))?;
    let markers = [Path::new("AGENTS.md")];
    {
        let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
        register(&registry, &project.main)?;
        register(&registry, &project.linked)?;
        assert_eq!(registry.workspace_for_path(&nested)?, None);
        register(&registry, &nested)?;
        register(&registry, &other)?;
        let rule = SystemPromptSegment {
            source: PromptSegmentSource::try_new(Arc::from("AGENTS.md"))?,
            content: Arc::from(fs::read_to_string(repo_root().join("AGENTS.md"))?),
            cache_control: None,
        };
        let policy = WorkspacePolicy {
            model: None,
            reasoning_effort: None,
            initial_mode: None,
            permission_ceiling: Some(PermissionMode::ReadOnly),
            rules: vec![rule],
            plugin_overrides: BTreeMap::new(),
        };
        registry.set_policy(&project.linked, Some(&policy))?;
        let elevated = WorkspacePolicy {
            permission_ceiling: Some(PermissionMode::Auto),
            ..policy
        };
        match registry.set_policy(&project.linked, Some(&elevated)) {
            Err(WorkspaceError::InvalidPermissionCeiling(mode)) => {
                assert_eq!(mode, PermissionMode::Auto);
            }
            other => return Err(io::Error::other(format!("权限上限更新结果 {other:?}")).into()),
        }
        let access = registry.access(WorkspaceAccessRequest {
            workspace_root: &project.linked,
            global_permission_mode: PermissionMode::AcceptEdits,
            temporary_trust: None,
            risk_markers: &markers,
        })?;
        assert_eq!(access.trust_root, project.main);
        assert_eq!(access.trust, None);
        assert_eq!(
            access.risk_markers,
            Some(vec![project.linked.join("AGENTS.md")])
        );
        assert_eq!(access.permission_mode, PermissionMode::ReadOnly);
        assert!(access.policy.is_none());
        registry.set_trust(
            &project.linked,
            TrustConfirmation {
                trust_root: &access.trust_root,
                decision: TrustDecision::Trusted,
            },
        )?;
    }
    let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    let access = |root| {
        registry.access(WorkspaceAccessRequest {
            workspace_root: root,
            global_permission_mode: PermissionMode::Default,
            temporary_trust: None,
            risk_markers: &markers,
        })
    };
    assert_eq!(access(&project.main)?.trust, Some(TrustDecision::Trusted));
    assert_eq!(
        access(&project.linked)?
            .policy
            .map(|policy| policy.rules.len()),
        Some(1)
    );
    assert_eq!(access(&nested)?.trust, None);
    assert_eq!(access(&other)?.trust, None);
    registry.set_trust(
        &project.main,
        TrustConfirmation {
            trust_root: &project.main,
            decision: TrustDecision::Denied,
        },
    )?;
    assert_eq!(access(&project.linked)?.trust, Some(TrustDecision::Denied));
    assert!(access(&project.linked)?.policy.is_none());
    registry.set_trust(
        &project.main,
        TrustConfirmation {
            trust_root: &project.main,
            decision: TrustDecision::Trusted,
        },
    )?;

    git(
        &project.main,
        &[
            OsStr::new("worktree"),
            OsStr::new("remove"),
            project.linked.as_os_str(),
        ],
    )?;
    init_repo(&project.linked)?;
    let replacement = access(&project.linked)?;
    assert_eq!(replacement.trust_root, project.linked);
    assert_eq!(replacement.trust, None);
    assert!(replacement.policy.is_none());
    match registry.set_trust(
        &project.linked,
        TrustConfirmation {
            trust_root: &project.main,
            decision: TrustDecision::Trusted,
        },
    ) {
        Err(WorkspaceError::TrustRootChanged(previous, current)) => {
            assert_eq!(previous, project.main);
            assert_eq!(current, project.linked);
        }
        other => return Err(io::Error::other(format!("旧信任确认的写入结果 {other:?}")).into()),
    }
    assert_eq!(access(&project.linked)?.trust, None);
    assert!(registry.unregister(&project.main)?);
    fs::rename(&project.main, project.home.join("aelita-retired"))?;
    assert!(registry.revoke_trust(&project.main)?);
    Ok(())
}

#[test]
fn home_boundary_and_marker_absence_keep_trust_explicit() -> TestResult {
    let project = Project::new()?;
    init_repo(&project.home)?;
    let directory = project.home.join("modules");
    let markers = [Path::new("AGENTS.md")];
    let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    assert_eq!(register(&registry, &directory)?.location.root, directory);
    register(&registry, &project.home)?;
    match registry.set_trust(
        &project.home,
        TrustConfirmation {
            trust_root: &project.home,
            decision: TrustDecision::Trusted,
        },
    ) {
        Err(WorkspaceError::TemporaryTrustOnly(root)) => assert_eq!(root, project.home),
        other => return Err(io::Error::other(format!("主目录信任结果 {other:?}")).into()),
    }
    let temporary = registry.access(WorkspaceAccessRequest {
        workspace_root: &project.home,
        global_permission_mode: PermissionMode::Default,
        temporary_trust: Some(TrustConfirmation {
            trust_root: &project.home,
            decision: TrustDecision::Trusted,
        }),
        risk_markers: &markers,
    })?;
    assert_eq!(temporary.trust, Some(TrustDecision::Trusted));
    assert!(!temporary.can_persist_trust);
    let access = |root| {
        registry.access(WorkspaceAccessRequest {
            workspace_root: root,
            global_permission_mode: PermissionMode::Default,
            temporary_trust: None,
            risk_markers: &markers,
        })
    };
    assert_eq!(access(&project.home)?.trust, None);
    assert_eq!(access(&directory)?.risk_markers, Some(Vec::new()));
    fs::copy(repo_root().join("AGENTS.md"), directory.join("AGENTS.md"))?;
    let updated = access(&directory)?;
    assert_eq!(updated.trust, None);
    assert_eq!(
        updated.risk_markers,
        Some(vec![directory.join("AGENTS.md")])
    );
    let in_repo = WorkspaceRegistry::open(RegistryOptions {
        user_state_dir: &project.main.join("modules"),
        home_dir: &project.home,
        project_root_markers: DEFAULT_PROJECT_ROOT_MARKERS,
        busy_timeout: Duration::from_secs(5),
    });
    match in_repo {
        Err(WorkspaceError::StateInsideWorkspace(path)) => {
            assert_eq!(path, project.main.join("modules"))
        }
        Err(error) => return Err(error.into()),
        Ok(_) => return Err(io::Error::other("仓库子目录被用作用户状态目录").into()),
    }

    let exact = project.open(&[])?;
    assert_eq!(
        register(&exact, &project.linked.join("modules"))?
            .location
            .root,
        project.linked.join("modules")
    );
    let by_marker = project.open(&["AGENTS.md"])?;
    assert_eq!(
        register(&by_marker, &project.linked.join("modules"))?
            .location
            .root,
        project.linked,
    );
    Ok(())
}

#[test]
fn concurrent_hosts_commit_without_losing_session_bindings() -> TestResult {
    let project = Project::new()?;
    let registry = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    register(&registry, &project.main)?;
    register(&registry, &project.linked)?;
    let single = SessionId::now_v7();
    let main_only = SessionId::now_v7();
    let linked_only = SessionId::now_v7();
    let start = Barrier::new(2);
    let first = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    let second = project.open(DEFAULT_PROJECT_ROOT_MARKERS)?;
    let main_root = &project.main;
    let linked_root = &project.linked;
    let start = &start;
    let (main, linked) = thread::scope(|scope| {
        let main = scope.spawn(move || {
            start.wait();
            first.bind_session(main_only, main_root)?;
            first.bind_session(single, main_root)
        });
        let linked = scope.spawn(move || {
            start.wait();
            second.bind_session(linked_only, linked_root)?;
            second.bind_session(single, linked_root)
        });
        (main.join(), linked.join())
    });
    let main = main.map_err(|fault| io::Error::other(format!("主仓写入线程中止 {fault:?}")))?;
    let linked =
        linked.map_err(|fault| io::Error::other(format!("worktree 写入线程中止 {fault:?}")))?;
    let winner = match (main, linked) {
        (Ok(()), Err(WorkspaceError::SessionAlreadyBound(id))) if id == single => project.main,
        (Err(WorkspaceError::SessionAlreadyBound(id)), Ok(())) if id == single => project.linked,
        other => return Err(io::Error::other(format!("并发绑定结果 {other:?}")).into()),
    };
    assert_eq!(
        registry
            .session(single)?
            .map(|session| session.workspace_root),
        Some(winner.clone())
    );
    assert_eq!(
        registry
            .sessions(SessionScope::Repository(&winner), None)?
            .len(),
        3
    );
    Ok(())
}
