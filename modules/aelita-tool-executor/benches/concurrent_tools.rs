//! 真实文件工具的流式并发基准。每个样本使用独立进程，避免复用上一轮的堆和工作集峰值。
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::unwrap_used
)]

#[path = "../tests/support/libraries.rs"]
mod libraries;
#[path = "support/memory.rs"]
mod memory;

use std::env;
use std::fs;
use std::future::ready;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use aelita_tool_executor::{
    ExecutionConfig, ExecutionPhase, Invocation, ToolBinding, ToolExecutionInfo, ToolExecutor,
    ToolSet,
};
use aelita_tools::ToolContract;
use aelita_types::basic_types::{ToolExecOutput, ToolUse};
use serde_json::json;
use tokio::fs as async_fs;
use tokio::runtime::Builder;
use tokio::time::timeout;

use libraries::{FileInput, config, files, metadata, name, root, tools, workspace_temp};

const REPEATS: usize = 5;
const QUEUE: usize = 64;
const FIXTURE: &str = include_str!("../tests/fixtures/qwen-tool-uses.jsonl");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    Counts,
    Source,
    Mixed,
    Series,
}

use Workload::{Counts, Mixed, Series, Source};

// 固定总量看并发，固定并发看批量，最后对照正文大小和独占写入的影响。
const CASES: &[(Workload, usize, usize)] = &[
    (Counts, 10_000, 1),
    (Counts, 10_000, 4),
    (Counts, 10_000, 8),
    (Counts, 10_000, 16),
    (Counts, 10_000, 32),
    (Counts, 10_000, 64),
    (Counts, 10_000, 128),
    (Counts, 10_000, 256),
    (Counts, 1_000, 16),
    (Counts, 50_000, 16),
    (Counts, 100_000, 16),
    (Source, 10_000, 16),
    (Mixed, 10_000, 16),
    (Series, 10_000, 16),
];

/// 使用同一份模型路径参数，把行数统计工具切换为返回源码各行全文的实现。
struct SourceLines;
impl ToolContract for SourceLines {
    type Input = FileInput;
    type Output = String;
}

fn source_lines() -> ToolBinding<PathBuf> {
    ToolBinding::typed::<SourceLines>(name("rust_lines"), None, metadata("rust"), |args| {
        Ok(Invocation::concurrent(
            async move { Ok(async_fs::read_to_string(args.source()).await?) },
            |source| Ok([ToolExecOutput::text(source, None)]),
        ))
    })
    .unwrap()
}

fn input_index(workload: Workload, order: usize) -> usize {
    // 每百次插入一次真实备份，前面的读取必须全部完成才能开始写入。
    if workload == Mixed && order % 100 == 99 {
        return 2;
    }
    order % 2
}

struct Progress {
    active: AtomicUsize,
    high_water: AtomicUsize,
    finished: AtomicUsize,
    first_ns: AtomicU64,
    latency_ns: Vec<AtomicU64>,
}

impl Progress {
    fn observe(&self, info: ToolExecutionInfo<'_>, elapsed: Duration) {
        let now = elapsed.as_nanos() as u64;
        match info.phase {
            ExecutionPhase::Before(_) => {
                let active = self.active.fetch_add(1, Relaxed) + 1;
                self.high_water.fetch_max(active, Relaxed);
                if info.order == 0 {
                    self.first_ns.store(now, Relaxed);
                }
            }
            ExecutionPhase::After(_) => {
                self.active.fetch_sub(1, Relaxed);
                // 复用提交时间槽保存耗时，回调中不复制工具输入或结果。
                let slot = &self.latency_ns[info.order];
                slot.store(now - slot.load(Relaxed), Relaxed);
                self.finished.fetch_add(1, Relaxed);
            }
        }
    }
}

/// 所有批次共用同一组录制输入和独立读取的期望值。
struct Replay {
    workload: Workload,
    lines: Vec<&'static str>,
    calls: Vec<ToolUse>,
    expected: [String; 3],
}

async fn sample(workload: Workload, count: usize, limit: usize, round: usize) {
    let directory = workspace_temp();
    let library = match workload {
        Counts | Mixed | Series => tools(),
        Source => ToolSet::build([files(), source_lines()]).unwrap(),
    };
    let lines: Vec<_> = FIXTURE.lines().collect();
    let calls: Vec<ToolUse> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let source = fs::read_to_string(root().join("src/executor.rs")).unwrap();
    let backup = fs::read(root().join("src/run.rs")).unwrap();
    let expected = [
        fs::read(root().join("src/lib.rs"))
            .unwrap()
            .len()
            .to_string(),
        match workload {
            Counts | Mixed | Series => source.lines().count().to_string(),
            Source => source,
        },
        backup.len().to_string(),
    ];
    let settings = || {
        let mut settings = config(Arc::clone(&library), directory.path());
        settings.max_concurrency = NonZeroUsize::new(limit).unwrap();
        settings.queue_capacity = NonZeroUsize::new(QUEUE).unwrap();
        settings.output.max_bytes = NonZeroUsize::new(16 * 1024).unwrap();
        settings
    };

    // 先实际读取两类文件，使线程池初始化和首次文件访问落在计时区间外。
    let warm = ToolExecutor::new(settings(), |_| async {
        // 预热不采集通知。
    });
    for order in 0..256 {
        warm.add(order, calls[order % 2].clone()).await.unwrap();
    }
    let warmed = warm.wait_all().await.unwrap();
    assert_eq!(warmed.len(), 256);
    assert!(warmed.iter().all(|item| !item.tool_result.is_error));
    drop(warmed);

    let replay = Replay {
        workload,
        lines,
        calls,
        expected,
    };
    // 连续批次共用运行时和工具集。每批校验并释放结果后，才创建下一个执行器。
    let batches = if workload == Series { 10 } else { 1 };
    for batch in 1..=batches {
        measure(&replay, settings(), count, round, batch).await;
    }
    if workload == Mixed {
        assert_eq!(
            fs::read(directory.path().join("backup.rs")).unwrap(),
            backup
        );
    }
}

async fn measure(
    replay: &Replay,
    settings: ExecutionConfig<PathBuf>,
    count: usize,
    round: usize,
    batch: usize,
) {
    let workload = replay.workload;
    let limit = settings.max_concurrency.get();
    let progress = Arc::new(Progress {
        active: AtomicUsize::new(0),
        high_water: AtomicUsize::new(0),
        finished: AtomicUsize::new(0),
        first_ns: AtomicU64::new(u64::MAX),
        latency_ns: (0..count).map(|_| AtomicU64::new(u64::MAX)).collect(),
    });
    let observer = Arc::clone(&progress);
    #[cfg(windows)]
    let before = memory::process();
    // 第零轮单独测量堆分配，不把跨线程计数的竞争带入吞吐量样本。
    if round == 0 {
        memory::start();
    }
    let start = Instant::now();
    let executor = ToolExecutor::new(settings, move |info| {
        observer.observe(info, start.elapsed());
        ready(())
    });
    for order in 0..count {
        // 逐条解码真实调用，让每份 ToolUse 独立持有参数，避免克隆同一份 Arc 低估内存。
        let call = serde_json::from_str(replay.lines[input_index(workload, order)]).unwrap();
        progress.latency_ns[order].store(start.elapsed().as_nanos() as u64, Relaxed);
        executor.add(order, call).await.unwrap();
    }
    let submitted = start.elapsed();
    let results = executor.wait_all().await.unwrap();
    let total = start.elapsed();
    let (requests, requested) = memory::stop();
    #[cfg(windows)]
    let held = memory::process();

    let active = progress.high_water.load(Relaxed);
    assert!((1..=limit).contains(&active));
    assert_eq!(progress.active.load(Relaxed), 0);
    assert_eq!(progress.finished.load(Relaxed), count);
    assert_ne!(progress.first_ns.load(Relaxed), u64::MAX);
    assert_eq!(results.len(), count);
    for (order, result) in results.iter().enumerate() {
        let index = input_index(workload, order);
        assert_eq!(result.order, order);
        assert_eq!(result.tool_use, replay.calls[index]);
        assert_eq!(result.tool_result.tool_call_id, replay.calls[index].id);
        assert!(!result.tool_result.is_error);
        assert_eq!(result.tool_result.text_content(), replay.expected[index]);
    }
    let released = memory::released_by_drop(results);
    #[cfg(windows)]
    let after = memory::process();
    if round == 0 {
        println!(
            "{}",
            json!({
                "workload": format!("{workload:?}"), "count": count, "limit": limit, "batch": batch,
                "requests": requests, "requested_bytes": requested, "result_bytes": released,
            })
        );
        return;
    }

    // 排序复用观测数组，不额外分配第二份延迟样本。
    let mut progress = Arc::try_unwrap(progress).unwrap_or_else(|_| panic!("回调未释放"));
    progress
        .latency_ns
        .sort_unstable_by_key(|value| value.load(Relaxed));
    let p95 = progress.latency_ns[(count * 95).div_ceil(100) - 1].load(Relaxed);
    #[cfg(windows)]
    let process = json!({
        "base_ws": before.WorkingSetSize, "peak_ws": held.PeakWorkingSetSize,
        "held_ws": held.WorkingSetSize, "after_ws": after.WorkingSetSize,
        "base_private": before.PrivateUsage, "peak_private": held.PeakPagefileUsage,
        "held_private": held.PrivateUsage, "after_private": after.PrivateUsage,
    });
    #[cfg(not(windows))]
    let process = serde_json::Value::Null;
    println!(
        "{}",
        json!({
            "workload": format!("{workload:?}"), "count": count, "limit": limit, "round": round, "batch": batch,
            "active": active, "total_us": total.as_micros(), "wait_us": (total - submitted).as_micros(),
            "first_ns": progress.first_ns.load(Relaxed), "p95_ns": p95, "process": process,
            "result_bytes": released,
        })
    );
}

fn main() {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("--bench") => {
            // 在轮次间交替顺序，避免固定把高并发安排在最后。每次只运行一个子进程。
            let executable = env::current_exe().unwrap();
            for round in 0..=REPEATS {
                for step in 0..CASES.len() {
                    let index = if round % 2 == 0 {
                        step
                    } else {
                        CASES.len() - 1 - step
                    };
                    let status = Command::new(&executable)
                        .arg("--sample")
                        .arg(index.to_string())
                        .arg(round.to_string())
                        .status()
                        .unwrap();
                    assert!(status.success(), "第 {round} 轮第 {index} 组失败，{status}");
                }
            }
        }
        Some("--sample") => {
            let index = args.next().unwrap().parse::<usize>().unwrap();
            let (workload, count, limit) = CASES[index];
            let round = args.next().unwrap().parse().unwrap();
            Builder::new_multi_thread()
                .worker_threads(4)
                .max_blocking_threads(32)
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    timeout(
                        Duration::from_secs(90),
                        sample(workload, count, limit, round),
                    )
                    .await
                    .expect("单批执行超时");
                });
        }
        Some(_) | None => {
            // cargo test --all-targets 只检查本入口，重负载由 cargo bench 显式触发。
        }
    }
}
