//! 分层裁决。只对未决调用启用下一种判定方法，所有路径共享操作事实与预算。
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{ControlFlow, Range};
use std::sync::Arc;

use aelita_permission::{Access, MatchTarget, ToolAnalysis};
use thiserror::Error;
use tree_sitter::{LanguageError, Parser, Tree};

use crate::{Shell, ShellAnalyzer, ShellContext, Variable, command, paths, syntax, word};

pub(crate) enum Invocation<'a> {
    Script(&'a str),
    Argv(Vec<&'a str>),
}

#[derive(Debug, Error)]
pub(crate) enum AnalysisError {
    #[error("无法加载 Shell 语法")]
    Language(#[from] LanguageError),
    #[error("解析器未返回语法树")]
    Parser,
    #[error("语法节点与原文的 UTF-8 区间不一致")]
    Source,
    #[error("无法编码命令实参")]
    Arguments(#[from] serde_json::Error),
}

/// 仅在存在多种可达结果时才创建分支。控制流和技术故障分开处理。
#[derive(Debug, Error)]
pub(crate) enum Stop {
    #[error("{0}")]
    Deny(Cow<'static, str>),
    #[error("分支条件需要分别求值")]
    Branch,
    #[error("需要展开有限列表")]
    Loop,
    #[error(transparent)]
    Failure(#[from] AnalysisError),
}

impl From<&'static str> for Stop {
    fn from(reason: &'static str) -> Self {
        Self::Deny(Cow::Borrowed(reason))
    }
}

/// 脚本状态只含本次变化，未覆盖的变量继续查启动配置。
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct State {
    pub cwd: String,
    pub variables: BTreeMap<String, Variable>,
    /// 动态赋值中，未知片段都取空时仍会留下的固定部分。只在当前路径和作用域内有效。
    pub empty_projections: BTreeMap<String, String>,
    /// true 继承当前值，false 表示 unset 后建立的局部变量不会进入新进程。
    pub exported: BTreeMap<String, bool>,
    /// 同一条可达路径上已排除的等值条件。变量被改写时一并清除。
    pub excluded: BTreeMap<String, BTreeSet<String>>,
    pub reject_unset: bool,
    pub stop_on_error: bool,
    pub pipefail: bool,
    pub testing_status: bool,
    pub failed_export: bool,
    pub exited: bool,
}

impl State {
    pub fn initial(context: &ShellContext) -> Self {
        Self {
            cwd: context.cwd.as_str().to_owned(),
            variables: BTreeMap::new(),
            empty_projections: BTreeMap::new(),
            exported: BTreeMap::new(),
            excluded: BTreeMap::new(),
            reject_unset: context.reject_unset,
            stop_on_error: context.stop_on_error,
            pipefail: context.pipefail,
            testing_status: false,
            failed_export: false,
            exited: false,
        }
    }

    pub fn assign(&mut self, name: String, value: Variable) {
        self.excluded.remove(&name);
        self.empty_projections.remove(&name);
        self.variables.insert(name, value);
    }

    pub fn environment(&mut self, name: String, value: Variable) {
        self.exported.insert(name.clone(), value != Variable::Unset);
        self.assign(name, value);
    }
}

pub(crate) enum Pending {
    /// 命令身份与首个未知参数的位置，用于判断未知值能否改变命令行为。
    Output(String, usize),
    /// 对象管道或 find 的作用范围已收敛到整棵目录树。
    Sweep(String),
    /// 未经实际枚举的通配选择，保留整目录匹配和带筛选条件的差别。
    Pattern(String, bool),
    /// 反向代入空值后得到的可达目标。None 表示还缺少足以证明可达的约束。
    Removal(String, Option<String>),
    /// 权限只能对本次固定程序和参数做出确认。
    Program,
}

pub(crate) struct Scan<'a> {
    pub config: &'a ShellAnalyzer,
    pub facts: ToolAnalysis<'a>,
    pub pending: Vec<(Range<usize>, Pending)>,
    unresolved: Option<Range<usize>>,
    needs_user: bool,
    pub position: Range<usize>,
    pub finite: bool,
    pub depth: usize,
    pub shell: Shell,
    remaining_nodes: usize,
    remaining_iterations: usize,
    remaining_bytes: usize,
    remaining_text: usize,
    choices: Vec<bool>,
    cursor: usize,
    commands: usize,
}

pub(crate) fn blocked<'a>(reason: &str) -> ToolAnalysis<'a> {
    let mut result = ToolAnalysis::new(Access::Other);
    result.hard_deny = Some(Arc::from(reason));
    result.offers = Some(Vec::new());
    result
}

impl Scan<'_> {
    pub fn iteration(&mut self) -> Result<(), Stop> {
        self.remaining_iterations = self
            .remaining_iterations
            .checked_sub(1)
            .ok_or("循环展开超出分析预算")?;
        Ok(())
    }

    /// 同一变量可在一个参数内重复很多次，在分配拼接结果前检查总量。
    pub fn check_word_size(&self, bytes: usize) -> Result<(), Stop> {
        if bytes > self.remaining_bytes {
            return Err("参数展开超出分析预算".into());
        }
        Ok(())
    }

    pub fn charge(&mut self, bytes: usize) -> Result<(), Stop> {
        self.check_word_size(bytes)?;
        self.remaining_bytes -= bytes;
        Ok(())
    }

    pub fn branch(&mut self) -> Result<bool, Stop> {
        let next = self.choices.get(self.cursor).copied().ok_or(Stop::Branch)?;
        self.cursor += 1;
        Ok(next)
    }

    pub fn target(&mut self, kind: &'static str, value: String) -> Result<(), Stop> {
        self.charge(value.len())?;
        if !self
            .facts
            .targets
            .iter()
            .any(|t| t.kind == kind && t.value == value)
        {
            self.facts.targets.push(MatchTarget {
                kind,
                value: Cow::Owned(value),
            });
        }
        Ok(())
    }

    pub fn effect(&mut self, access: Access) {
        self.facts.access = match (self.facts.access, access) {
            (Access::Destructive, _) | (_, Access::Destructive) => Access::Destructive,
            (Access::Other, _) | (_, Access::Other) => Access::Other,
            (Access::Edit, _) | (_, Access::Edit) => Access::Edit,
            (Access::ReadOnly, Access::ReadOnly) => Access::ReadOnly,
        };
    }

    pub fn record(&mut self, command: String) -> Result<(), Stop> {
        self.commands += 1;
        self.target("command", command)
    }

    pub fn path(&mut self, path: String) -> Result<(), Stop> {
        let kind = if paths::native(&self.config.context) {
            "path"
        } else {
            "shell-path"
        };
        self.target(kind, path)
    }

    pub fn defer(&mut self, problem: Pending) {
        self.pending.push((self.position.clone(), problem));
    }

    fn deny(&mut self, reason: &str) {
        let range = &self.position;
        let location = if range.is_empty() {
            "参数向量".to_owned()
        } else {
            format!("命令字节 {}..{}", range.start, range.end)
        };
        self.facts.hard_deny = Some(Arc::from(format!("{location}，{reason}")));
        if self.facts.access == Access::ReadOnly {
            self.facts.access = Access::Other;
        }
        self.facts.human_only = None;
    }

    /// 主脚本的分支共用语法树。迭代检查深度和未覆盖的执行边界。
    pub fn parse(&mut self, source: &str, shell: Shell) -> Result<Tree, Stop> {
        self.remaining_text = self
            .remaining_text
            .checked_sub(source.len())
            .ok_or("脚本长度超出分析预算")?;
        let language = match shell {
            Shell::Bash => tree_sitter_bash::LANGUAGE,
            Shell::WindowsPowerShell | Shell::PowerShell7 => tree_sitter_powershell::LANGUAGE,
        };
        let mut parser = Parser::new();
        parser
            .set_language(&language.into())
            .map_err(AnalysisError::from)?;
        let tree = parser.parse(source, None).ok_or(AnalysisError::Parser)?;
        let root = tree.root_node();
        if root.has_error() || root.end_byte() != source.len() {
            return Err("语法不完整，无法覆盖所有可执行内容".into());
        }
        let mut cursor = tree.walk();
        loop {
            self.remaining_nodes = self
                .remaining_nodes
                .checked_sub(1)
                .ok_or("语法节点超出分析预算")?;
            if cursor.depth() as usize > self.config.limits.syntax_depth {
                return Err("语法嵌套超出分析预算".into());
            }
            if shell != Shell::Bash && cursor.node().kind() == "comment" {
                let comment = word::text(source, cursor.node())?;
                if comment
                    .get(..9)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("#requires"))
                {
                    return Err("PowerShell 启动指令可能加载额外模块".into());
                }
            }
            if cursor.node().kind() == "&"
                && cursor
                    .node()
                    .parent()
                    .is_some_and(|n| n.kind() != "command_invokation_operator")
            {
                return Err("后台执行的作用域与顺序无法确定".into());
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    drop(cursor);
                    return Ok(tree);
                }
            }
        }
    }
}

/// A 只接受身份固定的完整命令。额外空白、引号或子命令交给语法树处理。
fn exact<'a>(context: &ShellContext, input: &Invocation<'a>) -> ControlFlow<ToolAnalysis<'a>> {
    if !context.standard_commands || !context.aliases.is_empty() {
        return ControlFlow::Continue(());
    }
    let text = match input {
        Invocation::Script(text) => *text,
        Invocation::Argv(args) => match args.as_slice() {
            ["pwd"] if context.shell == Shell::Bash => "pwd",
            ["Get-Location"] if context.shell != Shell::Bash => "Get-Location",
            ["rm", "-rf", "/"] if context.shell == Shell::Bash => "rm -rf /",
            _ => return ControlFlow::Continue(()),
        },
    };
    let access = match (context.shell, text) {
        (Shell::Bash, "pwd") | (Shell::PowerShell7 | Shell::WindowsPowerShell, "Get-Location") => {
            Access::ReadOnly
        }
        (Shell::Bash, "rm -rf /" | "rm -rf -- /" | "rm -fr /") => Access::Destructive,
        _ => return ControlFlow::Continue(()),
    };
    let mut facts = ToolAnalysis::new(access);
    facts.targets.push(MatchTarget {
        kind: "command",
        value: Cow::Borrowed(text),
    });
    if access == Access::Destructive {
        if context.cwd.is_windows() {
            return ControlFlow::Continue(());
        }
        facts.targets.push(MatchTarget {
            kind: if paths::native(context) {
                "path"
            } else {
                "shell-path"
            },
            value: Cow::Borrowed("/"),
        });
        facts.hard_deny = Some(Arc::from("禁止递归删除文件系统根目录 /"));
        facts.offers = Some(Vec::new());
    }
    ControlFlow::Break(facts)
}

/// C 按数据用途裁决。整目录操作只需核对生产者的范围，展示命令无需知道输出内容。
fn constrain(scan: &mut Scan<'_>) -> ControlFlow<()> {
    let mut remaining = Vec::new();
    while let Some((position, question)) = scan.pending.pop() {
        match question {
            Pending::Output(name, index) => {
                let data_only = match name.as_str() {
                    "printf" => index > 0,
                    "echo" | "write-output" | "write-host" | "measure-object" => true,
                    _ => false,
                };
                if !data_only {
                    scan.position = position;
                    scan.deny("未知参数会改变命令格式或写入目标");
                    return ControlFlow::Break(());
                }
            }
            Pending::Sweep(parent) => {
                if paths::protected(&scan.config.context, &parent) {
                    scan.position = position;
                    scan.deny("禁止批量删除受保护目录下的全部子项");
                    return ControlFlow::Break(());
                }
            }
            Pending::Pattern(parent, all) => {
                if all && paths::protected(&scan.config.context, &parent) {
                    scan.position = position;
                    scan.deny("禁止批量删除或覆盖受保护目录下的子项");
                    return ControlFlow::Break(());
                }
                scan.unresolved = Some(position);
            }
            Pending::Removal(..) => remaining.push((position, question)),
            Pending::Program => scan.needs_user = true,
        }
    }
    scan.pending = remaining;
    ControlFlow::Continue(())
}

/// D 从破坏性操作逆推。只有展开处允许取空且在同一可达分支指向受保护树，才报告空值风险。
fn trace_removals(scan: &mut Scan<'_>) -> ControlFlow<()> {
    while let Some((position, question)) = scan.pending.pop() {
        let Pending::Removal(cwd, Some(empty)) = question else {
            scan.unresolved = Some(position);
            continue;
        };
        let context = &scan.config.context;
        let reason = match paths::resolve(context, &cwd, &empty) {
            Ok(target) if !paths::protected(context, &target) => {
                // 排除空值这一条路径后，其余非空值仍需限定范围。
                scan.unresolved = Some(position);
                continue;
            }
            Ok(_) => "变量可为空，删除或覆盖目标会退化到根目录或受保护目录",
            Err(reason) => reason,
        };
        scan.position = position;
        scan.deny(reason);
        return ControlFlow::Break(());
    }
    ControlFlow::Continue(())
}

pub(crate) fn analyze<'a>(
    config: &'a ShellAnalyzer,
    input: Invocation<'a>,
    initial: State,
    remaining: usize,
) -> Result<ToolAnalysis<'a>, AnalysisError> {
    let size = match &input {
        Invocation::Script(text) => text.len(),
        Invocation::Argv(args) => args.iter().map(|arg| arg.len()).sum(),
    };
    if size > remaining {
        return Ok(blocked("输入长度超出分析预算"));
    }
    // 自定义规则要检查解析后的命令身份，精确只读捷径不能跳过它们。
    if !config.blacklist.is_empty() {
        return general(config, input, initial, remaining);
    }
    let ControlFlow::Break(facts) = exact(&config.context, &input) else {
        return general(config, input, initial, remaining);
    };
    Ok(facts)
}

fn general<'a>(
    config: &'a ShellAnalyzer,
    input: Invocation<'_>,
    initial: State,
    remaining_text: usize,
) -> Result<ToolAnalysis<'a>, AnalysisError> {
    let mut scan = Scan {
        config,
        shell: config.context.shell,
        facts: ToolAnalysis::new(Access::ReadOnly),
        pending: Vec::new(),
        unresolved: None,
        needs_user: false,
        position: 0..0,
        depth: 0,
        finite: false,
        remaining_nodes: config.limits.nodes,
        remaining_iterations: config.limits.branches,
        remaining_bytes: config.limits.expanded_bytes,
        remaining_text,
        choices: Vec::new(),
        cursor: 0,
        commands: 0,
    };
    let tree = match &input {
        Invocation::Script(text) => match scan.parse(text, scan.shell) {
            Ok(tree) => Some(tree),
            Err(Stop::Failure(error)) => return Err(error),
            Err(Stop::Deny(reason)) => return Ok(blocked(&reason)),
            Err(Stop::Branch | Stop::Loop) => return Err(AnalysisError::Parser),
        },
        Invocation::Argv(_) => None,
    };
    let mut alternatives = Vec::new();
    let mut remaining = config.limits.branches;
    loop {
        // B 按执行顺序推演。E 只在遇到未知分支或有限循环后重放，保留同一路径的全部关联。
        let mut state = initial.clone();
        scan.cursor = 0;
        scan.shell = config.context.shell;
        scan.depth = 0;
        let result = match (&input, &tree) {
            (Invocation::Script(text), Some(tree)) => {
                syntax::walk(&mut scan, &mut state, text, tree.root_node())
            }
            (Invocation::Argv(args), None) => command::argv(&mut scan, &mut state, args),
            (Invocation::Script(_), None) | (Invocation::Argv(_), Some(_)) => {
                return Err(AnalysisError::Parser);
            }
        };
        match result {
            Err(Stop::Failure(error)) => return Err(error),
            Err(Stop::Deny(reason)) => {
                scan.deny(&reason);
                break;
            }
            Ok(_) | Err(Stop::Branch | Stop::Loop)
                if !scan.pending.is_empty() && constrain(&mut scan).is_break() =>
            {
                break;
            }
            Ok(_) | Err(Stop::Branch | Stop::Loop)
                if !scan.pending.is_empty() && trace_removals(&mut scan).is_break() =>
            {
                break;
            }
            Err(Stop::Branch) => {
                if remaining == 0 {
                    scan.deny("可达分支超出分析预算");
                    break;
                }
                remaining -= 1;
                scan.finite = true;
                let mut other = scan.choices.clone();
                other.push(false);
                alternatives.push(other);
                scan.choices.push(true);
            }
            Err(Stop::Loop) => scan.finite = true,
            Ok(_) => {
                let Some(next) = alternatives.pop() else {
                    break;
                };
                scan.choices = next;
            }
        }
    }
    // E 的全部分支都走完后才允许请求人工判断。已知危险不会被后续结果覆盖。
    if scan.facts.hard_deny.is_none() {
        match scan.unresolved {
            Some(ref position) => {
                scan.position.clone_from(position);
                scan.deny("无法限定动态删除或覆盖目标的范围");
            }
            None if scan.needs_user => {
                scan.facts.human_only = Some(Arc::from("请确认该本地程序与本次固定参数的用途"));
            }
            None => {
                // 各策略已覆盖完整调用，交由权限内核裁决。
            }
        }
    }
    if scan.commands != 1
        || scan.facts.access == Access::Destructive
        || scan.facts.hard_deny.is_some()
        || scan.facts.human_only.is_some()
    {
        scan.facts.offers = Some(Vec::new());
    }
    Ok(scan.facts)
}
