//! 语句执行顺序、短路以及有限分支。始终只访问语法树，不运行输入。
use tree_sitter::Node;

use crate::command::{self, Pipe};
use crate::engine::{Scan, State, Stop};
use crate::word::{Word, children, expand, field, text, variable_name};
use crate::{Shell, Variable};

/// 只有语义能确定退出状态时才能跳过短路右侧。
pub(crate) type Status = Result<Option<bool>, Stop>;

fn sequence<'t>(
    scan: &mut Scan<'_>,
    state: &mut State,
    source: &str,
    nodes: impl Iterator<Item = Node<'t>>,
) -> Status {
    let mut status = Some(true);
    for node in nodes {
        if state.exited {
            break;
        }
        if node.kind() == "empty_statement" {
            continue;
        }
        status = walk(scan, state, source, node)?;
        // Bash 的短路列表可以因左侧失败而结束，不能据此认定整个脚本已退出。
        if state.stop_on_error && !state.testing_status && !state.exited && node.kind() != "list" {
            let success = match status {
                Some(success) => success,
                None => scan.branch()?,
            };
            state.exited = !success;
            status = Some(success);
        }
    }
    Ok(status)
}

/// Bash 在 if 的条件和短路列表左侧检查退出码，内层复合语句也暂时忽略 errexit。
fn tested(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    let outer = state.testing_status;
    state.testing_status = true;
    let status = walk(scan, state, source, node);
    state.testing_status = outer;
    status
}

fn chain(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    let mut units = children(node).filter(|n| n.kind() != "pipeline_chain_tail");
    let mut left = units.next().ok_or("命令链缺少起始语句")?;
    let mut status = if scan.shell == Shell::Bash {
        tested(scan, state, source, left)?
    } else {
        walk(scan, state, source, left)?
    };
    for right in units {
        if scan.shell == Shell::WindowsPowerShell {
            return Err("当前 PowerShell 版本不支持管道链".into());
        }
        let op = source
            .get(left.end_byte()..right.start_byte())
            .ok_or("无效命令链")?
            .trim();
        let expected = match op {
            "&&" => true,
            "||" => false,
            _ => return Err("未识别的命令链操作符".into()),
        };
        let success = match status {
            Some(success) => success,
            None => scan.branch()?,
        };
        status = if !state.exited && success == expected {
            walk(scan, state, source, right)?
        } else {
            Some(success)
        };
        left = right;
    }
    Ok(status)
}

fn pipeline(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    if node.named_child_count() == 1 {
        return walk(
            scan,
            state,
            source,
            node.named_child(0).ok_or("缺少管道命令")?,
        );
    }
    let mut pipe = Pipe::Start;
    let mut status = None;
    let mut pipeline_success = Some(true);
    for unit in children(node) {
        if unit.kind() != "command" {
            return Err("无法确认管道中的动态执行内容".into());
        }
        let mut local = state.clone();
        let current = if scan.shell == Shell::Bash {
            &mut local
        } else {
            &mut *state
        };
        status = command::parse(scan, current, source, unit, &mut pipe)?;
        if scan.shell == Shell::Bash && state.pipefail {
            pipeline_success = match (pipeline_success, status) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
        }
    }
    if scan.shell == Shell::Bash && state.pipefail {
        return Ok(pipeline_success);
    }
    Ok(status)
}

/// 这些变量影响程序查找、启动脚本、选项或拆词，变更后原有的命令绑定失效。
pub(crate) fn changes_binding(name: &str) -> bool {
    // Bash 环境名区分大小写。PowerShell 的普通 $path 与 $env:Path 是两个变量。
    const NAMES: &[&str] = &[
        "PATH",
        "PATHEXT",
        "IFS",
        "BASH_ENV",
        "ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "CDPATH",
        "PSModulePath",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ];
    match name.strip_prefix("env:") {
        Some(env) => NAMES.iter().any(|key| env.eq_ignore_ascii_case(key)),
        None => NAMES.contains(&name),
    }
}

pub(crate) fn assign(
    scan: &mut Scan<'_>,
    state: &mut State,
    source: &str,
    node: Node<'_>,
) -> Status {
    let bash = scan.shell == Shell::Bash;
    let name = if bash {
        field(node, "name")?
    } else {
        node.named_child(0).ok_or("赋值缺少变量名")?
    };
    let key = variable_name(scan.shell, text(source, name)?);
    if key.is_empty()
        || !key
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '_' || (!bash && ch == ':'))
    {
        return Err("无法确定赋值目标".into());
    }
    let value = node.child_by_field_name("value");
    let end = value.map_or(node.end_byte(), |v| v.start_byte());
    if source
        .get(name.end_byte()..end)
        .is_none_or(|op| op.trim() != "=")
    {
        return Err("无法推演复合赋值".into());
    }
    let word = match value {
        Some(value) => expand(scan, state, source, value)?,
        None => Word::literal(String::new()),
    };
    if !bash && key == "home" {
        // PowerShell 的只读自动变量赋值失败，旧值仍有效。
        return Ok(Some(false));
    }
    if changes_binding(&key) || (!bash && key.contains(':') && !key.starts_with("env:")) {
        return Err("脚本改变了命令解析或分词条件".into());
    }
    if bash {
        for initial in scan
            .config
            .context
            .variables
            .get(&key)
            .filter(|v| **v != Variable::Unknown)
            .into_iter()
        {
            state
                .exported
                .entry(key.clone())
                .or_insert(*initial != Variable::Unset);
        }
    }
    if word.dynamic {
        // 先保留未知值。展示数据可以交 C 判清，作为路径使用时由 D 反推空值风险。
        match word.empty_projection(state) {
            Some(projection) => {
                scan.charge(projection.len())?;
                let projection = projection.to_owned();
                state.assign(key.clone(), Variable::NonEmpty);
                state.empty_projections.insert(key, projection);
            }
            None if word.nullable && word.text.is_empty() => state.assign(key, Variable::Unknown),
            None => state.assign(key, Variable::NonEmpty),
        }
        return Ok(None);
    }
    state.assign(key, Variable::Value(word.text));
    Ok(Some(true))
}

fn declaration(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    if node.child(0).is_none_or(|n| n.kind() != "export") {
        return Err("不支持的声明可能改变变量绑定".into());
    }
    let mut success = true;
    for arg in children(node) {
        match arg.kind() {
            "variable_assignment" => {
                assign(scan, state, source, arg)?;
                state
                    .exported
                    .insert(text(source, field(arg, "name")?)?.to_owned(), true);
            }
            "variable_name" => {
                state.exported.insert(text(source, arg)?.to_owned(), true);
            }
            "concatenation" => {
                let word = expand(scan, state, source, arg)?;
                if word.dynamic {
                    return Err("无法确定 export 实际修改的变量".into());
                }
                let (name, value) = word.text.split_once('=').ok_or("无法解析 export 目标")?;
                if name.is_empty()
                    || name.starts_with(|c: char| c.is_ascii_digit())
                    || !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                {
                    state.failed_export = true;
                    success = false;
                } else {
                    if changes_binding(name) {
                        return Err("export 改变命令绑定".into());
                    }
                    state.environment(name.to_owned(), Variable::Value(value.to_owned()));
                }
            }
            _ => return Err("无法确认 export 对变量的影响".into()),
        }
    }
    Ok(Some(success))
}

/// 同一路径上的重复条件共用约束，赋值后再根据新值判定。
pub(crate) fn compare(
    scan: &mut Scan<'_>,
    state: &mut State,
    word: &Word,
    expected: &str,
) -> Status {
    if !word.dynamic {
        return Ok(Some(word.text == expected));
    }
    let Some(key) = &word.variable else {
        return Ok(None);
    };
    if (expected.is_empty() && !word.nullable)
        || state
            .excluded
            .get(key)
            .is_some_and(|values| values.contains(expected))
    {
        return Ok(Some(false));
    }
    let equal = scan.branch()?;
    if equal {
        state.assign(key.clone(), Variable::Value(expected.to_owned()));
    } else if expected.is_empty() {
        state.variables.insert(key.clone(), Variable::NonEmpty);
    } else {
        state
            .excluded
            .entry(key.clone())
            .or_default()
            .insert(expected.to_owned());
    }
    Ok(Some(equal))
}

fn condition(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    if scan.shell != Shell::Bash {
        let raw = text(source, node)?;
        if raw.eq_ignore_ascii_case("$true") {
            return Ok(Some(true));
        }
        if raw.eq_ignore_ascii_case("$false") || raw.eq_ignore_ascii_case("$null") || raw == "0" {
            return Ok(Some(false));
        }
        let word = expand(scan, state, source, node)?;
        // PowerShell 中数字 0 为假，字符串 "0" 为真。变量转成实参后可能丢失
        // 原始类型，不能从条件为假倒推出该变量一定为空。
        if word.dynamic
            || (raw.starts_with('$')
                && !word.text.is_empty()
                && word.text.bytes().all(|c| c == b'0'))
        {
            return Ok(None);
        }
        return Ok(Some(!word.text.is_empty()));
    }
    let expression = node.named_child(0).ok_or("缺少条件表达式")?;
    match expression.kind() {
        "binary_expression" => {
            let left = field(expression, "left")?;
            let right = field(expression, "right")?;
            let op = source
                .get(left.end_byte()..right.start_byte())
                .ok_or("条件表达式不完整")?
                .trim();
            let a = expand(scan, state, source, left)?;
            let b = expand(scan, state, source, right)?;
            if b.dynamic || b.glob || a.disappears || b.disappears {
                return Ok(None);
            }
            Ok(match op {
                "=" | "==" => compare(scan, state, &a, &b.text)?,
                "!=" => compare(scan, state, &a, &b.text)?.map(|equal| !equal),
                _ => None,
            })
        }
        "unary_expression" => {
            let op = text(source, field(expression, "operator")?)?;
            let value = expand(
                scan,
                state,
                source,
                expression.named_child(1).ok_or("条件缺少参数")?,
            )?;
            if value.disappears || value.glob {
                return Ok(None);
            }
            Ok(match op {
                "-z" => compare(scan, state, &value, "")?,
                "-n" => compare(scan, state, &value, "")?.map(|empty| !empty),
                _ => None,
            })
        }
        _ => Err("无法覆盖条件表达式的副作用".into()),
    }
}

fn conditional(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    let mut parts = children(node);
    let test = parts.next().ok_or("分支没有条件")?;
    let status = if scan.shell == Shell::Bash {
        let mut cursor = node.walk();
        if node
            .children_by_field_name("condition", &mut cursor)
            .filter(|part| part.is_named() && part.kind() != "comment")
            .count()
            != 1
        {
            return Err("尚未覆盖复合分支条件".into());
        }
        tested(scan, state, source, test)?
    } else {
        condition(scan, state, source, test)?
    };
    let pass = match status {
        Some(value) => value,
        None => scan.branch()?,
    };
    let mut body = Vec::new();
    let mut otherwise = None;
    for part in parts {
        match part.kind() {
            "else_clause" => otherwise = Some(part),
            "elif_clause" | "elseif_clause" => return Err("无法限定多重条件分支".into()),
            _ => body.push(part),
        }
    }
    if pass {
        sequence(scan, state, source, body.into_iter())
    } else {
        sequence(scan, state, source, otherwise.into_iter())
    }
}

/// PowerShell 的数组外有若干单子节点表达式。仅剥离没有新求值语义的层。
pub(crate) fn array_items(mut node: Node<'_>) -> Result<Vec<Node<'_>>, Stop> {
    loop {
        match node.kind() {
            "array_literal_expression" if node.named_child_count() > 1 => {
                return Ok(children(node).collect());
            }
            "array_literal_expression"
            | "unary_expression"
            | "array_expression"
            | "statement_list"
            | "logical_expression"
            | "bitwise_expression"
            | "comparison_expression"
            | "additive_expression"
            | "multiplicative_expression"
            | "format_expression"
            | "range_expression"
            | "pipeline"
            | "pipeline_chain" => {
                if node.named_child_count() != 1 {
                    return Err("数组表达式缺少确定的元素列表".into());
                }
                let inner = node.named_child(0).ok_or("数组元素缺失")?;
                if node.kind() != "array_expression" && node.byte_range() != inner.byte_range() {
                    return Err("数组元素包含额外运算".into());
                }
                node = inner;
            }
            _ => return Ok(vec![node]),
        }
    }
}

fn finite_loop(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    if !scan.finite {
        return Err(Stop::Loop);
    }
    let mut nodes = children(node);
    let var = nodes.next().ok_or("循环变量缺失")?;
    let name = variable_name(scan.shell, text(source, var)?);
    if changes_binding(&name)
        || (scan.shell != Shell::Bash && ["home", "pwd"].contains(&name.as_str()))
    {
        return Err("循环改变了命令解析或自动变量".into());
    }
    let mut values = nodes.collect::<Vec<_>>();
    let body = values.pop().ok_or("循环体缺失")?;
    if scan.shell != Shell::Bash {
        let [list] = values.as_slice() else {
            return Err("无法确定循环集合".into());
        };
        values = array_items(*list)?;
    }
    if values.is_empty() || values.len() > scan.config.limits.branches {
        return Err("循环集合不完整或超出预算".into());
    }
    let mut items = Vec::with_capacity(values.len());
    for value in values {
        let word = expand(scan, state, source, value)?;
        if word.dynamic || word.glob || word.disappears {
            return Err("无法穷举循环目标".into());
        }
        items.push(word.text);
    }
    let mut status = None;
    for item in items {
        scan.iteration()?;
        state.assign(name.clone(), Variable::Value(item));
        status = walk(scan, state, source, body)?;
        if state.exited {
            break;
        }
    }
    Ok(status)
}

pub(crate) fn walk(scan: &mut Scan<'_>, state: &mut State, source: &str, node: Node<'_>) -> Status {
    if scan.depth == 0 {
        scan.position = node.byte_range();
    }
    if [
        "list",
        "if_statement",
        "for_statement",
        "foreach_statement",
        "redirected_statement",
    ]
    .contains(&node.kind())
        || (["program", "statement_list", "pipeline", "pipeline_chain"].contains(&node.kind())
            && node.named_child_count() > 1)
    {
        scan.facts.offers = Some(Vec::new());
    }
    match node.kind() {
        "program" | "statement_list" | "statement_block" | "do_group" | "else_clause"
        | "compound_statement" => sequence(scan, state, source, children(node)),
        "command" => command::parse(scan, state, source, node, &mut Pipe::Start),
        "list" => chain(scan, state, source, node),
        "pipeline" if scan.shell != Shell::Bash => chain(scan, state, source, node),
        "pipeline" | "pipeline_chain" => pipeline(scan, state, source, node),
        "redirected_statement" => {
            let body = field(node, "body")?;
            for child in children(node).filter(|n| *n != body) {
                command::redirect(scan, state, source, child)?;
            }
            walk(scan, state, source, body)
        }
        "subshell" => sequence(scan, &mut state.clone(), source, children(node)),
        "variable_assignment" | "assignment_expression" => assign(scan, state, source, node),
        "declaration_command" => declaration(scan, state, source, node),
        "unset_command" => {
            for arg in children(node) {
                if arg.kind() != "variable_name" {
                    return Err("无法确定 unset 目标".into());
                }
                let name = text(source, arg)?;
                if changes_binding(name) {
                    return Err("unset 改变了命令解析或分词条件".into());
                }
                state.environment(name.to_owned(), Variable::Unset);
            }
            Ok(Some(true))
        }
        "test_command" => condition(scan, state, source, node),
        "if_statement" => conditional(scan, state, source, node),
        "for_statement" | "foreach_statement" => finite_loop(scan, state, source, node),
        _ => Err("语句含未覆盖的可执行内容".into()),
    }
}
