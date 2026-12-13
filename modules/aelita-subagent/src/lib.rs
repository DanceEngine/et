//! 子代理使用独立 Session，委托沿用首信的 PromptId。宿主持有唯一的 SessionManager。
//!
//! # 宿主接入
//!
//! 1. 用 [channel] 创建协调邮箱，把 [Host] 交给现有 SessionFactory。启动 Manager 后，
//!    并发运行 [Driver::run]、宿主请求和各会话的事件消费者。
//! 2. 在根权限移交前调用 [register_analyzers] 和 [Authority::new]。用 [Catalog::insert]
//!    注册启用的 [SubagentDefinition::builtins]，用 [Catalog::add_markdown] 载入用户文件或
//!    宿主已确认可信的项目文件。模型键指向宿主维护的完整请求配置。
//! 3. [Host::register] 返回绑定根会话的 [Parent]。用本轮生效的 LoopConfig.window 调用
//!    [Parent::bind]。宿主可直接使用 [Client]，模型通过 [bind_tools] 取得相同操作。
//! 4. 工厂按登记调用 [Host::prepare]，按返回的模型键选择 SessionConfig，再用
//!    [Preparation::tool_set] 和 [Preparation::assemble] 组合运行资源。将返回的目录同时
//!    用于执行与检索。宿主按顺序调用 [Observer::observe]，事件流结束时调用 [Observer::finish]。
//! 5. 派发回执标识已接手的委托。通过 [Client::wait_agent] 读取答案、失败或需要处理的状态。
//!    完成广播只提供索引，后台工作不会向父会话自动追加输入。
//! 6. 更新类型后用 [Host::replace_catalog] 的返回值重绑工具。根运行中新增的局部授权不会
//!    自动同步。收紧委托权限时先 [Host::revoke]，再用新授权注册。退出时先 [Host::shutdown]，
//!    等驱动交还借用后由宿主关闭 Manager。父子归属与委托结果仅在本进程保留。
//!
//! 完整接入见本 crate 的 tests/support/mod.rs 和 tests/subagent.rs。
#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod assembly;
mod assignment;
mod definition;
mod driver;
mod model;
mod observe;
mod runtime;
mod state;
mod tools;

pub use assembly::Preparation;
pub use definition::{Authority, Catalog, History, Model, Origin, SubagentDefinition};
pub use driver::{Client, Driver, Host, Parent, channel};
pub use model::*;
pub use observe::Observer;
pub use tools::{bind_tools, register_analyzers};
