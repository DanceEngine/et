//! `SessionPaths`、`SessionMeta`、`repair_context_for_resume`、`build_forked_data` 与原子存储单元测试。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::str_to_string,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use aelita_absolute_path::AbsolutePathBuf;
use aelita_events::SessionOrigin;
use aelita_session::storage::save_session_atomic;
use aelita_session::{
    DeferredRecord, ForkRange, ForkRequest, SESSION_CONTEXT_FILE_NAME, SESSION_META_FILE_NAME,
    SessionError, SessionIdentity, SessionMeta, SessionPaths, SessionStorageError,
    build_forked_data, build_forked_data_owned, ensure_session_not_exists, load_session,
    repair_context_for_resume,
};
use aelita_types::basic_types::{ContentBlock, Text, ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::{AssistantItem, Context, ConversationItem, ToolResultItem, UserItem};
use aelita_types::id::{
    ModelId, PromptId, ResponseId, SessionId, Timestamp, ToolCallId, ToolName, TurnIndex,
};
use aelita_types::prompt::{Delivery, Prompt, PromptContent, PromptSource, TrustLevel};
use aelita_types::protocol::{ReasoningEffort, Usage};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::fs as tokio_fs;

fn temp_dir_in_target() -> TempDir {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&base).expect("create target tmp dir");
    tempfile::tempdir_in(&base).expect("create test tempdir")
}

fn abs_path(dir: &TempDir, sub: &str) -> AbsolutePathBuf {
    AbsolutePathBuf::from_absolute_path_checked(dir.path().join(sub)).expect("abs path")
}

fn sample_identity(dir: &TempDir) -> SessionIdentity {
    SessionIdentity {
        id: SessionId::now_v7(),
        name: Some(Arc::from("primary-session")),
        cwd: abs_path(dir, "workspace"),
        origin: SessionOrigin::Created,
        parent: None,
        depth: 0,
        created_at: Timestamp::new(1_700_000_000_000),
    }
}

fn user_item(text: &str) -> ConversationItem {
    let prompt = Prompt {
        id: PromptId::now_v7(),
        source: PromptSource::User,
        delivery: Delivery::Steering,
        created_at: Timestamp::new(1_700_000_000_001),
        trust: TrustLevel::Human,
        content: vec![PromptContent::Text(Text::plain(text))],
    };
    ConversationItem::User(UserItem::from_prompt(prompt))
}

fn assistant_text(text: &str) -> ConversationItem {
    ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_700_000_000_002),
        ModelId::try_new(Arc::from("test-model")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::Text(Text::plain(text))],
    ))
}

fn assistant_tool_use(call_id: &str, tool: &str) -> ConversationItem {
    let tu = ToolUse::new(
        ToolCallId::try_new(Arc::from(call_id)).unwrap(),
        ToolName::try_new(Arc::from(tool)).unwrap(),
        ToolInput::new(json!({"k": "v"})),
    );
    ConversationItem::Assistant(AssistantItem::new(
        ResponseId::now_v7(),
        Timestamp::new(1_700_000_000_003),
        ModelId::try_new(Arc::from("test-model")).unwrap(),
        ReasoningEffort::None,
        vec![ContentBlock::ToolUse(tu)],
    ))
}

fn tool_result(call_id: &str, text: &str) -> ConversationItem {
    ConversationItem::ToolResult(ToolResultItem {
        tool_call_id: ToolCallId::try_new(Arc::from(call_id)).unwrap(),
        content: vec![ToolExecOutput::text(text, None)],
        is_error: false,
        cache_control: None,
    })
}

#[test]
fn s1_session_paths_derives_absolute_files_and_rejects_relative_path() {
    let err = SessionPaths::try_from_dir("relative/session/dir").unwrap_err();
    assert!(matches!(err, SessionStorageError::InvalidPath { .. }));

    let tmp = temp_dir_in_target();
    let base = tmp.path().join("ses-001");
    let paths = SessionPaths::try_from_dir(&base).expect("valid absolute base");

    assert!(paths.dir.is_absolute());
    assert!(paths.meta.is_absolute());
    assert!(paths.context.is_absolute());
    assert_eq!(
        paths.meta.file_name().and_then(|s| s.to_str()),
        Some(SESSION_META_FILE_NAME)
    );
    assert_eq!(
        paths.context.file_name().and_then(|s| s.to_str()),
        Some(SESSION_CONTEXT_FILE_NAME)
    );
    assert_eq!(paths.meta, paths.dir.join(SESSION_META_FILE_NAME));
    assert_eq!(paths.context, paths.dir.join(SESSION_CONTEXT_FILE_NAME));
}

#[test]
fn s2_session_meta_json_contains_only_persistent_facts_no_mode_or_seq() {
    let tmp = temp_dir_in_target();
    let mut meta = SessionMeta::new(sample_identity(&tmp));
    meta.usage = Usage {
        prompt_tokens: 100,
        completion_tokens: 40,
        total_tokens: 140,
        ..Usage::default()
    };
    meta.next_turn = TurnIndex::new(3);
    meta.discovered_tools
        .push(ToolName::try_new(Arc::from("read_file")).unwrap());

    let value: Value = serde_json::to_value(&meta).expect("serialize meta");
    let obj = value.as_object().expect("meta json object");
    assert!(obj.contains_key("identity"));
    assert!(obj.contains_key("usage"));
    assert!(obj.contains_key("next_turn"));
    assert!(obj.contains_key("discovered_tools"));
    assert!(!obj.contains_key("mode"), "meta.json must not persist mode");
    assert!(!obj.contains_key("seq"), "meta.json must not persist seq");
    assert!(
        !obj.contains_key("config"),
        "meta.json must not persist config"
    );

    let roundtrip: SessionMeta = serde_json::from_value(value.clone()).expect("deserialize meta");
    assert_eq!(roundtrip, meta);

    // `deny_unknown_fields` 拒绝外部把 mode/seq/config 塞进 meta.json。
    let mut polluted = value;
    polluted
        .as_object_mut()
        .unwrap()
        .insert("mode".to_string(), json!("exec"));
    assert!(serde_json::from_value::<SessionMeta>(polluted).is_err());
}

#[test]
fn s3_identity_lineage_validation_rejects_invalid_combinations() {
    let tmp = temp_dir_in_target();
    let mut blank = sample_identity(&tmp);
    blank.name = Some(Arc::from("   "));
    assert!(matches!(blank.validate(2), Err(SessionError::BlankName)));

    let mut depth_mismatch = sample_identity(&tmp);
    depth_mismatch.depth = 1;
    assert!(matches!(
        depth_mismatch.validate(2),
        Err(SessionError::InvalidLineage { .. })
    ));

    let mut depth_exceeded = sample_identity(&tmp);
    depth_exceeded.parent = Some(SessionId::now_v7());
    depth_exceeded.depth = 3;
    assert!(matches!(
        depth_exceeded.validate(2),
        Err(SessionError::DepthExceeded {
            depth: 3,
            max_agent_depth: 2
        })
    ));

    let mut self_parent = sample_identity(&tmp);
    self_parent.parent = Some(self_parent.id);
    self_parent.depth = 1;
    assert!(matches!(
        self_parent.validate(2),
        Err(SessionError::InvalidLineage { .. })
    ));

    let mut self_fork = sample_identity(&tmp);
    self_fork.origin = SessionOrigin::Forked {
        parent_session_id: self_fork.id,
    };
    assert!(matches!(
        self_fork.validate(2),
        Err(SessionError::InvalidLineage { .. })
    ));
}

#[tokio::test]
async fn s4_atomic_save_load_roundtrip_and_already_exists_guard() {
    let tmp = temp_dir_in_target();
    let paths = SessionPaths::from_dir(abs_path(&tmp, "session-roundtrip"));

    ensure_session_not_exists(&paths)
        .await
        .expect("empty path allowed");

    let mut meta = SessionMeta::new(sample_identity(&tmp));
    meta.usage.total_tokens = 256;
    meta.next_turn = TurnIndex::new(2);
    meta.discovered_tools
        .push(ToolName::try_new(Arc::from("grep")).unwrap());
    meta.deferred_call = Some(DeferredRecord {
        turn: TurnIndex::new(1),
        ordinal: 0,
        tool_call: ToolUse::new(
            ToolCallId::try_new(Arc::from("call_defer_1")).unwrap(),
            ToolName::try_new(Arc::from("external_tool")).unwrap(),
            ToolInput::new(json!({"arg": 1})),
        ),
        placeholder: ToolResultItem {
            tool_call_id: ToolCallId::try_new(Arc::from("call_defer_1")).unwrap(),
            content: vec![ToolExecOutput::text("[deferred]", None)],
            is_error: false,
            cache_control: None,
        },
    });

    let mut ctx = Context::new();
    ctx.push(user_item("hello"));
    ctx.push(assistant_text("world"));

    save_session_atomic(&paths, &meta, &ctx)
        .await
        .expect("atomic save");

    // 确认无残留 `.tmp` 文件。
    let mut entries = tokio_fs::read_dir(paths.dir.as_path())
        .await
        .expect("read_dir");
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await.expect("next_entry") {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    assert_eq!(names, vec!["context.json", "meta.json"]);

    let (loaded_meta, loaded_ctx) = load_session(&paths).await.expect("load session");
    assert_eq!(loaded_meta, meta);
    assert_eq!(loaded_ctx, ctx);

    let exists_err = ensure_session_not_exists(&paths).await.unwrap_err();
    assert!(matches!(
        exists_err,
        SessionStorageError::AlreadyExists { .. }
    ));
}

#[test]
fn s5_repair_context_for_resume_fixes_orphan_tool_calls_and_invalid_head() {
    let mut ctx = Context::new();
    // 头部孤儿工具结果 + 悬空工具调用。
    ctx.push(tool_result("orphan_0", "stale"));
    ctx.push(user_item("run tool"));
    ctx.push(assistant_tool_use("call_missing_1", "read"));

    let (repaired, summary) = repair_context_for_resume(ctx, Timestamp::new(1_700_000_000_100));
    assert!(summary.any_changed());
    assert_eq!(summary.removed_orphan_results, 1);
    assert_eq!(summary.inserted_synthetic_results, 1);
    assert!(matches!(
        repaired.conversations().first(),
        Some(ConversationItem::User(_))
    ));
    assert!(matches!(
        repaired.conversations().last(),
        Some(ConversationItem::ToolResult(r)) if r.tool_call_id.as_str() == "call_missing_1"
    ));
}

#[test]
fn s6_build_forked_data_supports_full_context_len_last_turns_and_rejects_invalid() {
    let tmp = temp_dir_in_target();
    let mut source_meta = SessionMeta::new(sample_identity(&tmp));
    source_meta.usage.total_tokens = 999;
    source_meta.next_turn = TurnIndex::new(4);
    source_meta
        .discovered_tools
        .push(ToolName::try_new(Arc::from("search")).unwrap());

    let mut ctx = Context::new();
    ctx.push(user_item("turn 1 user"));
    ctx.push(assistant_tool_use("call_1", "search"));
    ctx.push(tool_result("call_1", "hit 1"));
    ctx.push(assistant_text("turn 1 answer"));
    ctx.push(user_item("turn 2 user"));
    ctx.push(assistant_text("turn 2 answer"));

    // 1. Full fork
    let target_full = SessionPaths::from_dir(abs_path(&tmp, "fork-full"));
    let new_id = SessionId::now_v7();
    let (fork_meta, fork_ctx) = build_forked_data(
        &source_meta,
        &ctx,
        &ForkRequest {
            new_id,
            name: Some(Arc::from("branch-1")),
            target_paths: target_full,
            range: ForkRange::Full,
        },
        Timestamp::new(1_700_000_000_500),
    )
    .expect("full fork");
    assert_eq!(fork_meta.identity.id, new_id);
    assert_eq!(
        fork_meta.identity.origin,
        SessionOrigin::Forked {
            parent_session_id: source_meta.identity.id
        }
    );
    assert_eq!(fork_meta.identity.parent, None);
    assert_eq!(fork_meta.identity.depth, 0);
    assert_eq!(fork_meta.usage, Usage::default());
    assert_eq!(fork_meta.next_turn, TurnIndex::new(0));
    assert_eq!(fork_meta.deferred_call, None);
    assert_eq!(fork_meta.discovered_tools, source_meta.discovered_tools);
    assert_eq!(fork_ctx.len(), ctx.len());

    // 2. ContextLen 截断在 tool_use 之后（缺 tool_result），自动补齐 1:1 配对。
    let (_m2, truncated_ctx) = build_forked_data(
        &source_meta,
        &ctx,
        &ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: SessionPaths::from_dir(abs_path(&tmp, "fork-mid")),
            range: ForkRange::ContextLen(2),
        },
        Timestamp::new(1_700_000_000_501),
    )
    .expect("mid-tool fork");
    assert_eq!(truncated_ctx.len(), 3);
    assert!(matches!(
        truncated_ctx.conversations().last(),
        Some(ConversationItem::ToolResult(r)) if r.tool_call_id.as_str() == "call_1"
    ));

    // 3. LastTurns(1) 仅保留最后一轮对话。
    let (_m3, last_turn_ctx) = build_forked_data(
        &source_meta,
        &ctx,
        &ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: SessionPaths::from_dir(abs_path(&tmp, "fork-last")),
            range: ForkRange::LastTurns(NonZeroUsize::new(1).unwrap()),
        },
        Timestamp::new(1_700_000_000_502),
    )
    .expect("last turn fork");
    assert_eq!(last_turn_ctx.len(), 2);
    assert_eq!(
        last_turn_ctx.conversations()[0].text_content(),
        "turn 2 user"
    );
    assert_eq!(
        last_turn_ctx.conversations()[1].text_content(),
        "turn 2 answer"
    );

    // 4. 越界 ContextLen 与自 fork 拒绝。
    let oob = build_forked_data(
        &source_meta,
        &ctx,
        &ForkRequest {
            new_id: SessionId::now_v7(),
            name: None,
            target_paths: SessionPaths::from_dir(abs_path(&tmp, "fork-oob")),
            range: ForkRange::ContextLen(99),
        },
        Timestamp::new(1_700_000_000_503),
    )
    .unwrap_err();
    assert!(matches!(oob, SessionError::InvalidForkPoint { .. }));

    let self_fork = build_forked_data(
        &source_meta,
        &ctx,
        &ForkRequest {
            new_id: source_meta.identity.id,
            name: None,
            target_paths: SessionPaths::from_dir(abs_path(&tmp, "fork-self")),
            range: ForkRange::Full,
        },
        Timestamp::new(1_700_000_000_504),
    )
    .unwrap_err();
    assert!(matches!(self_fork, SessionError::InvalidLineage { .. }));

    // 5. 零拷贝 build_forked_data_owned 与借用版结果完全一致。
    let owned_id = SessionId::now_v7();
    let owned_req = ForkRequest {
        new_id: owned_id,
        name: Some(Arc::from("owned-tail")),
        target_paths: SessionPaths::from_dir(abs_path(&tmp, "fork-owned")),
        range: ForkRange::LastTurns(NonZeroUsize::new(1).unwrap()),
    };
    let (borrowed_meta, borrowed_ctx) = build_forked_data(
        &source_meta,
        &ctx,
        &owned_req,
        Timestamp::new(1_700_000_000_505),
    )
    .unwrap();
    let (owned_meta, owned_ctx) = build_forked_data_owned(
        source_meta,
        ctx,
        owned_req,
        Timestamp::new(1_700_000_000_505),
    )
    .unwrap();
    assert_eq!(owned_meta, borrowed_meta);
    assert_eq!(owned_ctx, borrowed_ctx);
}
