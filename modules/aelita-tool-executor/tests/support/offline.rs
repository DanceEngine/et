//! 只回放真实流式响应里的 ToolUse。每个用例用公开接口装配工具，重新访问文件系统。

use std::fs;
use std::io::{BufRead, Cursor};
use std::mem::size_of;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aelita_tool_executor::{
    ExecutionPhase, Invocation, ToolBinding, ToolExecutionResult, ToolExecutor, ToolSet,
};
use aelita_tools::{ToolContract, ToolDescriptor, ToolSource};
use aelita_types::basic_types::{ToolExecOutput, ToolUse};
use aelita_types::id::{Namespace, ToolAlias};
use schemars::JsonSchema;
use serde::Deserialize;
use tempfile::NamedTempFile;
use tokio::fs as async_fs;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::libraries::{
    Backup, FileBytes, FileInput, config, files, metadata, name, number, root, rust_sources, tools,
    workspace_temp,
};
use crate::{finish, observe};

/// 取自本测试入口向 local/qwen 发起首轮请求得到的三个完整工具块。
pub fn calls() -> [ToolUse; 3] {
    include_str!("../fixtures/qwen-tool-uses.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

#[tokio::test]
async fn empty_batch_and_repeated_submissions_preserve_every_call() {
    let directory = workspace_temp();
    let set = tools();
    let (tx, mut rx) = mpsc::channel(1);
    let empty = ToolExecutor::new(config(Arc::clone(&set), directory.path()), move |info| {
        tx.try_send(info.order).unwrap();
    });
    assert!(empty.wait_all().await.unwrap().is_empty());
    assert!(rx.recv().await.is_none());
    let [bytes, lines, _backup] = calls();
    let expected = [
        fs::read(root().join("src/lib.rs")).unwrap().len(),
        fs::read_to_string(root().join("src/executor.rs"))
            .unwrap()
            .lines()
            .count(),
    ];
    let inputs = [bytes, lines];
    let count = 128;
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let (first, mut started) = mpsc::channel(1);
    let disconnected = Arc::new(AtomicUsize::new(0));
    let failures = Arc::clone(&disconnected);
    let start = Instant::now();
    let mut executor = ToolExecutor::new(config(set, directory.path()), move |info| {
        // UI 的接收端已释放，发送失败由持有发送端的调用方处理。
        if tx.try_send(info.order).is_err() {
            failures.fetch_add(1, Ordering::Relaxed);
        }
        match info.phase {
            ExecutionPhase::Before(_) if info.order == 0 => {
                first.try_send(start.elapsed()).unwrap()
            }
            ExecutionPhase::Before(_) | ExecutionPhase::After(_) => {
                // 仅采集首条调用的启动延迟。
            }
        }
    });
    let results = timeout(Duration::from_secs(15), async {
        for order in 0..count {
            let call = inputs[order % 2].clone();
            assert_eq!(executor.add(call).await.unwrap(), order);
        }
        executor.wait_all().await.unwrap()
    })
    .await
    .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(results.len(), count);
    assert_eq!(disconnected.load(Ordering::Relaxed), count * 2);
    let first = started.recv().await.unwrap();
    let records = results.capacity() * size_of::<ToolExecutionResult>();
    let content = results
        .iter()
        .map(|r| r.tool_result.content.capacity() * size_of::<ToolExecOutput>())
        .sum::<usize>();
    let payload = results
        .iter()
        .map(|r| text(&r.tool_result.content[0]).len())
        .sum::<usize>();
    let throughput = count as f64 / elapsed.as_secs_f64();
    println!(
        "{count} 次真实文件访问，首条启动 {first:?}，整批 {elapsed:?}，每秒 {throughput:.0} 次，记录向量 {records} 字节，内容向量 {content} 字节，正文 {payload} 字节"
    );
    for (order, record) in results.iter().enumerate() {
        assert_eq!(record.order, order);
        assert_eq!(record.tool_use, inputs[order % 2]);
        assert_eq!(record.tool_use.id, record.tool_result.tool_call_id);
        assert!(!record.tool_result.is_error);
        assert_eq!(
            record.tool_result.text_content(),
            expected[order % 2].to_string()
        );
    }
}

/// 工作副本中找不到源文件时，工具实现没有处理真实的 I/O 错误。
pub(super) fn panic_read(base: PathBuf) -> ToolBinding<PathBuf> {
    ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        Some(Arc::from("读取当前工作副本中源文件的字节数。")),
        metadata("filesystem"),
        move |args| {
            let file = base.join(args.relative_path());
            // 工具提供方在读取缺失文件时直接展开异常。
            Ok(Invocation::concurrent(
                async move { Ok(async_fs::metadata(file).await.unwrap().len()) },
                number,
            ))
        },
    )
    .unwrap()
}

#[tokio::test]
async fn observer_and_tool_panics_are_isolated_from_other_file_results() {
    let directory = workspace_temp();
    let read = panic_read(directory.path().to_path_buf());
    let set = ToolSet::build([read, rust_sources()]).unwrap();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let (observer, mut notices) = mpsc::channel(4);
    let mut executor = ToolExecutor::new(config(set, directory.path()), move |info| {
        let outcome = match info.phase {
            ExecutionPhase::Before(_) => None,
            ExecutionPhase::After(end) => Some(end.tool_result.is_error),
        };
        observer.try_send((info.order, outcome)).unwrap();
        if info.order == 1 {
            // 监听端已关闭，上层没有处理发送错误，回调异常不得改变业务结果。
            tx.try_send(info.order).unwrap();
        }
    });
    let [bytes, lines, _backup] = calls();
    executor.add(bytes).await.unwrap();
    executor.add(lines).await.unwrap();
    let results = executor.wait_all().await.unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].tool_result.is_error);
    assert!(
        results[0]
            .tool_result
            .text_content()
            .contains("工具异常退出")
    );
    assert!(!results[1].tool_result.is_error);
    let expected = fs::read_to_string(root().join("src/executor.rs"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(results[1].tool_result.text_content(), expected.to_string());
    let mut observed = [Vec::new(), Vec::new()];
    while let Some((order, outcome)) = notices.recv().await {
        observed[order].push(outcome);
    }
    assert_eq!(observed[0], [None, Some(true)]);
    assert_eq!(observed[1], [None, Some(false)]);
}

#[derive(Deserialize, JsonSchema)]
enum ExecutorSource {
    #[serde(rename = "src/executor.rs")]
    Executor,
}

#[derive(Deserialize, JsonSchema)]
struct ExecutorInput {
    path: ExecutorSource,
}

struct ExecutorBytes;

impl ToolContract for ExecutorBytes {
    type Input = ExecutorInput;
    type Output = u64;
}

/// 只接受调度器源文件的受限工具。两种绑定使用同一份声明。
fn constrained(dynamic: bool) -> ToolBinding<PathBuf> {
    let mut meta = metadata("filesystem");
    meta.aliases = Box::new([ToolAlias::try_new(Arc::from("file_bytes")).unwrap()]);
    let canonical = name("executor_bytes");
    let description = Some(Arc::from("统计调度器源文件字节数。"));
    if dynamic {
        meta.source = ToolSource::Dynamic(Namespace::try_new(Arc::from("filesystem")).unwrap());
        let descriptor =
            ToolDescriptor::from_contract::<ExecutorBytes>(canonical, description, meta).unwrap();
        return ToolBinding::dynamic(descriptor, |input| {
            Ok(Invocation::concurrent(
                async move {
                    let path = input.as_value()["path"].as_str().unwrap();
                    Ok(async_fs::metadata(root().join(path)).await?.len())
                },
                number,
            ))
        })
        .unwrap();
    }
    ToolBinding::typed::<ExecutorBytes>(canonical, description, meta, |input| {
        let path = match input.path {
            ExecutorSource::Executor => root().join("src/executor.rs"),
        };
        Ok(Invocation::concurrent(
            async move { Ok(async_fs::metadata(path).await?.len()) },
            number,
        ))
    })
    .unwrap()
}

#[tokio::test]
async fn typed_and_dynamic_contracts_use_final_input_and_keep_original_call() {
    assert!(ToolSet::build([files(), constrained(false)]).is_err());
    let directory = workspace_temp();
    for dynamic in [false, true] {
        let [original, replacement, unknown] = calls();
        let mut updated = original.clone();
        // 上层改写为同次响应中的实际文件，保留原始回放文本。
        updated.input = replacement.input;
        let set = ToolSet::build([constrained(dynamic)]).unwrap();
        assert_eq!(
            set.registry()
                .get("file_bytes")
                .unwrap()
                .spec()
                .name
                .as_str(),
            "executor_bytes"
        );
        let (tx, mut rx) = mpsc::channel(6);
        let mut executor = ToolExecutor::new(config(set, directory.path()), move |info| {
            tx.try_send((info.order, info.tool_name.clone())).unwrap();
        });
        executor.add(original).await.unwrap();
        executor.add(unknown).await.unwrap();
        executor.add(updated.clone()).await.unwrap();
        let results = executor.wait_all().await.unwrap();
        assert_eq!(results.len(), 3);
        assert!(results[0].tool_result.is_error);
        assert!(results[0].tool_result.text_content().contains("path"));
        assert!(results[1].tool_result.is_error);
        assert!(
            results[1]
                .tool_result
                .text_content()
                .contains("backup_source")
        );
        assert_eq!(results[2].tool_use, updated);
        assert!(!results[2].tool_result.is_error);
        assert_eq!(
            results[2].tool_result.text_content(),
            fs::read(root().join("src/executor.rs"))
                .unwrap()
                .len()
                .to_string()
        );
        for _stage in 0..2 {
            assert_eq!(rx.recv().await.unwrap(), (2, name("file_bytes")));
        }
        assert!(rx.recv().await.is_none());
    }
}

fn missing_file(directory: PathBuf) -> ToolBinding<PathBuf> {
    ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        None,
        metadata("filesystem"),
        move |args| {
            let file = directory.join(args.relative_path());
            Ok(Invocation::concurrent(
                async move { Ok(async_fs::metadata(file).await?.len()) },
                number,
            ))
        },
    )
    .unwrap()
}

#[tokio::test]
async fn failed_file_read_still_notifies_and_does_not_erase_other_results() {
    let directory = workspace_temp();
    let set =
        ToolSet::build([missing_file(directory.path().to_path_buf()), rust_sources()]).unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut executor = ToolExecutor::new(config(set, directory.path()), move |info| {
        let observed = match info.phase {
            ExecutionPhase::Before(_) => None,
            ExecutionPhase::After(end) => Some(end.tool_result.is_error),
        };
        tx.try_send((info.order, observed)).unwrap();
    });
    let [bytes, lines, _backup] = calls();
    executor.add(bytes).await.unwrap();
    executor.add(lines).await.unwrap();
    let results = executor.wait_all().await.unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].tool_result.is_error);
    let observed_error = fs::metadata(directory.path().join("src/lib.rs")).unwrap_err();
    assert!(
        results[0]
            .tool_result
            .text_content()
            .contains(&observed_error.to_string())
    );
    assert!(!results[1].tool_result.is_error);
    let expected = fs::read_to_string(root().join("src/executor.rs"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(results[1].tool_result.text_content(), expected.to_string());
    let mut phases = [Vec::new(), Vec::new()];
    while let Some((order, observed)) = rx.recv().await {
        phases[order].push(observed);
    }
    assert_eq!(phases[0], [None, Some(true)]);
    assert_eq!(phases[1], [None, Some(false)]);
}

struct SourceBytes;
impl ToolContract for SourceBytes {
    type Input = FileInput;
    type Output = String;
}

/// 以字节预览方式呈现真实源文件，单独输出开头的 Rust 文件注释标记。
fn source_bytes() -> ToolBinding<PathBuf> {
    ToolBinding::typed::<SourceBytes>(name("file_bytes"), None, metadata("filesystem"), |args| {
        Ok(Invocation::concurrent(
            async move { Ok(async_fs::read_to_string(args.source()).await?) },
            |text| {
                let boundary = text.find(' ').unwrap();
                let (marker, body) = text.split_at(boundary);
                Ok([
                    ToolExecOutput::text(marker, None),
                    ToolExecOutput::text(body, None),
                ])
            },
        ))
    })
    .unwrap()
}

fn text(block: &ToolExecOutput) -> &str {
    match block {
        ToolExecOutput::Text(value) => value.as_str(),
        ToolExecOutput::Image(_) | ToolExecOutput::File(_) => panic!("源码预览应为文本"),
    }
}

#[tokio::test]
async fn single_block_at_byte_limit_or_one_byte_over_preserves_the_original() {
    let [bytes, _lines, _backup] = calls();
    let expected = fs::metadata(root().join("src/lib.rs"))
        .unwrap()
        .len()
        .to_string();
    let set = ToolSet::build([files()]).unwrap();
    for limit in [expected.len(), expected.len() - 1] {
        let directory = workspace_temp();
        let mut settings = config(Arc::clone(&set), directory.path());
        settings.output.max_bytes = NonZeroUsize::new(limit).unwrap();
        let (tx, notices) = mpsc::unbounded_channel();
        let mut executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
        executor.add(bytes.clone()).await.unwrap();
        let results = finish(executor, &[&bytes], notices, &[]).await;
        let result = &results[0].tool_result;
        assert!(!result.is_error);
        let mut entries = fs::read_dir(directory.path()).unwrap();
        if limit == expected.len() {
            assert_eq!(result.content.len(), 1);
            assert_eq!(text(&result.content[0]), expected);
            assert!(entries.next().is_none());
        } else {
            assert_eq!(result.content.len(), 2);
            assert_eq!(text(&result.content[1]), expected.split_at(limit).0);
            let file = entries.next().unwrap().unwrap().path();
            assert!(entries.next().is_none());
            assert!(text(&result.content[0]).contains(&file.display().to_string()));
            let saved = fs::read_to_string(file).unwrap();
            let original: ToolExecOutput = serde_json::from_str(&saved).unwrap();
            assert_eq!(text(&original), expected);
        }
    }
}

#[tokio::test]
async fn lazy_preview_stops_at_overflow_and_late_conversion_panics_stay_local() {
    let [bytes, _lines, _backup] = calls();
    let directory = workspace_temp();
    let source = fs::read_to_string(root().join("src/lib.rs")).unwrap();
    let docs = source
        .lines()
        .take_while(|line| line.starts_with("//!"))
        .count();
    assert!(docs >= 2 && docs < source.lines().count());
    let read =
        ToolBinding::typed::<SourceBytes>(name("file_bytes"), None, metadata("rust"), |args| {
            Ok(Invocation::concurrent(
                async move { Ok(async_fs::read_to_string(args.source()).await?) },
                |source| {
                    // 转换器假定输入全是模块文档。读到真实代码行时该假定失效。
                    Ok(Cursor::new(source).lines().map(|line| {
                        let line = line.unwrap();
                        assert!(line.starts_with("//!"), "遇到非文档源码行");
                        ToolExecOutput::text(line, None)
                    }))
                },
            ))
        })
        .unwrap();
    let set = ToolSet::build([read]).unwrap();
    for limit in [1, docs] {
        let mut settings = config(Arc::clone(&set), directory.path());
        settings.output.max_blocks = NonZeroUsize::new(limit).unwrap();
        settings.output.spill_directory = None;
        let (tx, notices) = mpsc::unbounded_channel();
        let mut executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
        executor.add(bytes.clone()).await.unwrap();
        let results = finish(executor, &[&bytes], notices, &[]).await;
        let result = &results[0].tool_result;
        if limit == 1 {
            // 已有足够的预览，后续代码行不应被读取。
            assert!(!result.is_error);
            assert_eq!(result.content.len(), 2);
            assert!(text(&result.content[0]).contains("未保存"));
            assert_eq!(text(&result.content[1]), source.lines().next().unwrap());
        } else {
            assert!(result.is_error);
            let message = result.text_content();
            assert!(message.contains("业务已返回，工具输出转换失败"));
            assert!(message.contains("遇到非文档源码行"));
        }
    }
}

#[tokio::test]
async fn utf8_budget_spills_complete_original_blocks_and_limits_error_text() {
    let directory = workspace_temp();
    let [bytes, _lines, _backup] = calls();
    let original = fs::read_to_string(root().join("src/lib.rs")).unwrap();
    let boundary = original.find(|c: char| !c.is_ascii()).unwrap();
    let mut settings = config(ToolSet::build([source_bytes()]).unwrap(), directory.path());
    settings.output.max_bytes = NonZeroUsize::new(boundary + 1).unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let mut executor = ToolExecutor::new(settings, move |info| {
        match info.phase {
            ExecutionPhase::Before(_) => {
                // 落盘地址在结束阶段才可用。
            }
            ExecutionPhase::After(end) => tx.try_send(end.tool_result.text_content()).unwrap(),
        }
    });
    executor.add(bytes.clone()).await.unwrap();
    let result = executor
        .wait_all()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .tool_result;
    assert_eq!(rx.recv().await.unwrap(), result.text_content());
    assert!(!result.is_error);
    assert_eq!(result.content.len(), 3);
    let detail = text(&result.content[0]);
    assert!(detail.contains(&format!("保留前 {boundary} 字节")));
    assert!(detail.contains(&format!("共 {} 字节", original.len())));
    assert_eq!(
        format!("{}{}", text(&result.content[1]), text(&result.content[2])),
        original.split_at(boundary).0
    );
    let file = fs::read_dir(directory.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(detail.contains(&file.display().to_string()));
    let saved = fs::read_to_string(file).unwrap();
    let blocks: Vec<ToolExecOutput> = saved
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        format!("{}{}", text(&blocks[0]), text(&blocks[1])),
        original
    );

    let set = ToolSet::build([missing_file(directory.path().to_path_buf())]).unwrap();
    let mut settings = config(set, directory.path());
    settings.output.spill_directory = None;
    settings.output.max_bytes = NonZeroUsize::new(bytes.name.as_str().len()).unwrap();
    let mut executor = ToolExecutor::new(settings, |info| assert_eq!(info.order, 0));
    executor.add(bytes).await.unwrap();
    let failure = executor
        .wait_all()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .tool_result;
    assert!(failure.is_error);
    assert_eq!(text(&failure.content[1]), "file_bytes");
    assert!(text(&failure.content[0]).contains("未保存"));
}

#[tokio::test]
async fn block_budget_keeps_preview_and_reports_a_real_spill_failure() {
    let directory = workspace_temp();
    let [bytes, _lines, _backup] = calls();
    for save in [true, false] {
        let mut settings = config(ToolSet::build([source_bytes()]).unwrap(), directory.path());
        settings.output.max_blocks = NonZeroUsize::MIN;
        // 文件本身无法用作输出目录，系统应返回实际 I/O 错误。
        settings.output.spill_directory = save.then(|| root().join("src/lib.rs"));
        let mut executor = ToolExecutor::new(settings, |info| assert_eq!(info.order, 0));
        executor.add(bytes.clone()).await.unwrap();
        let result = executor
            .wait_all()
            .await
            .unwrap()
            .pop()
            .unwrap()
            .tool_result;
        assert_eq!(result.is_error, save);
        assert_eq!(result.content.len(), 2);
        assert_eq!(text(&result.content[1]), "//!");
        let detail = text(&result.content[0]);
        assert!(detail.contains(if save { "落盘失败" } else { "未保存" }));
        assert!(!detail.contains("完整内容见"));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn cancelled_before_submission_runs_no_tools_and_does_not_poison_the_next_batch() {
    let [bytes, lines, backup] = calls();
    let directory = workspace_temp();
    let set = tools();
    let settings = config(Arc::clone(&set), directory.path());
    settings.cancellation.cancel();
    let (tx, notices) = mpsc::unbounded_channel();
    let mut executor = ToolExecutor::new(settings, observe(tx, Instant::now()));
    let submitted = [&bytes, &lines, &backup];
    for (index, &call) in submitted.iter().enumerate() {
        assert_eq!(executor.add(call.clone()).await.unwrap(), index);
    }
    let results = finish(executor, &submitted, notices, &[0, 1, 2]).await;
    for record in results {
        assert!(
            record
                .tool_result
                .text_content()
                .contains("开始前已取消，未执行")
        );
    }
    let file = directory.path().join("backup.rs");
    assert!(!file.try_exists().unwrap());

    // 同一工具集进入新一轮，取消令牌和执行序号由新批次独立持有。
    let (tx, notices) = mpsc::unbounded_channel();
    let mut next = ToolExecutor::new(config(set, directory.path()), observe(tx, Instant::now()));
    assert_eq!(next.add(backup.clone()).await.unwrap(), 0);
    let results = finish(next, &[&backup], notices, &[]).await;
    assert!(!results[0].tool_result.is_error);
    assert_eq!(
        fs::read(file).unwrap(),
        fs::read(root().join("src/run.rs")).unwrap()
    );
}

#[tokio::test]
async fn preparation_and_exclusive_panics_do_not_stop_the_scheduler() {
    let directory = workspace_temp();
    let base = directory.path().to_path_buf();
    // 工作副本发生切换，旧调用路径已无法相对于新根目录解析。
    let read = ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        None,
        metadata("filesystem"),
        move |args| {
            let source = args.source();
            let relative = source.strip_prefix(&base).expect("源码已不在当前工作副本");
            let path = base.join(relative);
            Ok(Invocation::concurrent(
                async move { Ok(async_fs::metadata(path).await?.len()) },
                number,
            ))
        },
    )
    .unwrap();
    // 独占工具假设备份目录已就绪，真实复制失败后触发 panic。
    let copy =
        ToolBinding::typed::<Backup>(name("backup_source"), None, metadata("archive"), |args| {
            Ok(Invocation::exclusive(
                move |base: &mut PathBuf| {
                    Box::pin(async move {
                        let path = base.join(args.relative_path());
                        Ok(async_fs::copy(args.source(), path)
                            .await
                            .expect("无法创建源文件备份"))
                    })
                },
                number,
            ))
        })
        .unwrap();
    let set = ToolSet::build([read, copy, rust_sources()]).unwrap();
    let (tx, notices) = mpsc::unbounded_channel();
    let mut executor =
        ToolExecutor::new(config(set, directory.path()), observe(tx, Instant::now()));
    let [bytes, lines, backup] = calls();
    let submitted = [&bytes, &backup, &lines];
    for &call in &submitted {
        executor.add(call.clone()).await.unwrap();
    }
    let results = finish(executor, &submitted, notices, &[0]).await;
    let preparation = results[0].tool_result.text_content();
    assert!(preparation.contains("工具准备异常") && preparation.contains("源码已不在当前工作副本"));
    let failed = &results[1].tool_result;
    assert!(failed.is_error);
    let message = failed.text_content();
    assert!(message.contains("工具异常退出") && message.contains("无法创建源文件备份"));
    assert!(message.contains("外部操作结果未知"));
    assert!(!directory.path().join("src/run.rs").try_exists().unwrap());
    let count = fs::read_to_string(root().join("src/executor.rs"))
        .unwrap()
        .lines()
        .count();
    assert!(!results[2].tool_result.is_error);
    assert_eq!(results[2].tool_result.text_content(), count.to_string());
}

struct BackupPath;
impl ToolContract for BackupPath {
    type Input = FileInput;
    type Output = PathBuf;
}

#[tokio::test]
async fn panic_rendering_completed_write_does_not_retry_or_lose_the_next_result() {
    let directory = workspace_temp();
    let copy = ToolBinding::typed::<BackupPath>(
        name("backup_source"),
        None,
        metadata("archive"),
        |args| {
            Ok(Invocation::exclusive(
                move |base: &mut PathBuf| {
                    Box::pin(async move {
                        // 每次执行都会创建独立文件。若发生隐式重试，目录会多出一份产物。
                        let output = NamedTempFile::new_in(base)?;
                        async_fs::copy(args.source(), output.path()).await?;
                        let (_, path) = output.keep().map_err(|failure| failure.error)?;
                        Ok(path)
                    })
                },
                |path| {
                    // 备份实际位于独立目录，输出转换错误地假定它在源码目录内。
                    let relative = path
                        .strip_prefix(root().join("src"))
                        .expect("备份路径无法相对化");
                    Ok([ToolExecOutput::text(relative.display().to_string(), None)])
                },
            ))
        },
    )
    .unwrap();
    let set = ToolSet::build([copy, files()]).unwrap();
    let (tx, notices) = mpsc::unbounded_channel();
    let mut executor =
        ToolExecutor::new(config(set, directory.path()), observe(tx, Instant::now()));
    let [bytes, _lines, backup] = calls();
    executor.add(backup.clone()).await.unwrap();
    executor.add(bytes.clone()).await.unwrap();
    let results = finish(executor, &[&backup, &bytes], notices, &[]).await;
    let failed = &results[0].tool_result;
    assert!(failed.is_error);
    let message = failed.text_content();
    assert!(
        message.contains("业务已返回，工具输出转换失败") && message.contains("备份路径无法相对化")
    );
    assert!(!message.contains("外部操作结果未知"));
    let mut entries = fs::read_dir(directory.path()).unwrap();
    let saved = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    assert_eq!(
        fs::read(saved).unwrap(),
        fs::read(root().join("src/run.rs")).unwrap()
    );
    assert!(!results[1].tool_result.is_error);
    assert_eq!(
        results[1].tool_result.text_content(),
        fs::read(root().join("src/lib.rs"))
            .unwrap()
            .len()
            .to_string()
    );
}
