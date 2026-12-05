use aelita_apply_patch::run_with_args;
use aelita_path_uri::PathUri;
use pretty_assertions::assert_eq;
use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::iter;
use std::path::Path;
use tempfile::tempdir;

struct CliOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

fn run_cli(dir: &Path, args: &[&str], stdin: &str) -> anyhow::Result<CliOutput> {
    let cwd = PathUri::from_host_native_path(dir)?;
    let argv: Vec<OsString> = iter::once(OsString::from("apply_patch"))
        .chain(args.iter().map(OsString::from))
        .collect();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit_code = run_with_args(
        argv,
        &cwd,
        Cursor::new(stdin.as_bytes()),
        &mut stdout,
        &mut stderr,
    );
    Ok(CliOutput {
        exit_code,
        stdout: String::from_utf8(stdout)?,
        stderr: String::from_utf8(stderr)?,
    })
}

#[test]
fn test_apply_patch_cli_add_and_update() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let file = "cli_test.txt";
    let absolute_path = tmp.path().join(file);

    // 1) Add a file
    let add_patch = format!(
        r#"*** Begin Patch
*** Add File: {file}
+hello
*** End Patch"#
    );
    let out = run_cli(tmp.path(), &[&add_patch], "")?;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("Success. Updated the following files:\nA {file}\n")
    );
    assert_eq!(fs::read_to_string(&absolute_path)?, "hello\n");

    // 2) Update the file
    let update_patch = format!(
        r#"*** Begin Patch
*** Update File: {file}
@@
-hello
+world
*** End Patch"#
    );
    let out = run_cli(tmp.path(), &[&update_patch], "")?;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("Success. Updated the following files:\nM {file}\n")
    );
    assert_eq!(fs::read_to_string(&absolute_path)?, "world\n");

    Ok(())
}

#[test]
fn test_apply_patch_cli_stdin_add_and_update() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let file = "cli_test_stdin.txt";
    let absolute_path = tmp.path().join(file);

    // 1) Add a file via stdin
    let add_patch = format!(
        r#"*** Begin Patch
*** Add File: {file}
+hello
*** End Patch"#
    );
    let out = run_cli(tmp.path(), &[], &add_patch)?;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("Success. Updated the following files:\nA {file}\n")
    );
    assert_eq!(fs::read_to_string(&absolute_path)?, "hello\n");

    // 2) Update the file via stdin
    let update_patch = format!(
        r#"*** Begin Patch
*** Update File: {file}
@@
-hello
+world
*** End Patch"#
    );
    let out = run_cli(tmp.path(), &[], &update_patch)?;
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        out.stdout,
        format!("Success. Updated the following files:\nM {file}\n")
    );
    assert_eq!(fs::read_to_string(&absolute_path)?, "world\n");

    Ok(())
}
