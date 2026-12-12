//! 通过真实标准输入控制子进程的结束时机，观察并行、独占、背压以及中止后的管道关闭。

use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aelita_tool_executor::{
    ExecutionPhase, Invocation, ToolBinding, ToolError, ToolExecutor, ToolSet,
};
use futures_util::poll;
use tokio::fs as async_fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, Command};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::timeout;

use crate::libraries::{
    Backup, FileBytes, backups, config, metadata, name, number, root, rust_sources, workspace_temp,
};
use crate::offline::calls;
use crate::{finish, observe};

const WAIT: Duration = Duration::from_secs(10);

pub(super) struct Pipes {
    input: ChildStdin,
    errors: ChildStderr,
}

impl Pipes {
    /// 输入端保持开放，排除因 EOF 自然结束的情况。
    pub(super) async fn assert_stopped(self) {
        assert_closed(self.errors).await;
        drop(self.input);
    }
}

/// 将真实文件送入子进程。上层决定何时关闭输入，进程只能在读完后给出字节数。
async fn count_with_process(file: PathBuf, pipes: Sender<Pipes>) -> Result<u64, ToolError> {
    let bytes = async_fs::read(file).await?;
    let interpreter = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(interpreter)
        .args([
            "-I",
            "-S",
            "-B",
            "-c",
            "import sys; print(len(sys.stdin.buffer.read()))",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(&bytes).await?;
    let errors = child.stderr.take().unwrap();
    pipes.send(Pipes { input, errors }).await.unwrap();
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        return Err(ToolError::Execution(output.status.to_string()));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| ToolError::Conversion(error.to_string()))?
        .trim()
        .parse::<u64>()
        .map_err(|error| ToolError::Conversion(error.to_string()))
}

/// 独占备份先实际写入文件，再通过子进程复核字节数。用户可能在复核期间停止任务。
pub(super) fn verified_backup(pipes: Sender<Pipes>) -> ToolBinding<PathBuf> {
    ToolBinding::typed::<Backup>(
        name("backup_source"),
        Some(Arc::from("将源文件备份到临时目录，复核并返回写入字节数。")),
        metadata("archive"),
        move |args| {
            let pipes = pipes.clone();
            Ok(Invocation::exclusive(
                move |directory: &mut PathBuf| {
                    Box::pin(async move {
                        let destination = directory.join("backup.rs");
                        let written = async_fs::copy(args.source(), &destination).await?;
                        let verified = count_with_process(destination, pipes).await?;
                        if verified != written {
                            return Err(ToolError::Execution(format!(
                                "写入 {written} 字节，复核得到 {verified} 字节"
                            )));
                        }
                        Ok(written)
                    })
                },
                number,
            ))
        },
    )
    .unwrap()
}

fn process_bytes(base: PathBuf, pipes: Sender<Pipes>) -> ToolBinding<PathBuf> {
    ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        Some(Arc::from("通过标准输入统计源文件字节数。")),
        metadata("filesystem"),
        move |args| {
            let file = base.join(args.relative_path());
            let pipes = pipes.clone();
            Ok(Invocation::concurrent(
                count_with_process(file, pipes),
                number,
            ))
        },
    )
    .unwrap()
}

async fn receive<T>(rx: &mut Receiver<T>) -> T {
    timeout(WAIT, rx.recv()).await.unwrap().unwrap()
}

async fn assert_closed(mut errors: ChildStderr) {
    let mut message = String::new();
    timeout(WAIT, errors.read_to_string(&mut message))
        .await
        .unwrap()
        .unwrap();
    assert!(message.is_empty(), "子进程报错 {message}");
}

#[tokio::test]
async fn parallel_reads_finish_out_of_order_and_exclusive_backup_separates_versions() {
    let [bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let destination = directory.path().join("src/lib.rs");
    fs::create_dir(directory.path().join("src")).unwrap();
    let old = fs::read(root().join("src/lib.rs")).unwrap();
    let new = fs::read(root().join("src/run.rs")).unwrap();
    assert_ne!(old.len(), new.len());
    fs::write(&destination, &old).unwrap();
    let (pipes, mut streams) = mpsc::channel(1);
    let set = ToolSet::build([
        process_bytes(directory.path().to_path_buf(), pipes),
        rust_sources(),
        backups("src/lib.rs"),
    ])
    .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let executor = ToolExecutor::new(config(set, directory.path()), move |info| {
        let elapsed = match info.phase {
            ExecutionPhase::Before(_) => None,
            ExecutionPhase::After(end) => Some(Duration::from(end.duration_ms)),
        };
        let notice = (info.order, elapsed);
        let tx = tx.clone();
        async move { tx.send(notice).await.unwrap() }
    });

    executor.add(0, bytes.clone()).await.unwrap();
    let first = receive(&mut streams).await;
    assert_eq!(receive(&mut rx).await, (0, None));
    executor.add(1, lines).await.unwrap();
    executor.add(2, backup).await.unwrap();
    assert_eq!(receive(&mut rx).await, (1, None));
    assert_eq!(receive(&mut rx).await.0, 1);
    timeout(WAIT, executor.add(3, bytes))
        .await
        .unwrap()
        .unwrap();
    assert!(rx.is_empty());
    assert_eq!(fs::read(&destination).unwrap(), old);

    // 前一条读取仍在等待 EOF。释放它之后才允许替换磁盘文件，再启动后一条读取。
    drop(first.input);
    assert_closed(first.errors).await;
    let second = receive(&mut streams).await;
    assert_eq!(fs::read(&destination).unwrap(), new);
    drop(second.input);
    assert_closed(second.errors).await;
    let (order, elapsed) = receive(&mut rx).await;
    assert_eq!(order, 0);
    assert!(elapsed.is_some());
    assert_eq!(receive(&mut rx).await, (2, None));
    assert_eq!(receive(&mut rx).await.0, 2);
    assert_eq!(receive(&mut rx).await, (3, None));
    assert_eq!(receive(&mut rx).await.0, 3);

    let results = executor.wait_all().await.unwrap();
    let line_count = fs::read_to_string(root().join("src/executor.rs"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(results.len(), 4);
    for (order, value) in [old.len(), line_count, new.len(), new.len()]
        .into_iter()
        .enumerate()
    {
        let entry = &results[order];
        assert_eq!(entry.order, order);
        assert_eq!(entry.tool_use.id, entry.tool_result.tool_call_id);
        assert!(!entry.tool_result.is_error);
        assert_eq!(entry.tool_result.text_content(), value.to_string());
    }
}

#[tokio::test]
async fn full_queue_waits_and_abandoned_add_leaves_caller_orders_intact() {
    let [bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let (pipes, mut streams) = mpsc::channel(1);
    let set = ToolSet::build([
        process_bytes(root().to_path_buf(), pipes),
        rust_sources(),
        backups("backup.rs"),
    ])
    .unwrap();
    let mut settings = config(set, directory.path());
    settings.max_concurrency = NonZeroUsize::MIN;
    let (tx, mut rx) = mpsc::channel(6);
    let executor = ToolExecutor::new(settings, move |info| {
        let duration = match info.phase {
            ExecutionPhase::Before(_) => None,
            ExecutionPhase::After(end) => Some(Duration::from(end.duration_ms)),
        };
        let notice = (info.order, Instant::now(), duration);
        let tx = tx.clone();
        async move { tx.send(notice).await.unwrap() }
    });
    executor.add(1, bytes).await.unwrap();
    let process = receive(&mut streams).await;
    executor.add(3, lines).await.unwrap();
    let start = Instant::now();
    let blocked = timeout(Duration::from_millis(150), executor.add(4, backup.clone())).await;
    assert!(blocked.is_err());
    let queued = start.elapsed();
    drop(process.input);
    assert_closed(process.errors).await;
    executor.add(5, backup).await.unwrap();
    let results = timeout(WAIT, executor.wait_all()).await.unwrap().unwrap();
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|item| !item.tool_result.is_error));
    assert_eq!(
        fs::read(directory.path().join("backup.rs")).unwrap(),
        fs::read(root().join("src/run.rs")).unwrap()
    );
    // 4 号提交在队列满时被放弃，重新提交的 5 号调用只执行一次。
    for (record, order) in results.iter().zip([1, 3, 5]) {
        assert_eq!(record.order, order);
        let (started, before, initial) = receive(&mut rx).await;
        assert_eq!((started, initial), (order, None));
        let (finished, after, elapsed) = receive(&mut rx).await;
        assert_eq!(finished, order);
        let duration = elapsed.unwrap();
        assert_eq!(record.duration_ms.map(Duration::from), Some(duration));
        // 业务计时必须完全落在两次通知之间，磁盘速度不影响断言。
        assert!(duration <= after.duration_since(before));
        if order == 1 {
            assert!(duration >= queued.saturating_sub(Duration::from_millis(1)));
        } else {
            assert!(before.duration_since(start) >= queued);
        }
    }
}

#[tokio::test]
async fn cancellation_and_timeout_close_process_and_keep_queued_results() {
    let directory = workspace_temp();
    for cancel in [true, false] {
        let [bytes, lines, _backup] = calls();
        let (pipes, mut streams) = mpsc::channel(1);
        let set =
            ToolSet::build([process_bytes(root().to_path_buf(), pipes), rust_sources()]).unwrap();
        let mut settings = config(set, directory.path());
        settings.timeout = Some(Duration::from_secs(2));
        settings.max_concurrency = NonZeroUsize::MIN;
        let cancellation = settings.cancellation.clone();
        let (tx, mut rx) = mpsc::channel(4);
        let executor = ToolExecutor::new(settings, move |info| {
            let error = match info.phase {
                ExecutionPhase::Before(_) => None,
                ExecutionPhase::After(end) => Some(end.tool_result.is_error),
            };
            let notice = (info.order, error);
            let tx = tx.clone();
            async move { tx.send(notice).await.unwrap() }
        });
        executor.add(0, bytes).await.unwrap();
        let process = receive(&mut streams).await;
        executor.add(1, lines).await.unwrap();
        if cancel {
            cancellation.cancel();
        }
        let results = timeout(WAIT, executor.wait_all()).await.unwrap().unwrap();
        process.assert_stopped().await;
        assert_eq!(results.len(), 2);
        let stopped = &results[0].tool_result;
        assert!(stopped.is_error);
        assert!(stopped.text_content().contains("外部操作结果未知"));
        assert_eq!(receive(&mut rx).await, (0, None));
        assert_eq!(receive(&mut rx).await, (0, Some(true)));
        if cancel {
            assert!(stopped.text_content().contains("已取消"));
            assert!(results[1].tool_result.is_error);
            assert!(results[1].tool_result.text_content().contains("未执行"));
        } else {
            assert!(stopped.text_content().contains("超时"));
            assert_eq!(receive(&mut rx).await, (1, None));
            assert_eq!(receive(&mut rx).await, (1, Some(false)));
            let lines = fs::read_to_string(root().join("src/executor.rs"))
                .unwrap()
                .lines()
                .count();
            assert_eq!(results[1].tool_result.text_content(), lines.to_string());
        }
        assert!(rx.recv().await.is_none());
    }
}

#[tokio::test]
async fn user_stop_during_wait_preserves_success_stops_both_processes_and_skips_write() {
    let [bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let (pipes, mut streams) = mpsc::channel(2);
    let set = ToolSet::build([
        rust_sources(),
        process_bytes(root().to_path_buf(), pipes),
        backups("backup.rs"),
    ])
    .unwrap();
    let mut settings = config(set, directory.path());
    settings.timeout = None;
    let stop = settings.cancellation.clone();
    let (tx, notices) = mpsc::unbounded_channel();
    let executor = ToolExecutor::new(settings, observe(tx, Instant::now()));

    // 只有两个名额。两次读取都拿到管道时，先前的行数统计已经完成并释放名额。
    let submitted = [&lines, &bytes, &bytes, &backup];
    for (order, &call) in submitted.iter().enumerate() {
        timeout(WAIT, executor.add(order, call.clone()))
            .await
            .unwrap()
            .unwrap();
    }
    let first = receive(&mut streams).await;
    let second = receive(&mut streams).await;
    let mut waiting = Box::pin(finish(executor, &submitted, notices, &[3]));
    assert!(poll!(&mut waiting).is_pending());
    // 连续两次停止不能重复通知或生成第二份结果。
    stop.cancel();
    stop.cancel();
    let results = waiting.await;
    first.assert_stopped().await;
    second.assert_stopped().await;
    let expected = fs::read_to_string(root().join("src/executor.rs"))
        .unwrap()
        .lines()
        .count();
    assert!(!results[0].tool_result.is_error);
    assert_eq!(results[0].tool_result.text_content(), expected.to_string());
    for order in [1, 2] {
        let stopped = &results[order].tool_result;
        assert!(stopped.is_error);
        assert!(
            stopped
                .text_content()
                .contains("执行已取消，外部操作结果未知")
        );
    }
    assert!(results[3].tool_result.text_content().contains("未执行"));
    assert!(!directory.path().join("backup.rs").try_exists().unwrap());
}

#[tokio::test]
async fn user_stop_unblocks_full_queue_behind_an_exclusive_barrier() {
    let [bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let (pipes, mut streams) = mpsc::channel(1);
    let set = ToolSet::build([
        process_bytes(root().to_path_buf(), pipes),
        backups("backup.rs"),
        rust_sources(),
    ])
    .unwrap();
    let mut settings = config(set, directory.path());
    settings.timeout = None;
    settings.max_concurrency = NonZeroUsize::new(2).unwrap();
    settings.queue_capacity = NonZeroUsize::MIN;
    let stop = settings.cancellation.clone();
    let (tx, notices) = mpsc::unbounded_channel();
    let executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
    executor.add(0, bytes.clone()).await.unwrap();
    let process = receive(&mut streams).await;
    executor.add(1, backup.clone()).await.unwrap();
    // 后一条统计已入队，表明独占写入已被取出，仍在等待前序读取结束。
    timeout(WAIT, executor.add(2, lines.clone()))
        .await
        .unwrap()
        .unwrap();
    let mut blocked = Box::pin(executor.add(3, bytes.clone()));
    assert!(poll!(&mut blocked).is_pending());
    stop.cancel();
    // 队列释放后仍接收第 3 号调用，回收时应得到明确的未执行结果。
    timeout(WAIT, blocked).await.unwrap().unwrap();
    let submitted = [&bytes, &backup, &lines, &bytes];
    let results = finish(executor, &submitted, notices, &[1, 2, 3]).await;
    process.assert_stopped().await;
    assert!(results[0].tool_result.is_error);
    assert!(results[0].tool_result.text_content().contains("执行已取消"));
    for record in results.iter().skip(1) {
        assert!(
            record
                .tool_result
                .text_content()
                .contains("开始前已取消，未执行")
        );
    }
    assert!(streams.is_empty());
    assert!(!directory.path().join("backup.rs").try_exists().unwrap());
}

#[tokio::test]
async fn stopping_exclusive_verification_keeps_the_write_and_skips_queued_reads() {
    let [_bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let (pipes, mut streams) = mpsc::channel(1);
    let set = ToolSet::build([verified_backup(pipes), rust_sources()]).unwrap();
    let settings = config(set, directory.path());
    let stop = settings.cancellation.clone();
    let (tx, notices) = mpsc::unbounded_channel();
    let executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
    executor.add(0, backup.clone()).await.unwrap();
    let process = receive(&mut streams).await;
    let destination = directory.path().join("backup.rs");
    let source = fs::read(root().join("src/run.rs")).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), source);
    executor.add(1, lines.clone()).await.unwrap();
    stop.cancel();
    let results = finish(executor, &[&backup, &lines], notices, &[1]).await;
    process.assert_stopped().await;
    let stopped = &results[0].tool_result;
    assert!(stopped.is_error);
    assert!(
        stopped
            .text_content()
            .contains("执行已取消，外部操作结果未知")
    );
    assert!(results[1].tool_result.text_content().contains("未执行"));
    assert_eq!(fs::read(destination).unwrap(), source);
}

#[tokio::test]
async fn abandoning_executor_or_pending_wait_releases_child_and_discards_queued_write() {
    let directory = workspace_temp();
    for waiting in [false, true] {
        let [bytes, _lines, backup] = calls();
        let (pipes, mut streams) = mpsc::channel(1);
        let set = ToolSet::build([
            process_bytes(root().to_path_buf(), pipes),
            backups("backup.rs"),
        ])
        .unwrap();
        let mut settings = config(set, directory.path());
        settings.max_concurrency = NonZeroUsize::MIN;
        settings.timeout = None;
        let (tx, mut notices) = mpsc::unbounded_channel();
        let executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
        executor.add(0, bytes).await.unwrap();
        let process = receive(&mut streams).await;
        executor.add(1, backup).await.unwrap();
        let before = timeout(WAIT, notices.recv()).await.unwrap().unwrap();
        assert_eq!(before.order, 0);
        assert!(before.result.is_none());
        if waiting {
            let mut pending = Box::pin(executor.wait_all());
            assert!(poll!(&mut pending).is_pending());
            drop(pending);
        } else {
            drop(executor);
        }
        process.assert_stopped().await;
        assert!(timeout(WAIT, notices.recv()).await.unwrap().is_none());
        assert!(!directory.path().join("backup.rs").try_exists().unwrap());
    }
}

#[tokio::test]
async fn nonzero_process_exit_is_a_tool_failure_and_explicit_resubmission_can_succeed() {
    let directory = workspace_temp();
    let base = directory.path().to_path_buf();
    let file = ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        None,
        metadata("filesystem"),
        move |args| {
            let source = base.join(args.relative_path());
            Ok(Invocation::concurrent(
                async move {
                    let interpreter = if cfg!(windows) { "python" } else { "python3" };
                    let output = Command::new(interpreter)
                        .args([
                            "-I",
                            "-S",
                            "-B",
                            "-c",
                            "import os,sys; print(os.stat(sys.argv[1]).st_size)",
                        ])
                        .arg(source)
                        .kill_on_drop(true)
                        .output()
                        .await?;
                    if !output.status.success() {
                        return Err(ToolError::Execution(format!(
                            "{}，{}",
                            output.status,
                            String::from_utf8_lossy(&output.stderr)
                        )));
                    }
                    String::from_utf8_lossy(&output.stdout)
                        .trim()
                        .parse::<u64>()
                        .map_err(|error| ToolError::Conversion(error.to_string()))
                },
                number,
            ))
        },
    )
    .unwrap();
    let set = ToolSet::build([file]).unwrap();
    let [bytes, _lines, _backup] = calls();
    let (tx, notices) = mpsc::unbounded_channel();
    let executor = ToolExecutor::new(
        config(Arc::clone(&set), directory.path()),
        observe(tx, Instant::now()),
    );
    executor.add(0, bytes.clone()).await.unwrap();
    let failed = finish(executor, &[&bytes], notices, &[]).await;
    assert!(failed[0].tool_result.is_error);
    let message = failed[0].tool_result.text_content();
    assert!(message.contains("工具执行失败"));
    assert!(message.contains("FileNotFoundError"));
    // 由调用方补齐实际文件后开新批次，旧调用的失败记录保持不变。
    fs::create_dir(directory.path().join("src")).unwrap();
    let expected = fs::copy(
        root().join("src/lib.rs"),
        directory.path().join("src/lib.rs"),
    )
    .unwrap();
    let (tx, notices) = mpsc::unbounded_channel();
    let retry = ToolExecutor::new(config(set, directory.path()), observe(tx, Instant::now()));
    retry.add(0, bytes.clone()).await.unwrap();
    let success = finish(retry, &[&bytes], notices, &[]).await;
    assert!(!success[0].tool_result.is_error);
    assert_eq!(success[0].tool_result.text_content(), expected.to_string());
}
