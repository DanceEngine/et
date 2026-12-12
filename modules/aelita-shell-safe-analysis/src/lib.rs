//! 根据最终工具输入和启动契约，离线判定 Bash 与 PowerShell 的实际操作范围。
//! 将 ShellAnalyzer 按工具来源和规范名注册到权限库。所有推演状态仅属于当前调用。
#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

mod blacklist;
mod command;
mod engine;
mod paths;
mod powershell;
mod risk;
mod syntax;
mod word;

use std::collections::BTreeMap;
use std::sync::Arc;

use aelita_permission::{ToolAnalysis, ToolAnalyzer, ToolPermissionError};
use aelita_tools::ToolDescriptor;
use aelita_types::basic_types::ToolInput;
pub use blacklist::{BlacklistError, CommandBlacklist};
use serde_json::Value;
pub use typed_path::Utf8TypedPathBuf;

use engine::{Invocation, State};

/// PowerShell 版本决定管道链和别名语义。路径方言由工作目录单独确定。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shell {
    Bash,
    WindowsPowerShell,
    PowerShell7,
}

/// 字段使用 JSON Pointer。参数向量包含程序名，每一项已经完成分词。
#[derive(Debug)]
pub enum CommandField {
    Script(String),
    Argv(String),
}

/// 缺少变量记录表示未知，显式区分未设置、已知值（含空串）和非空约束。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Variable {
    Unset,
    Value(String),
    NonEmpty,
    /// 运行期赋值覆盖了原有快照，后续读取不能回退到旧值。
    Unknown,
}

/// 与工具实际启动条件绑定。路径采用执行端语义。映射键和目标均为绝对路径。
pub struct ShellContext {
    pub shell: Shell,
    pub cwd: Utf8TypedPathBuf,
    pub home: String,
    pub workspaces: Vec<String>,
    /// 已确认的链接或挂载点到实际目录的映射。
    pub path_mappings: BTreeMap<String, String>,
    /// Bash 按原名，PowerShell 区分普通变量与 env: 前缀，名称忽略大小写。
    pub variables: BTreeMap<String, Variable>,
    /// 已确认的命令别名覆盖。值为实际程序或 cmdlet 名称。
    pub aliases: BTreeMap<String, String>,
    /// 启动配置确认标准命令未被函数、配置文件或其他提供方替换。
    pub standard_commands: bool,
    pub reject_unset: bool,
    pub stop_on_error: bool,
    /// Bash 启动时是否启用 pipefail，PowerShell 不使用这一选项。
    pub pipefail: bool,
}

/// 外部按单次调用设置限额。内层脚本和分支共用剩余额度。
pub struct Limits {
    pub source_bytes: usize,
    pub nodes: usize,
    /// 单棵语法树中的最大深度，独立于嵌套 Shell 的层数。
    pub syntax_depth: usize,
    pub nesting: usize,
    pub branches: usize,
    pub expanded_bytes: usize,
}

const DEFAULT_SOURCE_BYTES: usize = 64 * 1024;
const DEFAULT_NODES: usize = 4096;
const DEFAULT_SYNTAX_DEPTH: usize = 128;
const DEFAULT_NESTING: usize = 8;
const DEFAULT_BRANCHES: usize = 64;
const DEFAULT_EXPANDED_BYTES: usize = 256 * 1024;

impl Default for Limits {
    fn default() -> Self {
        Self {
            source_bytes: DEFAULT_SOURCE_BYTES,
            nodes: DEFAULT_NODES,
            syntax_depth: DEFAULT_SYNTAX_DEPTH,
            nesting: DEFAULT_NESTING,
            branches: DEFAULT_BRANCHES,
            expanded_bytes: DEFAULT_EXPANDED_BYTES,
        }
    }
}

/// 每种工具按其真实字段契约装配。未配置的覆盖字段不会从模型输入推断。
pub struct ShellAnalyzer {
    /// 装配时从用户配置编译。调用参数无权替换这份黑名单。
    pub blacklist: CommandBlacklist,
    pub command: CommandField,
    pub cwd_field: Option<String>,
    pub env_field: Option<String>,
    pub context: ShellContext,
    pub limits: Limits,
}

impl ToolAnalyzer for ShellAnalyzer {
    fn analyze<'a>(
        &'a self,
        tool: &'a ToolDescriptor,
        input: &'a ToolInput,
    ) -> Result<ToolAnalysis<'a>, ToolPermissionError> {
        let json = input.as_value();
        let invalid = |field: &str| {
            ToolPermissionError::InvalidTarget(tool.spec().name.clone(), Arc::from(field))
        };
        let invocation = match &self.command {
            CommandField::Script(field) => {
                let text = json
                    .pointer(field)
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| invalid(field))?;
                Invocation::Script(text)
            }
            CommandField::Argv(field) => {
                let values = json
                    .pointer(field)
                    .and_then(Value::as_array)
                    .filter(|args| !args.is_empty())
                    .ok_or_else(|| invalid(field))?;
                if values.len() > self.limits.nodes {
                    return Ok(engine::blocked("参数数量超出分析预算"));
                }
                let args = values
                    .iter()
                    .map(|value| value.as_str().ok_or_else(|| invalid(field)))
                    .collect::<Result<Vec<_>, _>>()?;
                if args.first().is_none_or(|name| name.trim().is_empty()) {
                    return Err(invalid(field));
                }
                Invocation::Argv(args)
            }
        };
        let mut state = State::initial(&self.context);
        let mut remaining = self.limits.source_bytes;
        for field in self.cwd_field.iter() {
            let Some(value) = json.pointer(field) else {
                continue;
            };
            let cwd = value
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid(field))?;
            let Some(bytes) = remaining.checked_sub(cwd.len()) else {
                return Ok(engine::blocked("工作目录超出输入预算"));
            };
            remaining = bytes;
            state.cwd = match paths::resolve(&self.context, &state.cwd, cwd) {
                Ok(path) => path,
                Err(reason) => return Ok(engine::blocked(reason)),
            };
        }
        for field in self.env_field.iter() {
            let Some(value) = json.pointer(field) else {
                continue;
            };
            let env = value.as_object().ok_or_else(|| invalid(field))?;
            if env.len() > self.limits.nodes {
                return Ok(engine::blocked("环境变量数量超出分析预算"));
            }
            for (name, value) in env {
                let Some(bytes) =
                    remaining.checked_sub(name.len() + value.as_str().map_or(0, str::len))
                else {
                    return Ok(engine::blocked("环境变量超出输入预算"));
                };
                remaining = bytes;
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err(invalid(field));
                }
                let name = match self.context.shell {
                    Shell::Bash => name.clone(),
                    Shell::WindowsPowerShell | Shell::PowerShell7 => {
                        format!("env:{}", name.to_ascii_lowercase())
                    }
                };
                if syntax::changes_binding(&name) || name == "PWD" {
                    return Ok(engine::blocked("环境覆盖改变了命令解析或启动条件"));
                }
                let variable = match value {
                    Value::Null => Variable::Unset,
                    Value::String(text) => Variable::Value(text.clone()),
                    Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
                        return Err(invalid(field));
                    }
                };
                state.environment(name, variable);
            }
        }
        engine::analyze(self, invocation, state, remaining).map_err(|error| {
            ToolPermissionError::AnalyzerFailed(tool.spec().name.clone(), Box::new(error))
        })
    }
}
