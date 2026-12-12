//! 调用方提供序号。调度任务按入队顺序派发工具，回收时按调用方的序号交付结果。

use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use aelita_types::basic_types::ToolUse;
use aelita_types::context::ToolResultItem;
use aelita_types::id::DurationMs;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::output::failure;
use crate::run::{Job, Runner, ToolError, ToolExecutionInfo, panic_message};
use crate::{OutputLimits, ToolSet};

/// 一批工具共享的外部资源。独占资源移入本批，避免跨任务共享可写状态。
pub struct ExecutionConfig<C> {
    pub tools: Arc<ToolSet<C>>,
    /// 仅独占工具可借用。不需要可变资源时由调用方传入 ()。
    pub exclusive: C,
    /// 同时派发的最大任务数。独占工具等待所有前序任务退出。
    pub max_concurrency: NonZeroUsize,
    /// 提交队列的容量，队列满时 add 等待可用位置。
    pub queue_capacity: NonZeroUsize,
    /// 每次业务执行的独立时限，None 表示不设限。
    pub timeout: Option<Duration>,
    /// 取消作用于本批，已完成的调用保留原结果。
    pub cancellation: CancellationToken,
    pub output: OutputLimits,
}

/// 每条结果保留提交时的原始序号，包括未通过校验、取消和业务失败的调用。
#[derive(Debug)]
pub struct ToolExecutionResult {
    pub order: usize,
    pub tool_use: ToolUse,
    pub tool_result: ToolResultItem,
    /// 与 After 通知共用业务执行耗时。未开始执行时为 None。
    pub duration_ms: Option<DurationMs>,
}

impl ToolExecutionResult {
    pub(crate) async fn failed(
        order: usize,
        call: ToolUse,
        error: ToolError,
        limits: &OutputLimits,
    ) -> Self {
        let result = failure(&call, error, limits).await;
        Self {
            order,
            tool_use: call,
            tool_result: result,
            duration_ms: None,
        }
    }
}

#[derive(Debug, Error)]
#[error("执行器已经停止接收，工具 {} 未添加", .tool_use.name)]
pub struct AddError {
    pub order: usize,
    pub tool_use: ToolUse,
}

/// 批次无法完整交付时仍交还已回收的结果。单条工具失败由对应的结果标记。
#[derive(Debug, Error)]
#[error("批次回收失败，{reasons:?}")]
pub struct WaitError {
    pub completed: Vec<ToolExecutionResult>,
    pub reasons: Vec<String>,
}

/// 每个实例只接收一批调用。释放未等待的实例会终止调度及其拥有的异步任务。
pub struct ToolExecutor {
    input: mpsc::Sender<Submission>,
    driver: AbortOnDropHandle<Result<Vec<ToolExecutionResult>, WaitError>>,
}

struct Submission {
    order: usize,
    call: ToolUse,
}

impl ToolExecutor {
    /// 启动本批调度。每个工具依次等待开始通知、业务执行和结束通知。
    pub fn new<C, F, Fut>(config: ExecutionConfig<C>, on_tool: F) -> Self
    where
        C: Send + 'static,
        F: Fn(ToolExecutionInfo<'_>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (input, receiver) = mpsc::channel(config.queue_capacity.get());
        let driver = tokio::spawn(schedule(config, on_tool, receiver));
        Self {
            input,
            driver: AbortOnDropHandle::new(driver),
        }
    }

    /// 序号由调用方指定，可以跳号。队列满时等待，提交失败时交还原调用和序号。
    pub async fn add(&self, order: usize, tool_use: ToolUse) -> Result<(), AddError> {
        self.input
            .send(Submission {
                order,
                call: tool_use,
            })
            .await
            .map_err(|error| AddError {
                order,
                tool_use: error.0.call,
            })
    }

    /// 等待全部已接收的工具完成。拒绝项等未提交的序号不占用返回位置。
    pub async fn wait_all(self) -> Result<Vec<ToolExecutionResult>, WaitError> {
        drop(self.input);
        self.driver.await.map_err(|error| WaitError {
            completed: Vec::new(),
            reasons: vec![error.to_string()],
        })?
    }
}

/// 只在有空闲执行名额时取出队首。独占调用在本任务内直接运行，后继不能越过它。
async fn schedule<C, F, Fut>(
    config: ExecutionConfig<C>,
    on_tool: F,
    mut input: mpsc::Receiver<Submission>,
) -> Result<Vec<ToolExecutionResult>, WaitError>
where
    C: Send + 'static,
    F: Fn(ToolExecutionInfo<'_>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut exclusive = config.exclusive;
    let runner = Arc::new(Runner {
        on_tool,
        cancellation: config.cancellation,
        timeout: config.timeout,
        limits: config.output,
    });
    let mut completed = Vec::new();
    let mut reasons = Vec::new();
    let mut running = JoinSet::new();
    loop {
        let submission = tokio::select! {
            biased;
            Some(done) = running.join_next(), if !running.is_empty() => {
                collect(done, &mut completed, &mut reasons);
                continue;
            }
            next = input.recv(), if running.len() < config.max_concurrency.get() => next,
        };
        let Submission { order, call } = match submission {
            Some(item) => item,
            None => break,
        };
        let prepared = if runner.cancellation.is_cancelled() {
            Err(ToolError::NotStarted)
        } else {
            catch_unwind(AssertUnwindSafe(|| {
                config.tools.prepare(&call.name, &call.input)
            }))
            .map_err(|payload| ToolError::Preparation(panic_message(payload)))
            .flatten()
        };
        match prepared {
            Err(error) => completed
                .push(ToolExecutionResult::failed(order, call, error, &runner.limits).await),
            Ok(Job::Concurrent(operation)) => {
                let worker = Arc::clone(&runner);
                running.spawn(async move { worker.execute(order, call, operation).await });
            }
            Ok(Job::Exclusive(operation)) => {
                while let Some(done) = running.join_next().await {
                    collect(done, &mut completed, &mut reasons);
                }
                let done = runner.execute(order, call, operation(&mut exclusive)).await;
                completed.push(done);
            }
        }
    }
    while let Some(done) = running.join_next().await {
        collect(done, &mut completed, &mut reasons);
    }
    // 执行时不预留槽位，序号有空缺时内存只随实际提交数增长。
    completed.sort_unstable_by_key(|entry| entry.order);
    if reasons.is_empty() {
        Ok(completed)
    } else {
        Err(WaitError { completed, reasons })
    }
}

/// 单个并行任务回收失败时继续接收其他任务的结果。
fn collect(
    item: Result<ToolExecutionResult, JoinError>,
    completed: &mut Vec<ToolExecutionResult>,
    reasons: &mut Vec<String>,
) {
    match item {
        Ok(result) => completed.push(result),
        Err(error) => reasons.push(format!("任务 {} 回收失败，{error}", error.id())),
    }
}
