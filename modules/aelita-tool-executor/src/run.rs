//! 业务输入和输出在工具实现内保持具体类型，仅在进入异构队列时擦除。

use std::any::Any;
use std::future::{Future, pending};
use std::io;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use aelita_types::basic_types::{ToolExecOutput, ToolInput, ToolUse};
use aelita_types::context::ToolResultItem;
use aelita_types::id::{DurationMs, ToolCallId, ToolName};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use thiserror::Error;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::executor::ToolExecutionResult;
use crate::output::{Blocks, OutputLimits, collect, failure};

/// 工具运行前后向上层借出本次调用的信息，调用方自行绑定会话和发送端。
pub struct ToolExecutionInfo<'a> {
    pub order: usize,
    pub tool_use_id: &'a ToolCallId,
    pub tool_name: &'a ToolName,
    pub phase: ExecutionPhase<'a>,
}

pub enum ExecutionPhase<'a> {
    /// 完成校验并获得执行名额，此时尚未调用业务函数。
    Before(&'a ToolInput),
    /// 执行已结束，结果已可供上层读取。
    After(ExecutionEnd<'a>),
}

pub struct ExecutionEnd<'a> {
    /// 只计业务函数耗时，排除排队、通知、输出转换和落盘。
    pub duration_ms: DurationMs,
    pub tool_result: &'a ToolResultItem,
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("找不到工具实现 {0}")]
    UnknownTool(ToolName),
    #[error("参数不合法，{0}")]
    Input(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("参数不符合工具契约，{0}")]
    InvalidInput(String),
    #[error("工具 I/O 失败，{0}")]
    Io(#[from] io::Error),
    #[error("工具执行失败，{0}")]
    Execution(String),
    #[error("业务已返回，工具输出转换失败，{0}")]
    Conversion(String),
    #[error("开始前已取消，未执行")]
    NotStarted,
    #[error("执行已取消，外部操作结果未知")]
    Cancelled,
    #[error("执行超时，外部操作结果未知")]
    Timeout,
    #[error("工具准备异常，{0}")]
    Preparation(String),
    #[error("工具异常退出，外部操作结果未知，{0}")]
    Panic(String),
}

type Exclusive<C> = Box<dyn for<'a> FnOnce(&'a mut C) -> BoxFuture<'a, Measured> + Send>;

pub(crate) enum Job<C> {
    Concurrent(BoxFuture<'static, Measured>),
    Exclusive(Exclusive<C>),
}

/// O 将工具的业务返回类型固定到绑定处，调度器不需要保存或向下转型业务对象。
pub struct Invocation<C, O> {
    pub(crate) job: Job<C>,
    output: PhantomData<fn(O)>,
}

impl<C: Send + 'static, O: 'static> Invocation<C, O> {
    /// 并行操作只携带自己拥有的输入与可共享资源。业务 Future 在派发时才首次轮询。
    pub fn concurrent<I>(
        operation: impl Future<Output = Result<O, ToolError>> + Send + 'static,
        render: impl FnOnce(O) -> Result<I, ToolError> + Send + 'static,
    ) -> Self
    where
        I: IntoIterator<Item = ToolExecOutput> + 'static,
        I::IntoIter: Send + 'static,
    {
        Self {
            job: Job::Concurrent(Box::pin(measure(operation, render))),
            output: PhantomData,
        }
    }

    /// 独占资源只在前序任务回收完毕后借出，借用不会进入并行任务。
    pub fn exclusive<I>(
        operation: impl for<'a> FnOnce(&'a mut C) -> BoxFuture<'a, Result<O, ToolError>>
        + Send
        + 'static,
        render: impl FnOnce(O) -> Result<I, ToolError> + Send + 'static,
    ) -> Self
    where
        I: IntoIterator<Item = ToolExecOutput> + 'static,
        I::IntoIter: Send + 'static,
    {
        Self {
            job: Job::Exclusive(Box::new(move |context| {
                Box::pin(measure(async move { operation(context).await }, render))
            })),
            output: PhantomData,
        }
    }
}

pub(crate) struct Measured {
    elapsed: Duration,
    blocks: Result<Blocks, ToolError>,
}

/// 业务函数返回时立即停止计时。转换和按块采集都在计时区间外。
async fn measure<O, I>(
    operation: impl Future<Output = Result<O, ToolError>>,
    render: impl FnOnce(O) -> Result<I, ToolError>,
) -> Measured
where
    I: IntoIterator<Item = ToolExecOutput>,
    I::IntoIter: Send + 'static,
{
    let start = Instant::now();
    let result = operation.await;
    let elapsed = start.elapsed();
    let blocks = result.and_then(|value| {
        catch_unwind(AssertUnwindSafe(|| {
            render(value).map(|items| Blocks::new(items.into_iter()))
        }))
        .map_err(|payload| ToolError::Conversion(panic_message(payload)))?
    });
    Measured { elapsed, blocks }
}

/// 只在标准库的异常边界读取 panic 载荷，业务输入和输出始终受契约约束。
pub(crate) fn panic_message(payload: Box<dyn Any + Send>) -> String {
    match payload.downcast::<String>() {
        Ok(message) => *message,
        Err(other) => match other.downcast::<&'static str>() {
            Ok(message) => String::from(*message),
            Err(unknown) => format!("非文本异常 {:?}", (*unknown).type_id()),
        },
    }
}

pub(crate) struct Runner<F> {
    pub on_tool: F,
    pub cancellation: CancellationToken,
    pub timeout: Option<Duration>,
    pub limits: OutputLimits,
}

impl<F, Fut> Runner<F>
where
    F: Fn(ToolExecutionInfo<'_>) -> Fut,
    Fut: Future<Output = ()> + Send,
{
    async fn notify(&self, order: usize, call: &ToolUse, phase: ExecutionPhase<'_>) {
        let info = ToolExecutionInfo {
            order,
            tool_use_id: &call.id,
            tool_name: &call.name,
            phase,
        };
        // 回调构建和等待阶段的异常均由宿主的 panic hook 报告，保持业务结果独立。
        let notify = async { (self.on_tool)(info).await };
        match AssertUnwindSafe(notify).catch_unwind().await {
            Ok(()) => {
                // 上层自行接收和处理通知。
            }
            Err(payload) => drop(payload),
        }
    }

    /// 已经完成的业务结果优先于同时到达的取消。停止仅结束本次 Future，不撤销外部写入。
    async fn controlled(&self, operation: impl Future<Output = Measured>) -> Measured {
        let start = Instant::now();
        // 首次轮询业务函数前建立计时器，函数第一次让出执行权时已消耗的时间也计入超时。
        let timer = self.timeout.map(sleep);
        let deadline = async move {
            match timer {
                Some(timer) => timer.await,
                None => pending::<()>().await,
            }
        };
        let error = tokio::select! {
            biased;
            result = AssertUnwindSafe(operation).catch_unwind() => match result {
                Ok(measured) => return measured,
                Err(payload) => ToolError::Panic(panic_message(payload)),
            },
            () = self.cancellation.cancelled() => ToolError::Cancelled,
            () = deadline => ToolError::Timeout,
        };
        Measured {
            elapsed: start.elapsed(),
            blocks: Err(error),
        }
    }

    pub async fn execute(
        &self,
        order: usize,
        call: ToolUse,
        operation: impl Future<Output = Measured>,
    ) -> ToolExecutionResult {
        // 开始通知可能在等待宿主通道。此时取消，业务函数尚未启动。
        let started = tokio::select! {
            biased;
            () = self.cancellation.cancelled() => false,
            () = self.notify(order, &call, ExecutionPhase::Before(&call.input)) => {
                !self.cancellation.is_cancelled()
            }
        };
        if !started {
            return ToolExecutionResult::failed(order, call, ToolError::NotStarted, &self.limits)
                .await;
        }
        let measured = self.controlled(operation).await;
        let result = match measured.blocks {
            Ok(blocks) => {
                match AssertUnwindSafe(collect(blocks, &self.limits))
                    .catch_unwind()
                    .await
                {
                    Ok(output) => {
                        ToolResultItem::with_outputs(call.id.clone(), output.content, output.failed)
                    }
                    Err(payload) => {
                        let error = ToolError::Conversion(panic_message(payload));
                        failure(&call, error, &self.limits).await
                    }
                }
            }
            Err(error) => failure(&call, error, &self.limits).await,
        };
        let duration_ms = measured.elapsed.into();
        self.notify(
            order,
            &call,
            ExecutionPhase::After(ExecutionEnd {
                duration_ms,
                tool_result: &result,
            }),
        )
        .await;
        ToolExecutionResult {
            order,
            tool_use: call,
            tool_result: result,
            duration_ms: Some(duration_ms),
        }
    }
}
