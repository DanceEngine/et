use aelita_apply_patch::run_with_args;
use aelita_path_uri::PathUri;
use pretty_assertions::assert_eq;
use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use tempfile::tempdir;

struct PatchRun {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn run_apply_patch_in_dir(dir: &Path, patch: &str) -> anyhow::Result<PatchRun> {
    let cwd = PathUri::from_host_native_path(dir)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit_code = run_with_args(
        [OsString::from("apply_patch"), OsString::from(patch)],
        &cwd,
        Cursor::new(Vec::<u8>::new()),
        &mut stdout,
        &mut stderr,
    );
    Ok(PatchRun {
        exit_code,
        stdout: String::from_utf8(stdout)?,
        stderr: String::from_utf8(stderr)?,
    })
}

fn assert_apply_patch_updates_file(
    file_name: &str,
    original: &[u8],
    patch: &str,
    expected: &[u8],
) -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let target_path = tmp.path().join(file_name);
    fs::write(&target_path, original)?;

    let run = run_apply_patch_in_dir(tmp.path(), patch)?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        format!("Success. Updated the following files:\nM {file_name}\n")
    );

    assert_eq!(fs::read(target_path)?, expected);
    Ok(())
}

fn resolved_under(root: &Path, path: &str) -> anyhow::Result<String> {
    let cwd = PathUri::from_host_native_path(root)?;
    Ok(cwd.join(path)?.inferred_native_path_string())
}

#[test]
fn test_apply_patch_cli_applies_multiple_operations() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let add_path = tmp.path().join("nested/new.txt");
    let modify_path = tmp.path().join("modify.txt");
    let delete_path = tmp.path().join("delete.txt");

    fs::write(&modify_path, "line1\nline2\n")?;
    fs::write(&delete_path, "obsolete\n")?;

    let patch = "*** Begin Patch\n*** Add File: nested/new.txt\n+created\n*** Delete File: delete.txt\n*** Update File: modify.txt\n@@\n-line2\n+changed\n*** End Patch";

    let run = run_apply_patch_in_dir(tmp.path(), patch)?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nA nested/new.txt\nM modify.txt\nD delete.txt\n"
    );

    assert_eq!(fs::read_to_string(add_path)?, "created\n");
    assert_eq!(fs::read_to_string(&modify_path)?, "line1\nchanged\n");
    assert!(!delete_path.exists());

    Ok(())
}

#[test]
fn test_apply_patch_cli_applies_multiple_chunks() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let target_path = tmp.path().join("multi.txt");
    fs::write(&target_path, "line1\nline2\nline3\nline4\n")?;

    let patch = "*** Begin Patch\n*** Update File: multi.txt\n@@\n-line2\n+changed2\n@@\n-line4\n+changed4\n*** End Patch";

    let run = run_apply_patch_in_dir(tmp.path(), patch)?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nM multi.txt\n"
    );

    assert_eq!(
        fs::read_to_string(&target_path)?,
        "line1\nchanged2\nline3\nchanged4\n"
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_rejects_overlapping_end_of_file_chunks() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let target_path = tmp.path().join("overlapping.txt");
    let expected_target_path = resolved_under(tmp.path(), "overlapping.txt")?;
    fs::write(&target_path, "one\n")?;

    let patch = "*** Begin Patch\n*** Update File: overlapping.txt\n@@\n-one\n+first\n@@\n-one\n+second\n*** End of File\n*** End Patch";

    let run = run_apply_patch_in_dir(tmp.path(), patch)?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        format!("Failed to find expected lines in {expected_target_path}:\none\n")
    );

    assert_eq!(fs::read_to_string(target_path)?, "one\n");
    Ok(())
}

#[test]
fn test_apply_patch_cli_preserves_crlf_from_target_file() -> anyhow::Result<()> {
    let patch = "*** Begin Patch\n*** Update File: crlf.txt\n@@\n-one\n+uno\n@@\n two\n+\n+between\n three\n*** End Patch";

    assert_apply_patch_updates_file(
        "crlf.txt",
        b"one\r\ntwo\r\nthree\r\n",
        patch,
        b"uno\r\ntwo\r\n\r\nbetween\r\nthree\r\n",
    )
}

#[test]
fn test_apply_patch_cli_appends_after_trailing_blank_crlf_line() -> anyhow::Result<()> {
    let patch = "*** Begin Patch\n*** Update File: trailing_blank.txt\n@@\n+new\n*** End Patch";

    assert_apply_patch_updates_file(
        "trailing_blank.txt",
        b"a\r\n\r\n",
        patch,
        b"a\r\n\r\nnew\r\n",
    )
}

#[test]
fn test_apply_patch_cli_preserves_cr_from_target_file() -> anyhow::Result<()> {
    let patch = "*** Begin Patch\n*** Update File: cr.txt\n@@\n-one\n+uno\n@@\n two\n+\n+between\n three\n*** End Patch";

    assert_apply_patch_updates_file(
        "cr.txt",
        b"one\rtwo\rthree\r",
        patch,
        b"uno\rtwo\r\rbetween\rthree\r",
    )
}

#[test]
fn test_apply_patch_cli_preserves_change_order_with_repeated_lines() -> anyhow::Result<()> {
    let patch =
        "*** Begin Patch\n*** Update File: repeated.txt\n@@\n-a\n-b\n+b\n+b\n+a\n*** End Patch";

    assert_apply_patch_updates_file("repeated.txt", b"a\nb\n", patch, b"b\nb\na\n")
}

#[test]
fn test_apply_patch_cli_preserves_repeated_context_line_ending() -> anyhow::Result<()> {
    let patch =
        "*** Begin Patch\n*** Update File: repeated_context.txt\n@@\n-same\n same\n*** End Patch";

    assert_apply_patch_updates_file("repeated_context.txt", b"same\r\nsame\n", patch, b"same\n")
}

#[test]
fn test_apply_patch_cli_preserves_untouched_mixed_line_endings() -> anyhow::Result<()> {
    let patch = "*** Begin Patch\n*** Update File: mixed.txt\n@@\n one\n two\n-three\n+THREE\n four\n*** End Patch";

    assert_apply_patch_updates_file(
        "mixed.txt",
        b"one\r\ntwo\rthree\nfour\r\n",
        patch,
        b"one\r\ntwo\rTHREE\r\nfour\r\n",
    )
}

#[test]
fn test_apply_patch_cli_uses_crlf_for_new_trailing_newline() -> anyhow::Result<()> {
    let patch =
        "*** Begin Patch\n*** Update File: no_trailing_newline.txt\n@@\n-one\n+ONE\n*** End Patch";

    assert_apply_patch_updates_file(
        "no_trailing_newline.txt",
        b"one\r\ntwo",
        patch,
        b"ONE\r\ntwo\r\n",
    )
}

#[test]
fn test_apply_patch_cli_moves_file_to_new_directory() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let original_path = tmp.path().join("old/name.txt");
    let new_path = tmp.path().join("renamed/dir/name.txt");
    fs::create_dir_all(original_path.parent().expect("parent should exist"))?;
    fs::write(&original_path, "old content\n")?;

    let patch = "*** Begin Patch\n*** Update File: old/name.txt\n*** Move to: renamed/dir/name.txt\n@@\n-old content\n+new content\n*** End Patch";

    let run = run_apply_patch_in_dir(tmp.path(), patch)?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nM renamed/dir/name.txt\n"
    );

    assert!(!original_path.exists());
    assert_eq!(fs::read_to_string(&new_path)?, "new content\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_rejects_empty_patch() -> anyhow::Result<()> {
    let tmp = tempdir()?;

    let run = run_apply_patch_in_dir(tmp.path(), "*** Begin Patch\n*** End Patch")?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(run.stderr, "No files were modified.\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_reports_missing_context() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let target_path = tmp.path().join("modify.txt");
    let expected_target_path = resolved_under(tmp.path(), "modify.txt")?;
    fs::write(&target_path, "line1\nline2\n")?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Update File: modify.txt\n@@\n-missing\n+changed\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        format!("Failed to find expected lines in {expected_target_path}:\nmissing\n")
    );
    assert_eq!(fs::read_to_string(&target_path)?, "line1\nline2\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_rejects_missing_file_delete() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let missing_path = resolved_under(tmp.path(), "missing.txt")?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Delete File: missing.txt\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        format!("Failed to delete file {missing_path}\n")
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_rejects_empty_update_hunk() -> anyhow::Result<()> {
    let tmp = tempdir()?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Update File: foo.txt\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        "Invalid patch hunk on line 2: Update file hunk for path 'foo.txt' is empty\n"
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_requires_existing_file_for_update() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let missing_path = resolved_under(tmp.path(), "missing.txt")?;
    let expected_err =
        fs::read(tmp.path().join("missing.txt")).expect_err("missing.txt should not exist");

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Update File: missing.txt\n@@\n-old\n+new\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        format!("Failed to read file to update {missing_path}: {expected_err}\n")
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_move_overwrites_existing_destination() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let original_path = tmp.path().join("old/name.txt");
    let destination = tmp.path().join("renamed/dir/name.txt");
    fs::create_dir_all(original_path.parent().expect("parent should exist"))?;
    fs::create_dir_all(destination.parent().expect("parent should exist"))?;
    fs::write(&original_path, "from\n")?;
    fs::write(&destination, "existing\n")?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Update File: old/name.txt\n*** Move to: renamed/dir/name.txt\n@@\n-from\n+new\n*** End Patch",
    )?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nM renamed/dir/name.txt\n"
    );

    assert!(!original_path.exists());
    assert_eq!(fs::read_to_string(&destination)?, "new\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_add_overwrites_existing_file() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let path = tmp.path().join("duplicate.txt");
    fs::write(&path, "old content\n")?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Add File: duplicate.txt\n+new content\n*** End Patch",
    )?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nA duplicate.txt\n"
    );

    assert_eq!(fs::read_to_string(&path)?, "new content\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_delete_directory_fails() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let dir = tmp.path().join("dir");
    let expected_dir = resolved_under(tmp.path(), "dir")?;
    fs::create_dir(&dir)?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Delete File: dir\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        format!("Failed to delete file {expected_dir}\n")
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_rejects_invalid_hunk_header() -> anyhow::Result<()> {
    let tmp = tempdir()?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Frobnicate File: foo\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(
        run.stderr,
        "Invalid patch hunk on line 2: '*** Frobnicate File: foo' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'\n"
    );

    Ok(())
}

#[test]
fn test_apply_patch_cli_updates_file_appends_trailing_newline() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let target_path = tmp.path().join("no_newline.txt");
    fs::write(&target_path, "no newline at end")?;

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Update File: no_newline.txt\n@@\n-no newline at end\n+first line\n+second line\n*** End Patch",
    )?;
    assert_eq!(run.exit_code, 0, "stderr: {}", run.stderr);
    assert_eq!(
        run.stdout,
        "Success. Updated the following files:\nM no_newline.txt\n"
    );

    let contents = fs::read_to_string(&target_path)?;
    assert!(contents.ends_with('\n'));
    assert_eq!(contents, "first line\nsecond line\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_failure_after_partial_success_leaves_changes() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let new_file = tmp.path().join("created.txt");
    let missing_file = resolved_under(tmp.path(), "missing.txt")?;
    let expected_err =
        fs::read(tmp.path().join("missing.txt")).expect_err("missing.txt should not exist");

    let run = run_apply_patch_in_dir(
        tmp.path(),
        "*** Begin Patch\n*** Add File: created.txt\n+hello\n*** Update File: missing.txt\n@@\n-old\n+new\n*** End Patch",
    )?;
    assert_ne!(run.exit_code, 0);
    assert_eq!(run.stdout, "");
    assert_eq!(
        run.stderr,
        format!("Failed to read file to update {missing_file}: {expected_err}\n")
    );

    assert_eq!(fs::read_to_string(&new_file)?, "hello\n");

    Ok(())
}
