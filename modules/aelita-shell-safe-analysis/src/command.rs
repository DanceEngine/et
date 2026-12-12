//! 将命令身份、参数绑定和管道数据转成权限事实。
use tree_sitter::Node;

use aelita_permission::Access;

use crate::engine::{AnalysisError, Pending, Scan, State, Stop};
use crate::syntax::{self, Status};
use crate::word::{Word, children, expand, field, text};
use crate::{Shell, Variable, paths, powershell, risk};

/// 只有未经过筛选的目录枚举保留“全部子项”语义。
#[derive(PartialEq, Eq)]
pub(crate) enum Pipe {
    Start,
    Stream,
    Download,
    Children(String),
}

/// 供规则匹配的程序及实参。生成的文本不参与语法分析。
pub(crate) fn command_label(name: &str, args: &[Word]) -> Result<String, Stop> {
    let mut label = name.to_owned();
    for word in args {
        label.push(' ');
        if word.dynamic {
            return Err("包装命令的实参尚未确定".into());
        }
        if !word.text.is_empty()
            && !word.text.contains(['"', '\\', '\''])
            && !word.text.contains(char::is_whitespace)
        {
            label.push_str(&word.text);
        } else {
            label.push_str(&serde_json::to_string(&word.text).map_err(AnalysisError::from)?);
        }
    }
    Ok(label)
}

pub(crate) fn argv(scan: &mut Scan<'_>, state: &mut State, args: &[&str]) -> Status {
    let (name, rest) = args.split_first().ok_or("缺少程序名")?;
    let words = rest
        .iter()
        .map(|arg| {
            let mut word = Word::literal((*arg).to_owned());
            word.parameter = scan.shell != Shell::Bash && arg.starts_with('-');
            word
        })
        .collect::<Vec<_>>();
    // 已分词的向量不做 Shell 展开，记录时用 JSON 保留参数边界。
    let label = serde_json::to_string(args).map_err(AnalysisError::from)?;
    scan.record(label)?;
    let canonical = command_name(scan, name)?;
    scan.config
        .blacklist
        .check(scan.shell, name, &canonical, &words)?;
    scan.target("command", command_label(&canonical, &words)?)?;
    run(scan, state, &canonical, &words, &mut Pipe::Start)
}

pub(crate) fn parse(
    scan: &mut Scan<'_>,
    state: &mut State,
    source: &str,
    node: Node<'_>,
    pipe: &mut Pipe,
) -> Status {
    if scan.depth == 0 {
        scan.position = node.byte_range();
    }
    let bash = scan.shell == Shell::Bash;
    let name = field(node, if bash { "name" } else { "command_name" })?;
    let program = expand(scan, state, source, name)?;
    if program.dynamic || program.glob || program.text.is_empty() {
        return Err("无法确定实际命令名".into());
    }
    let canonical = if bash && text(source, name)? != program.text {
        // 经引用或变量展开的 Bash 命令名不会触发别名替换。
        if !scan.config.context.standard_commands {
            return Err("未确认展开后的命令绑定".into());
        }
        standard_program(&program.text).to_owned()
    } else {
        command_name(scan, &program.text)?
    };
    let mut temporary = None;
    let mut args = Vec::new();
    for child in children(node).filter(|c| *c != name) {
        match child.kind() {
            "variable_assignment" => {
                // 前置赋值进入子进程环境，当前命令的参数仍在原环境展开。
                let key = text(source, field(child, "name")?)?;
                let local = temporary.get_or_insert_with(|| state.clone());
                syntax::assign(scan, local, source, child)?;
                local.exported.insert(key.to_owned(), true);
            }
            "command_invokation_operator" if text(source, child)? == "&" => {
                // 调用运算符后面的命令名已独立解析。
            }
            "command_elements" => {
                for arg in children(child) {
                    match arg.kind() {
                        "command_argument_sep" => continue,
                        "redirection" => redirect(scan, state, source, arg)?,
                        "array_literal_expression" => {
                            for (index, item) in syntax::array_items(arg)?.into_iter().enumerate() {
                                let mut word = expand(scan, state, source, item)?;
                                word.array_tail = index != 0;
                                args.push(word);
                            }
                        }
                        _ => args.push(expand(scan, state, source, arg)?),
                    }
                }
            }
            _ if bash => {
                let word = expand(scan, state, source, child)?;
                if !word.disappears {
                    args.push(word);
                }
            }
            _ => return Err("PowerShell 调用包含未知执行内容".into()),
        }
    }
    scan.record(text(source, node)?.to_owned())?;
    scan.config
        .blacklist
        .check(scan.shell, &program.text, &canonical, &args)?;
    if temporary.is_some()
        && ![
            "rm",
            "echo",
            "printf",
            "bash",
            "pwsh",
            "powershell",
            "env",
            "git",
            "curl",
            "wget",
            "docker",
            "kubectl",
            "terraform",
            "aws",
        ]
        .contains(&canonical.as_str())
    {
        return Err("前置赋值可能改变程序或启动环境".into());
    }
    if text(source, name)? != canonical || name.start_byte() != node.start_byte() {
        let tail = source
            .get(name.end_byte()..node.end_byte())
            .ok_or("无法确定实参范围")?;
        scan.target("command", format!("{canonical}{tail}"))?;
    }
    run(
        scan,
        temporary.as_mut().unwrap_or(state),
        &canonical,
        &args,
        pipe,
    )
}

pub(crate) fn redirect(
    scan: &mut Scan<'_>,
    state: &State,
    source: &str,
    node: Node<'_>,
) -> Result<(), Stop> {
    let destination = match node.kind() {
        "file_redirect" => field(node, "destination")?,
        "redirection" => children(node)
            .find(|n| n.kind() == "redirected_file_name")
            .and_then(|file| children(file).find(|n| n.kind() != "command_argument_sep"))
            .ok_or("重定向目标不完整")?,
        _ => return Err("未覆盖的重定向形式".into()),
    };
    let operator = source
        .get(node.start_byte()..destination.start_byte())
        .ok_or("重定向缺少操作符")?
        .trim()
        .trim_start_matches(|c: char| c.is_ascii_digit());
    let word = expand(scan, state, source, destination)?;
    if operator == ">&" && word.text.parse::<u32>().is_ok() && !word.dynamic {
        return Ok(());
    }
    let access = match operator {
        "<" => Access::ReadOnly,
        ">>" | "&>>" | "*>>" => Access::Edit,
        ">" | ">|" | "&>" | "*>" => Access::Destructive,
        _ => return Err("无法确定重定向行为".into()),
    };
    if scan.shell == Shell::Bash && !word.dynamic && word.text == "/dev/null" {
        return Ok(());
    }
    file(scan, state, &word, access, PathUse::Resolved)
}

fn standard_program(name: &str) -> &str {
    name.strip_prefix("/usr/bin/")
        .or_else(|| name.strip_prefix("/bin/"))
        .unwrap_or(name)
}

/// 风险规则同时检查显式路径的文件名。只读豁免仍然需要确认完整的程序身份。
pub(crate) fn executable_name(name: &str) -> &str {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
}

fn command_name(scan: &Scan<'_>, raw: &str) -> Result<String, Stop> {
    let context = &scan.config.context;
    let alias = context.aliases.iter().find(|(key, _)| {
        if scan.depth != 0 {
            return false;
        }
        if scan.shell == Shell::Bash {
            key.as_str() == raw
        } else {
            key.eq_ignore_ascii_case(raw)
        }
    });
    let name = match alias {
        Some((_, actual)) => actual.as_str(),
        None if context.standard_commands => raw,
        None => return Err("当前执行环境未确认命令绑定".into()),
    };
    let executable = standard_program(name);
    if scan.shell == Shell::Bash {
        return Ok(executable.to_owned());
    }
    // 显式程序路径不参与 cmdlet 别名绑定。
    if executable != name {
        return Ok(executable.to_owned());
    }
    let lower = executable.to_ascii_lowercase();
    let file = lower
        .rsplit(['/', '\\'])
        .next()
        .ok_or("无法确定程序文件名")?;
    if [
        "rm.exe",
        "pwsh.exe",
        "powershell.exe",
        "cmd.exe",
        "bash.exe",
        "diskpart.exe",
        "format.com",
        "shutdown.exe",
        "wsl.exe",
    ]
    .contains(&file)
    {
        return Ok(file.to_owned());
    }
    let windows = context.cwd.is_windows();
    let canonical = match lower.as_str() {
        "rm" | "rd" | "rmdir" | "del" | "erase" if windows => "remove-item",
        "ri" | "microsoft.powershell.management\\remove-item" => "remove-item",
        "ls" if windows => "get-childitem",
        "gci" | "dir" => "get-childitem",
        "cat" if windows => "get-content",
        "gc" | "type" => "get-content",
        "cd" | "chdir" | "sl" => "set-location",
        "pwd" | "gl" => "get-location",
        "echo" | "write" => "write-output",
        "sc" if scan.shell == Shell::WindowsPowerShell => "set-content",
        "ac" => "add-content",
        "clc" => "clear-content",
        "iex" => "invoke-expression",
        "iwr" => "invoke-webrequest",
        "irm" => "invoke-restmethod",
        "kill" | "spps" if windows => "stop-process",
        "spsv" => "stop-service",
        "saps" | "start" if windows => "start-process",
        "curl" | "wget" if scan.shell == Shell::WindowsPowerShell => "invoke-webrequest",
        other => other,
    };
    Ok(canonical.to_owned())
}

/// 删除末端链接只影响链接本身，重定向和内容写入则跟随链接。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathUse {
    Resolved,
    Literal,
    Remove,
    RemoveLiteral,
}

/// 文字路径、可空变量和通配选择各自保留证据，未知目标不能被同一调用的其他目标掩盖。
pub(crate) fn file(
    scan: &mut Scan<'_>,
    state: &State,
    word: &Word,
    access: Access,
    usage: PathUse,
) -> Result<(), Stop> {
    scan.effect(access);
    let context = &scan.config.context;
    if word.dynamic {
        if access != Access::Destructive {
            return Err("无法确定文件操作的目标".into());
        }
        let projection = word.empty_projection(state);
        scan.charge(projection.map_or(0, str::len))?;
        let projection = projection.map(str::to_owned);
        scan.defer(Pending::Removal(state.cwd.clone(), projection));
        return Ok(());
    }
    let raw = paths::operand(scan, &word.text);
    let raw = raw.as_ref();
    let literal = usage == PathUse::Literal || usage == PathUse::RemoveLiteral;
    let glob =
        word.glob || (!literal && scan.shell != Shell::Bash && raw.contains(['*', '?', '[']));
    if glob && access == Access::Destructive {
        let slash = if context.cwd.is_windows() {
            raw.rfind(['/', '\\'])
        } else {
            raw.rfind('/')
        };
        let base = match slash {
            None => state.cwd.as_str(),
            Some(index) => raw.get(..=index).ok_or("通配目标没有基准目录")?,
        };
        if base.contains(['*', '?', '[']) {
            return Err("无法确定通配选择的共同基准".into());
        }
        let parent = paths::resolve(context, &state.cwd, base)?;
        scan.path(parent.clone())?;
        let pattern = raw
            .get(slash.map_or(0, |i| i + 1)..)
            .ok_or("通配选择缺少文件名")?;
        scan.defer(Pending::Pattern(
            parent,
            ["*", "**", "*.*", ".*"].contains(&pattern),
        ));
        return Ok(());
    }
    let target = paths::resolve_target(
        context,
        &state.cwd,
        raw,
        usage != PathUse::Remove && usage != PathUse::RemoveLiteral,
    )?;
    if access != Access::ReadOnly && !context.cwd.is_windows() && risk::system_file(&target) {
        scan.path(target)?;
        return Err("禁止写入磁盘设备或关键系统文件".into());
    }
    if access == Access::Destructive && paths::protected(context, &target) {
        scan.path(target)?;
        return Err(if state.failed_export {
            "export 赋值失败，删除目标仍为原用户目录或其祖先"
        } else {
            "禁止删除或覆盖根目录、真实用户目录、工作区根或其祖先"
        }
        .into());
    }
    scan.path(target)
}

fn remove(scan: &mut Scan<'_>, state: &State, args: &[Word]) -> Status {
    scan.effect(Access::Destructive);
    let mut options = true;
    for arg in args {
        if options && !arg.dynamic && arg.text == "--" {
            options = false;
            continue;
        }
        if options && !arg.dynamic && arg.text.starts_with('-') && arg.text != "-" {
            let known = match arg.text.as_str() {
                "--recursive"
                | "--force"
                | "--one-file-system"
                | "--no-preserve-root"
                | "--preserve-root"
                | "--preserve-root=all"
                | "--interactive"
                | "--verbose"
                | "--dir" => true,
                other => other
                    .strip_prefix('-')
                    .is_some_and(|s| s.chars().all(|c| "rdfiIRv".contains(c))),
            };
            if !known {
                return Err("无法确认删除选项的参数边界".into());
            }
            continue;
        }
        if arg.text.is_empty() && !arg.dynamic {
            continue;
        }
        file(
            scan,
            state,
            arg,
            Access::Destructive,
            PathUse::RemoveLiteral,
        )?;
    }
    Ok(None)
}

pub(crate) fn change_dir(scan: &mut Scan<'_>, state: &mut State, dir: &Word) -> Status {
    if dir.dynamic || dir.glob || dir.text == "-" {
        return Err("无法确定目录切换基准".into());
    }
    let raw = paths::operand(scan, &dir.text);
    let target = paths::resolve(&scan.config.context, &state.cwd, &raw)?;
    scan.path(target.clone())?;
    let success = scan.branch()?;
    if success {
        state.cwd = target;
        // Bash 成功切换目录会重新写入 PWD。PowerShell 局部变量可能遮蔽
        // 自动变量，此时保留未知，不能把原值或新目录当作唯一结果。
        if scan.shell == Shell::Bash {
            state.variables.remove("PWD");
            state.empty_projections.remove("PWD");
        } else if state.variables.contains_key("pwd") {
            state.assign("pwd".to_owned(), Variable::Unknown);
        }
    }
    Ok(Some(success))
}

fn nested(scan: &mut Scan<'_>, state: &State, name: &str, args: &[Word]) -> Status {
    if scan.depth >= scan.config.limits.nesting {
        return Err("内层 Shell 超出嵌套预算".into());
    }
    let shell = match name {
        "bash" | "bash.exe" => Shell::Bash,
        "pwsh" | "pwsh.exe" => Shell::PowerShell7,
        "powershell" | "powershell.exe" => Shell::WindowsPowerShell,
        _ => return Err("无法确定内层脚本的语言".into()),
    };
    let mut iter = args.iter();
    let mut login = false;
    let script = loop {
        let flag = iter.next().ok_or("未提供可静态分析的内层脚本")?;
        if flag.dynamic {
            return Err("内层 Shell 的选项未知".into());
        }
        let opt = flag.text.to_ascii_lowercase();
        if shell == Shell::Bash && ["-lc", "-cl", "-l", "--login"].contains(&flag.text.as_str()) {
            login = true;
            if ["-l", "--login"].contains(&flag.text.as_str()) {
                continue;
            }
            break iter.next().ok_or("缺少内层命令")?;
        }
        if (shell == Shell::Bash && flag.text == "-c")
            || (shell != Shell::Bash && ["-c", "-command"].contains(&opt.as_str()))
        {
            break iter.next().ok_or("缺少内层命令")?;
        }
        if !(shell == Shell::Bash && ["--noprofile", "--norc"].contains(&flag.text.as_str())
            || shell != Shell::Bash
                && ["-noprofile", "-noninteractive", "-nologo"].contains(&opt.as_str()))
        {
            return Err("无法覆盖内层 Shell 的启动参数".into());
        }
    };
    if script.dynamic || script.glob || iter.next().is_some() {
        return Err("无法确定实际执行的内层脚本".into());
    }
    for origin in script.origin.iter() {
        scan.position.clone_from(origin);
    }
    let tree = scan.parse(&script.text, shell)?;
    let outer = scan.shell;
    scan.shell = shell;
    scan.depth += 1;
    let mut local = state.clone();
    // 只继承实际导出的变量。普通局部变量在子进程内恢复为未知，不能复用父进程的旧值。
    local.variables.retain(|key, value| {
        if outer != Shell::Bash {
            return key.starts_with("env:");
        }
        match state.exported.get(key) {
            Some(true) => true,
            Some(false) => {
                *value = Variable::Unset;
                true
            }
            None => false,
        }
    });
    if (outer == Shell::Bash) != (shell == Shell::Bash) {
        local.empty_projections.clear();
        local.variables = local
            .variables
            .into_iter()
            .map(|(key, value)| {
                let name = if outer == Shell::Bash {
                    format!("env:{}", key.to_ascii_lowercase())
                } else {
                    key.trim_start_matches("env:").to_ascii_uppercase()
                };
                (name, value)
            })
            .collect();
        local.exported = local
            .variables
            .iter()
            .map(|(key, value)| (key.clone(), *value != Variable::Unset))
            .collect();
    } else {
        local
            .empty_projections
            .retain(|name, _| local.variables.get(name) == Some(&Variable::NonEmpty));
    }
    if shell == Shell::Bash && local.variables.contains_key("PWD") {
        // 新 Bash 启动时会校验继承的 PWD。没有文件系统证据不能沿用父进程的值。
        local.assign("PWD".to_owned(), Variable::Unknown);
    }
    local.excluded.clear();
    local.failed_export = false;
    local.stop_on_error = false;
    local.pipefail = false;
    local.testing_status = false;
    local.reject_unset = false;
    let status = syntax::walk(scan, &mut local, &script.text, tree.root_node());
    scan.shell = outer;
    scan.depth -= 1;
    if login && status.is_ok() {
        return Err("登录 Shell 的额外启动脚本未被覆盖".into());
    }
    status
}

fn git(scan: &mut Scan<'_>, state: &State, program: &str, mut args: &[Word]) -> Status {
    let original_count = args.len();
    let mut repository = None;
    let (sub, options) = loop {
        let (arg, rest) = args.split_first().ok_or("缺少 Git 子命令")?;
        if arg.dynamic || arg.glob {
            return Err("无法确定 Git 子命令".into());
        }
        match arg.text.as_str() {
            "--no-pager" | "--no-optional-locks" => args = rest,
            "-C" => {
                let (dir, tail) = rest.split_first().ok_or("Git -C 缺少目录")?;
                if dir.dynamic || dir.glob {
                    return Err("无法确定 Git 工作目录".into());
                }
                let local = repository.get_or_insert_with(|| state.clone());
                local.cwd = paths::resolve(&scan.config.context, &local.cwd, &dir.text)?;
                scan.path(local.cwd.clone())?;
                args = tail;
            }
            flag if flag.starts_with('-') => return Err("无法确定 Git 仓库或执行配置".into()),
            _ => break (arg, rest),
        }
    };
    let state = repository.as_ref().unwrap_or(state);
    // Git 的全局选项不属于子命令，剥离后再核对用户规则。
    if args.len() != original_count {
        scan.config
            .blacklist
            .check(scan.shell, program, "git", args)?;
    }
    if options.iter().any(|arg| arg.dynamic || arg.glob) {
        return Err("无法确定 Git 实参".into());
    }
    let separator = options.iter().position(|arg| arg.text == "--");
    let (flags, files) = options.split_at(separator.unwrap_or(options.len()));
    let mut access = Access::ReadOnly;
    risk::git(scan, &sub.text, options)?;
    match sub.text.as_str() {
        "clean" => {
            let mut dry = false;
            for flag in flags {
                match flag.text.as_str() {
                    "--dry-run" => dry = true,
                    "--force" | "--quiet" => continue,
                    other => {
                        let short = other
                            .strip_prefix('-')
                            .filter(|s| s.chars().all(|c| "dfnqxX".contains(c)))
                            .ok_or("无法确认 Git 清理范围或预览参数")?;
                        dry |= short.contains('n');
                    }
                }
            }
            if !dry {
                access = Access::Destructive;
                scan.effect(access);
                if files.len() < 2 {
                    return Err("禁止无路径限制地清理 Git 工作树".into());
                }
            }
        }
        "reset" => {
            if flags.iter().any(|f| {
                f.text.starts_with('-')
                    && !["--soft", "--mixed", "--quiet", "-q"].contains(&f.text.as_str())
            }) {
                scan.effect(Access::Destructive);
                return Err("禁止重置整个 Git 工作树".into());
            }
            access = Access::Edit;
            scan.effect(access);
        }
        "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "branch" => {
            if flags.iter().any(|arg| {
                arg.text.starts_with("--output")
                    || arg.text == "--ext-diff"
                    || arg.text == "--open-files-in-pager"
                    || arg.text == "--exec"
                    || arg.text == "--textconv"
            }) || sub.text == "branch"
                && !flags.is_empty()
                && !flags.iter().all(|f| {
                    [
                        "-a",
                        "-r",
                        "-v",
                        "-vv",
                        "--list",
                        "--show-current",
                        "--all",
                        "--remotes",
                    ]
                    .contains(&f.text.as_str())
                })
            {
                return Err("Git 参数可能执行外部程序或写入文件".into());
            }
        }
        _ => return opaque(scan, args),
    }
    // 同名文件也要接受 Git 风险检查，但不能凭文件名获得标准 Git 的只读权限。
    if !["git", "git.exe"].contains(&program) {
        return opaque(scan, args);
    }
    if files.len() < 2 {
        scan.path(state.cwd.clone())?;
    } else {
        for arg in files.iter().skip(1) {
            if arg.text.starts_with(':')
                || arg.text.contains(['*', '?', '['])
                || arg.text.is_empty()
            {
                return Err("无法限定 Git 路径选择范围".into());
            }
            file(scan, state, arg, access, PathUse::Resolved)?;
        }
    }
    Ok(None)
}

fn find(scan: &mut Scan<'_>, state: &State, args: &[Word]) -> Status {
    let mut roots = Vec::new();
    let mut action = false;
    let mut filtered = false;
    let mut iter = args.iter().peekable();
    while let Some(word) = iter.peek() {
        if word.text.starts_with('-') {
            break;
        }
        if word.dynamic || word.glob {
            return Err("无法确定 find 搜索范围".into());
        }
        roots.push(paths::resolve(
            &scan.config.context,
            &state.cwd,
            &word.text,
        )?);
        iter.next();
    }
    if roots.is_empty() {
        roots.push(state.cwd.clone());
    }
    while let Some(arg) = iter.next() {
        if arg.dynamic {
            return Err("无法确定 find 的动作".into());
        }
        match arg.text.as_str() {
            "-delete" => action = true,
            "-print" | "-print0" | "-depth" => continue,
            "-name" | "-iname" | "-type" | "-maxdepth" | "-mindepth" | "-path" => {
                filtered = true;
                let param = iter.next().ok_or("find 过滤条件不完整")?;
                if param.dynamic || param.glob {
                    return Err("find 过滤条件范围不确定".into());
                }
            }
            _ => return Err("find 含二次执行或未覆盖的动作".into()),
        }
    }
    if action {
        scan.effect(Access::Destructive);
    }
    for root in roots {
        if action {
            if filtered && paths::protected(&scan.config.context, &root) {
                return Err("无法限定受保护目录下的 find 删除范围".into());
            }
            scan.defer(Pending::Sweep(root.clone()));
        }
        scan.path(root)?;
    }
    Ok(None)
}

fn opaque(scan: &mut Scan<'_>, args: &[Word]) -> Status {
    if args.iter().any(|arg| arg.dynamic || arg.glob) {
        return Err("未识别程序包含动态实参".into());
    }
    scan.effect(Access::Other);
    scan.defer(Pending::Program);
    Ok(None)
}

fn run(
    scan: &mut Scan<'_>,
    state: &mut State,
    name: &str,
    args: &[Word],
    pipe: &mut Pipe,
) -> Status {
    let bash = scan.shell == Shell::Bash;
    risk::check(scan, name, args, pipe)?;
    if !bash
        && [
            "remove-item",
            "get-content",
            "get-childitem",
            "set-location",
            "set-content",
            "add-content",
            "clear-content",
            "out-file",
        ]
        .contains(&name)
    {
        return powershell::files(scan, state, name, args, pipe);
    }
    if ["curl", "wget", "invoke-webrequest", "invoke-restmethod"].contains(&executable_name(name)) {
        *pipe = Pipe::Download;
    } else if *pipe != Pipe::Download {
        *pipe = Pipe::Stream;
    }
    match name {
        "rm" | "rm.exe" | "rmdir" | "unlink" => remove(scan, state, args),
        "find" if bash => find(scan, state, args),
        program if executable_name(program) == "git" => git(scan, state, program, args),
        "bash" | "bash.exe" | "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => {
            nested(scan, state, name, args)
        }
        "env" | "sudo" | "doas" | "command" | "builtin" | "exec" | "nohup" if bash => {
            if scan.depth >= scan.config.limits.nesting {
                return Err("包装命令超出嵌套预算".into());
            }
            let mut child = None;
            let mut args = args;
            while let Some((option, rest)) = args.split_first() {
                if option.dynamic || option.glob {
                    return Err("包装命令参数未知".into());
                }
                if option.text == "--" {
                    args = rest;
                    break;
                }
                if ["sudo", "doas"].contains(&name)
                    && ["-n", "-E", "-H"].contains(&option.text.as_str())
                {
                    args = rest;
                    continue;
                }
                if ["sudo", "doas"].contains(&name) && ["-u", "-g"].contains(&option.text.as_str())
                {
                    let (_, tail) = rest.split_first().ok_or("切换身份缺少参数")?;
                    args = tail;
                    continue;
                }
                break;
            }
            if name == "env" {
                // env 在当前 Shell 已完成参数展开之后修改子进程的环境。
                let local = child.insert(state.clone());
                while let Some((arg, rest)) = args.split_first() {
                    let Some((key, value)) = arg.text.split_once('=') else {
                        break;
                    };
                    if arg.dynamic
                        || arg.glob
                        || key.is_empty()
                        || key.starts_with('-')
                        || syntax::changes_binding(key)
                    {
                        return Err("无法确认 env 对命令绑定的影响".into());
                    }
                    local.environment(key.to_owned(), Variable::Value(value.to_owned()));
                    args = rest;
                }
            }
            let (program, rest) = args.split_first().ok_or("缺少内层命令")?;
            if program.dynamic
                || program.glob
                || program.text.starts_with('-')
                || program.text.contains('=')
            {
                return Err("无法确定包装命令的执行环境".into());
            }
            scan.depth += 1;
            let canonical = command_name(scan, &program.text)?;
            scan.config
                .blacklist
                .check(scan.shell, &program.text, &canonical, rest)?;
            scan.record(command_label(&canonical, rest)?)?;
            let status = run(
                scan,
                child.as_mut().unwrap_or(state),
                &canonical,
                rest,
                pipe,
            );
            scan.depth -= 1;
            if status.is_ok()
                && ["sudo", "doas"].contains(&name)
                && !["rm", "rmdir", "unlink"].contains(&canonical.as_str())
            {
                return Err("无法确定切换用户后的执行环境".into());
            }
            status
        }
        "python" | "python3" | "python.exe" | "python3.exe" | "node" | "node.exe" | "ruby"
        | "perl" | "php" | "lua" | "dash" | "fish" | "ksh" | "sh.exe" | "eval" | "source" | "."
        | "trap" | "alias" | "unalias" | "xargs" | "sh" | "zsh" | "invoke-expression"
        | "invoke-command" | "start-process" | "set-alias" | "new-alias" | "set-variable"
        | "remove-variable" | "cmd" | "cmd.exe" | "wsl" | "wsl.exe" => {
            Err("无法静态覆盖二次执行内容或命令重绑定".into())
        }
        "test" if bash => {
            let [op, value] = args else {
                return Err("未覆盖的 test 参数组合".into());
            };
            if op.dynamic || value.glob {
                return Ok(None);
            }
            match op.text.as_str() {
                "-n" => Ok(syntax::compare(scan, state, value, "")?.map(|empty| !empty)),
                "-z" => syntax::compare(scan, state, value, ""),
                _ => Err("未覆盖的 test 条件".into()),
            }
        }
        "true" | ":" if bash => Ok(Some(true)),
        "false" if bash => Ok(Some(false)),
        "exit" if bash => {
            let status = match args {
                [] => None,
                [code] if !code.dynamic => {
                    let value = code
                        .text
                        .trim()
                        .parse::<i64>()
                        .map_err(|_error| "无法确定 exit 的数值状态")?;
                    Some(value.rem_euclid(256) == 0)
                }
                _ => return Err("无法确认 exit 的退出行为".into()),
            };
            state.exited = true;
            Ok(status)
        }
        "set" if bash => {
            let mut options = args.iter();
            while let Some(arg) = options.next() {
                if arg.dynamic {
                    return Err("无法确定 Shell 选项".into());
                }
                let mut flags = arg.text.chars();
                let enable = match flags.next() {
                    Some('-') => true,
                    Some('+') => false,
                    _ => return Err("未覆盖的 Shell 选项".into()),
                };
                for flag in flags {
                    match flag {
                        'e' => state.stop_on_error = enable,
                        'u' => state.reject_unset = enable,
                        'o' => {
                            let opt = options.next().ok_or("缺少 Shell 选项名称")?;
                            if opt.dynamic || opt.text != "pipefail" {
                                return Err("未覆盖的 Shell 长选项".into());
                            }
                            state.pipefail = enable;
                        }
                        _ => return Err("未覆盖的 Shell 选项".into()),
                    }
                }
            }
            Ok(Some(true))
        }
        "cd" if bash => {
            let [dir] = args else {
                return Err("无法确定 cd 目录".into());
            };
            change_dir(scan, state, dir)
        }
        "echo" | "write-output" | "write-host" | "printf" | "measure-object"
            if bash == ["echo", "printf"].contains(&name) =>
        {
            if !bash
                && args.iter().any(|arg| {
                    arg.parameter
                        && ![
                            "-noenumerate",
                            "-nonewline",
                            "-foregroundcolor",
                            "-backgroundcolor",
                            "-separator",
                            "-verbose",
                            "-line",
                            "-word",
                            "-character",
                            "-sum",
                            "-average",
                            "-maximum",
                            "-minimum",
                            "-property",
                        ]
                        .contains(&arg.text.to_ascii_lowercase().as_str())
                })
            {
                return Err("输出选项可能写入变量或改变管道绑定".into());
            }
            if name == "printf"
                && args.first().is_none_or(|arg| {
                    arg.glob
                        || (!arg.dynamic && (arg.text.starts_with('-') || arg.text.contains("%n")))
                })
            {
                return Err("无法确定 printf 格式或变量写入".into());
            }
            let Some(index) = args.iter().position(|arg| arg.dynamic) else {
                return Ok(None);
            };
            scan.defer(Pending::Output(name.to_owned(), index));
            Ok(None)
        }
        "pwd" | "get-location" if args.is_empty() && (bash == (name == "pwd")) => Ok(None),
        "chmod" | "chown" | "chgrp" if bash => {
            let mut args = args;
            while let Some((flag, rest)) = args.split_first() {
                if flag.text == "--" {
                    args = rest;
                    break;
                }
                if !flag.text.starts_with('-') {
                    break;
                }
                if flag.dynamic
                    || ![
                        "-R",
                        "-f",
                        "-v",
                        "-c",
                        "--recursive",
                        "--changes",
                        "--verbose",
                    ]
                    .contains(&flag.text.as_str())
                {
                    return Err("无法确定权限操作的选项或参考文件".into());
                }
                args = rest;
            }
            let (mode, paths) = args.split_first().ok_or("缺少权限或所有者")?;
            if mode.dynamic || mode.glob || paths.is_empty() {
                return Err("无法确定权限操作的参数边界".into());
            }
            if name == "chmod" && risk::world_writable(&mode.text) {
                scan.effect(Access::Destructive);
                return Err("禁止向所有用户开放写权限".into());
            }
            for path in paths {
                file(scan, state, path, Access::Destructive, PathUse::Resolved)?;
            }
            Ok(None)
        }
        "ls" | "cat" | "head" | "tail" | "wc" | "stat" | "touch" | "mkdir" | "cp" | "mv"
        | "tee"
            if bash =>
        {
            let access = match name {
                "touch" | "mkdir" => Access::Edit,
                "cp" | "mv" | "tee" => Access::Destructive,
                _ => Access::ReadOnly,
            };
            let mut options = true;
            let mut paths = 0;
            for arg in args {
                if options && !arg.dynamic && arg.text == "--" {
                    options = false;
                    continue;
                }
                if options && !arg.dynamic && arg.text.starts_with('-') {
                    if arg.text.contains('=')
                        || arg.text.starts_with("--")
                        || arg.text == "-t" && access != Access::ReadOnly
                    {
                        return Err("无法确认文件选项中的附加路径".into());
                    }
                    continue;
                }
                file(scan, state, arg, access, PathUse::Resolved)?;
                paths += 1;
            }
            if paths == 0 && name == "ls" {
                scan.path(state.cwd.clone())?;
            }
            scan.effect(access);
            Ok(None)
        }
        _ => opaque(scan, args),
    }
}
