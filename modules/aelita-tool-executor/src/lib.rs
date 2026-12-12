//! 每批接收上层已决定执行的工具调用，完成顺序与交付顺序互相独立。
//!
//! 用 [ToolBinding] 绑定契约和业务函数，通过 [ToolSet::build] 装配一批可复用的实现。
//! 上层每收到一个完整调用就执行 [ToolExecutor::add]。调度任务即时推进，
//! 全部提交后用 [ToolExecutor::wait_all] 一次取回按调用方序号排列的记录。
#![forbid(unsafe_code)]

mod binding;
mod executor;
mod output;
mod run;

pub use binding::{BindingError, ToolBinding, ToolSet};
pub use executor::{AddError, ExecutionConfig, ToolExecutionResult, ToolExecutor, WaitError};
pub use output::OutputLimits;
pub use run::{ExecutionEnd, ExecutionPhase, Invocation, ToolError, ToolExecutionInfo};
