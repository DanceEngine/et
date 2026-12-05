use crate::LOCAL_FS;
use aelita_absolute_path::AbsolutePathBuf;
use aelita_path_uri::PathUri;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::process;
use tokio::runtime::Builder;

pub fn main() -> ! {
    let exit_code = run_main();
    process::exit(exit_code);
}

pub fn run_main() -> i32 {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let cwd = match AbsolutePathBuf::current_dir() {
        Ok(cwd) => PathUri::from_abs_path(&cwd),
        Err(err) => {
            emit_stderr_line(
                &mut stderr,
                format_args!("Error: Failed to determine current directory.\n{err}"),
            );
            return 1;
        }
    };
    run_with_args(env::args_os(), &cwd, io::stdin(), &mut stdout, &mut stderr)
}

/// Runs the standalone CLI entrypoint logic against explicit argv, cwd, stdin,
/// stdout, and stderr streams.
pub fn run_with_args<I, R, W1, W2>(
    args: I,
    cwd: &PathUri,
    mut stdin: R,
    stdout: &mut W1,
    stderr: &mut W2,
) -> i32
where
    I: IntoIterator<Item = OsString>,
    R: Read,
    W1: Write,
    W2: Write,
{
    let mut args = args.into_iter();
    let _argv0 = args.next();

    let patch_arg = match args.next() {
        Some(arg) => match arg.into_string() {
            Ok(s) => s,
            Err(_) => {
                emit_stderr_line(
                    stderr,
                    format_args!("Error: apply_patch requires a UTF-8 PATCH argument."),
                );
                return 1;
            }
        },
        None => {
            let mut buf = String::new();
            match stdin.read_to_string(&mut buf) {
                Ok(_) => {
                    if buf.is_empty() {
                        emit_stderr_line(
                            stderr,
                            format_args!(
                                "Usage: apply_patch 'PATCH'\n       echo 'PATCH' | apply_patch"
                            ),
                        );
                        return 2;
                    }
                    buf
                }
                Err(err) => {
                    emit_stderr_line(
                        stderr,
                        format_args!("Error: Failed to read PATCH from stdin.\n{err}"),
                    );
                    return 1;
                }
            }
        }
    };

    if args.next().is_some() {
        emit_stderr_line(
            stderr,
            format_args!("Error: apply_patch accepts exactly one argument."),
        );
        return 2;
    }

    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            emit_stderr_line(
                stderr,
                format_args!("Error: Failed to initialize runtime.\n{err}"),
            );
            return 1;
        }
    };

    match runtime.block_on(crate::apply_patch(
        &patch_arg,
        cwd,
        stdout,
        stderr,
        LOCAL_FS.as_ref(),
    )) {
        Ok(_) => match stdout.flush() {
            Ok(()) => 0,
            Err(_) => 1,
        },
        Err(_) => 1,
    }
}

fn emit_stderr_line(stderr: &mut impl Write, message: fmt::Arguments<'_>) {
    if let Err(_io_err) = writeln!(stderr, "{message}") {}
}
