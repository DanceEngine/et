//! 添加端独占计数器，调度任务独占队列和结果位置。等待全部结果不参与启动工作。

use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use aelita_types::basic_types::ToolUse;
use aelita_types::context::ToolResultItem;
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

/// 每次成功添加都占一个序号，包括未通过校验、取消和业务失败的调用。
#[derive(Debug)]
pub struct ToolExecutionResult {
    pub order: usize,
    pub tool_use: ToolUse,
    pub tool_result: ToolResultItem,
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
        }
    }
}

#[derive(Debug, Error)]
#[error("执行器已经停止接收，工具 {} 未添加", .tool_use.name)]
pub struct AddError {
    pub tool_use: ToolUse,
}

/// 批次无法完整交付时仍交还已回收的结果。单条工具失败由对应的结果标记。
#[derive(Debug, Error)]
#[error("批次回收失败，缺失序号 {missing:?}，原因 {reasons:?}")]
pub struct WaitError {
    pub completed: Vec<ToolExecutionResult>,
    pub missing: Vec<usize>,
    pub reasons: Vec<String>,
}

/// 每个实例只接收一批调用。释放未等待的实例会终止调度及其拥有的异步任务。
pub struct ToolExecutor {
    next_order: usize,
    input: mpsc::Sender<Submission>,
    driver: AbortOnDropHandle<Results>,
}

struct Submission {
    order: usize,
    call: ToolUse,
}

struct Results {
    slots: Vec<Option<ToolExecutionResult>>,
    errors: Vec<String>,
}

impl Results {
    fn complete(&mut self, item: Result<ToolExecutionResult, JoinError>) {
        let done = match item {
            Ok(done) => done,
            Err(error) => {
                self.errors
                    .push(format!("任务 {} 回收失败，{error}", error.id()));
                return;
            }
        };
        let order = done.order;
        match self.slots.get_mut(order) {
            Some(slot @ None) => *slot = Some(done),
            Some(Some(_)) => self.errors.push(format!("重复结果，序号 {order}")),
            None => self.errors.push(format!("结果序号越界，序号 {order}")),
        }
    }

    fn finish(self, count: usize) -> Result<Vec<ToolExecutionResult>, WaitError> {
        let mut missing = Vec::new();
        let received = self.slots.len();
        let completed = self
            .slots
            .into_iter()
            .enumerate()
            .filter_map(|(order, slot)| {
                if slot.is_none() {
                    missing.push(order);
                }
                slot
            })
            .collect();
        missing.extend(received..count);
        if missing.is_empty() && self.errors.is_empty() {
            return Ok(completed);
        }
        Err(WaitError {
            completed,
            missing,
            reasons: self.errors,
        })
    }
}

impl ToolExecutor {
    /// 在当前 Tokio 运行时中启动单一调度任务。回调只观察本批执行事实。
    pub fn new<C, F>(config: ExecutionConfig<C>, on_tool: F) -> Self
    where
        C: Send + 'static,
        F: for<'a> Fn(ToolExecutionInfo<'a>) + Send + Sync + 'static,
    {
        let (input, receiver) = mpsc::channel(config.queue_capacity.get());
        let driver = tokio::spawn(schedule(config, on_tool, receiver));
        Self {
            next_order: 0,
            input,
            driver: AbortOnDropHandle::new(driver),
        }
    }

    /// 等到队列可接收才占用序号，提交和计数之间没有让出执行权的步骤。
    pub async fn add(&mut self, tool_use: ToolUse) -> Result<usize, AddError> {
        let permit = match self.input.reserve().await {
            Ok(permit) => permit,
            Err(_closed) => return Err(AddError { tool_use }),
        };
        let order = self.next_order;
        permit.send(Submission {
            order,
            call: tool_use,
        });
        self.next_order += 1;
        Ok(order)
    }

    /// 关闭唯一的提交端，排空等待队列和在途任务，移交所有结果。
    pub async fn wait_all(self) -> Result<Vec<ToolExecutionResult>, WaitError> {
        drop(self.input);
        match self.driver.await {
            Ok(results) => results.finish(self.next_order),
            Err(error) => Err(WaitError {
                completed: Vec::new(),
                missing: (0..self.next_order).collect(),
                reasons: vec![error.to_string()],
            }),
        }
    }
}

/// 只在有空闲执行名额时取出队首。独占调用在本任务内直接运行，后继不能越过它。
async fn schedule<C, F>(
    config: ExecutionConfig<C>,
    on_tool: F,
    mut input: mpsc::Receiver<Submission>,
) -> Results
where
    C: Send + 'static,
    F: for<'a> Fn(ToolExecutionInfo<'a>) + Send + Sync + 'static,
{
    let mut exclusive = config.exclusive;
    let runner = Arc::new(Runner {
        on_tool,
        cancellation: config.cancellation,
        timeout: config.timeout,
        limits: config.output,
    });
    let mut results = Results {
        slots: Vec::new(),
        errors: Vec::new(),
    };
    let mut running = JoinSet::new();
    loop {
        let submission = tokio::select! {
            biased;
            Some(done) = running.join_next(), if !running.is_empty() => {
                results.complete(done);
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
            Err(error) => results.slots.push(Some(
                ToolExecutionResult::failed(order, call, error, &runner.limits).await,
            )),
            Ok(Job::Concurrent(operation)) => {
                results.slots.push(None);
                let worker = Arc::clone(&runner);
                running.spawn(async move { worker.execute(order, call, operation).await });
            }
            Ok(Job::Exclusive(operation)) => {
                while let Some(done) = running.join_next().await {
                    results.complete(done);
                }
                results.slots.push(None);
                let done = runner.execute(order, call, operation(&mut exclusive)).await;
                results.complete(Ok(done));
            }
        }
    }
    while let Some(done) = running.join_next().await {
        results.complete(done);
    }
    results
}
