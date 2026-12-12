//! 按语法节点展开一个参数。未知片段保留位置和可空性，绝不调用 Shell 求值。
use std::ops::Range;
use tree_sitter::Node;

use crate::engine::{AnalysisError, Scan, State, Stop};
use crate::{Shell, Variable, syntax};

pub(crate) struct Word {
    /// 内层脚本的诊断映射到最外层对应实参，参数向量没有脚本区间。
    pub origin: Option<Range<usize>>,
    /// 未知片段取空时的投影。只有 dynamic 为 false 才是确定值。
    pub text: String,
    /// 只有完整参数是单个变量时，条件才可回写到该名字。
    pub variable: Option<String>,
    pub dynamic: bool,
    pub nullable: bool,
    pub glob: bool,
    pub parameter: bool,
    /// 同一 PowerShell 数组中后续的元素，仍绑定到同一个形参。
    pub array_tail: bool,
    pub disappears: bool,
}

impl Word {
    /// 直接展开或经完整变量转存时，沿当前分支追溯可空片段消失后剩下的文字。
    pub fn empty_projection<'a>(&'a self, state: &'a State) -> Option<&'a str> {
        if self.nullable && !self.text.is_empty() {
            return Some(&self.text);
        }
        let key = self.variable.as_ref()?;
        state.empty_projections.get(key).map(String::as_str)
    }

    pub fn literal(text: String) -> Self {
        Self {
            origin: None,
            text,
            variable: None,
            dynamic: false,
            nullable: true,
            glob: false,
            parameter: false,
            array_tail: false,
            disappears: false,
        }
    }
}

pub(crate) fn text<'a>(source: &'a str, node: Node<'_>) -> Result<&'a str, Stop> {
    source
        .get(node.byte_range())
        .ok_or(Stop::Failure(AnalysisError::Source))
}

pub(crate) fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count())
        .filter_map(move |i| node.child(i))
        .filter(|child| child.is_named() && child.kind() != "comment")
}

pub(crate) fn field<'a>(node: Node<'a>, name: &str) -> Result<Node<'a>, Stop> {
    node.child_by_field_name(name)
        .ok_or_else(|| "缺少必要的语法字段".into())
}

pub(crate) fn variable_name(shell: Shell, name: &str) -> String {
    match shell {
        Shell::Bash => name.to_owned(),
        Shell::WindowsPowerShell | Shell::PowerShell7 => name
            .trim_start_matches('$')
            .trim_matches(['{', '}'])
            .to_ascii_lowercase(),
    }
}

fn lookup<'a>(scan: &'a Scan<'_>, state: &'a State, name: &str) -> Option<&'a Variable> {
    state.variables.get(name).or_else(|| {
        let vars = &scan.config.context.variables;
        // 新进程只从启动环境读取已导出的值，PowerShell 局部变量不能跨进程继承。
        match (scan.config.context.shell, scan.shell) {
            (Shell::Bash, Shell::Bash) => vars.get(name),
            (Shell::Bash, _) => {
                let env = name.strip_prefix("env:")?;
                vars.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(env))
                    .map(|(_, value)| value)
            }
            (_, Shell::Bash) => {
                let env = format!("env:{name}");
                vars.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(&env))
                    .map(|(_, value)| value)
            }
            _ if scan.depth > 0 && !name.starts_with("env:") => None,
            _ => vars
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value),
        }
    })
}

/// ${x:?} 要求非空，${x:-} 在 nounset 模式下也能把未设置变量展开为空。
#[derive(Clone, Copy, Eq, PartialEq)]
enum Expansion {
    Plain,
    RequireValue,
    EmptyFallback,
}

fn add_variable(
    scan: &Scan<'_>,
    state: &State,
    name: &str,
    quoted: bool,
    mode: Expansion,
    word: &mut Word,
) -> Result<(), Stop> {
    let key = variable_name(scan.shell, name);
    let value = if scan.shell != Shell::Bash && key == "home" {
        scan.config.context.home.as_str()
    } else if ((scan.shell == Shell::Bash && key == "PWD")
        || (scan.shell != Shell::Bash && key == "pwd"))
        && !state.variables.contains_key(&key)
    {
        // PWD 赋值只改变变量。相对路径仍以执行进程的实际目录为基准。
        state.cwd.as_str()
    } else {
        match lookup(scan, state, &key) {
            Some(Variable::Value(value)) => value.as_str(),
            Some(Variable::Unset) if state.reject_unset && mode == Expansion::Plain => {
                return Err("严格模式下变量未设置".into());
            }
            Some(Variable::Unset) => "",
            Some(Variable::NonEmpty) => {
                word.dynamic = true;
                word.nullable = false;
                return Ok(());
            }
            Some(Variable::Unknown) | None => {
                word.dynamic = true;
                word.nullable &= mode != Expansion::RequireValue;
                return Ok(());
            }
        }
    };
    scan.check_word_size(word.text.len().saturating_add(value.len()))?;
    if mode == Expansion::RequireValue && value.is_empty() {
        return Err("参数的非空检查失败，命令无法展开".into());
    }
    if !quoted && scan.shell == Shell::Bash {
        word.glob |= value.contains(['*', '?', '[']);
        if value.contains(char::is_whitespace) {
            // 未引用参数可能分裂出新选项或多个目标，不能当成一个路径。
            word.dynamic = true;
            word.nullable = false;
        }
    }
    word.text.push_str(value);
    Ok(())
}

/// PowerShell 的可展开字符串只给变量节点，普通文字保存在相邻节点之间。
fn interpolated(
    scan: &mut Scan<'_>,
    state: &State,
    source: &str,
    node: Node<'_>,
    word: &mut Word,
) -> Result<(), Stop> {
    let mut cursor = node.start_byte() + 1;
    let end = node.end_byte().saturating_sub(1);
    for child in children(node) {
        let gap = source
            .get(cursor..child.start_byte())
            .ok_or(AnalysisError::Source)?;
        if gap.contains(['`', '$', '"']) {
            return Err("无法确定 PowerShell 字符串的展开结果".into());
        }
        word.text.push_str(gap);
        part(scan, state, source, child, true, word)?;
        cursor = child.end_byte();
    }
    let tail = source.get(cursor..end).ok_or(AnalysisError::Source)?;
    if tail.contains(['`', '$', '"']) {
        return Err("无法确定 PowerShell 字符串的展开结果".into());
    }
    word.text.push_str(tail);
    Ok(())
}

fn part(
    scan: &mut Scan<'_>,
    state: &State,
    source: &str,
    node: Node<'_>,
    quoted: bool,
    word: &mut Word,
) -> Result<(), Stop> {
    let raw = text(source, node)?;
    match node.kind() {
        "command_name" if scan.shell != Shell::Bash => {
            if raw.contains(['`', '$', '"', '\'']) {
                return Err("无法解析动态命令名".into());
            }
            word.text.push_str(raw);
        }
        "command_name"
        | "command_name_expr"
        | "string_literal"
        | "unary_expression"
        | "array_literal_expression"
        | "pipeline"
        | "pipeline_chain"
        | "logical_expression"
        | "bitwise_expression"
        | "comparison_expression"
        | "additive_expression"
        | "multiplicative_expression"
        | "format_expression"
        | "range_expression"
        | "left_assignment_expression" => {
            let child = node
                .named_child(0)
                .filter(|c| c.byte_range() == node.byte_range())
                .ok_or("无法确定表达式的完整参数边界")?;
            part(scan, state, source, child, quoted, word)?;
        }
        // PowerShell 的 & $tool 与 & $dir\tool.exe 会生成 path_command_name。
        // 逐段展开并验证字节覆盖，未知命令名仍由调用层拒绝。
        "concatenation" | "string" | "path_command_name" => {
            let mut cursor = node.start_byte() + usize::from(node.kind() == "string");
            for child in children(node) {
                if child.start_byte() != cursor {
                    return Err("参数含未覆盖的转义片段".into());
                }
                part(
                    scan,
                    state,
                    source,
                    child,
                    quoted || node.kind() == "string",
                    word,
                )?;
                cursor = child.end_byte();
            }
            if cursor + usize::from(node.kind() == "string") != node.end_byte() {
                return Err("参数未完整展开".into());
            }
        }
        "word"
        | "number"
        | "string_content"
        | "extglob_pattern"
        | "path_command_name_token"
        | "generic_token"
        | "decimal_integer_literal"
        | "command_parameter" => {
            if scan.shell == Shell::Bash {
                if raw.contains('\\')
                    && (!quoted
                        || ["\\$", "\\\"", "\\\\", "\\`"]
                            .iter()
                            .any(|escape| raw.contains(escape)))
                {
                    return Err("无法确定 Bash 转义参数的实际值".into());
                }
                word.glob |= !quoted && raw.contains(['*', '?', '[']);
                if !quoted && raw.contains(['{', '}']) {
                    return Err("无法限定花括号展开的范围".into());
                }
            } else if raw.contains(['`', '$', '@', '"', '\'']) {
                return Err("无法确定 PowerShell 动态参数".into());
            }
            word.parameter |= node.kind() == "command_parameter";
            word.text.push_str(raw);
        }
        "raw_string" | "verbatim_string_characters" => {
            let inner = raw
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .ok_or("无效的单引号文字")?;
            if scan.shell == Shell::Bash {
                word.text.push_str(inner);
            } else {
                word.text.push_str(&inner.replace("''", "'"));
            }
        }
        "expandable_string_literal" => interpolated(scan, state, source, node, word)?,
        "variable" | "simple_expansion" | "expansion" => {
            let (name, mode) = if scan.shell == Shell::Bash {
                let name = node
                    .named_child(0)
                    .filter(|n| n.kind() == "variable_name")
                    .ok_or("不支持此特殊变量的展开")?;
                let tail = source
                    .get(name.end_byte()..node.end_byte())
                    .ok_or(AnalysisError::Source)?;
                let prefix = source
                    .get(node.start_byte()..name.start_byte())
                    .ok_or(AnalysisError::Source)?;
                let mode = match (prefix, tail) {
                    ("$", "") | ("${", "}") => Expansion::Plain,
                    ("${", ":?}") => Expansion::RequireValue,
                    ("${", ":-}") => Expansion::EmptyFallback,
                    _ => return Err("无法确定变量替换操作的结果".into()),
                };
                (text(source, name)?, mode)
            } else {
                (raw, Expansion::Plain)
            };
            add_variable(scan, state, name, quoted, mode, word)?;
        }
        "command_substitution" | "sub_expression" => {
            let position = scan.position.clone();
            let mut local = state.clone();
            for inner in children(node) {
                syntax::walk(scan, &mut local, source, inner)?;
            }
            if scan.shell != Shell::Bash && local != *state {
                return Err("PowerShell 子表达式改变了外部执行状态".into());
            }
            scan.position = position;
            word.dynamic = true;
        }
        _ => return Err("参数包含未覆盖的执行或展开语法".into()),
    }
    Ok(())
}

pub(crate) fn expand(
    scan: &mut Scan<'_>,
    state: &State,
    source: &str,
    node: Node<'_>,
) -> Result<Word, Stop> {
    let mut word = Word::literal(String::new());
    if scan.depth == 0 {
        word.origin = Some(node.byte_range());
    }
    part(scan, state, source, node, false, &mut word)?;
    let raw = text(source, node)?;
    if word.dynamic && word.text.is_empty() {
        let inner = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(raw);
        word.variable = inner.strip_prefix('$').and_then(|token| {
            let name = token
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or(token);
            let simple = !name.is_empty()
                && name.chars().all(|c| {
                    c.is_alphanumeric() || c == '_' || (scan.shell != Shell::Bash && c == ':')
                });
            simple.then(|| variable_name(scan.shell, name))
        });
    }
    if scan.shell == Shell::Bash {
        word.disappears = word.text.is_empty()
            && !word.dynamic
            && ["simple_expansion", "expansion"].contains(&node.kind());
        if raw == "~" || raw.starts_with("~/") {
            let suffix = word.text.strip_prefix('~').ok_or("无法确定家目录展开")?;
            let home = match lookup(scan, state, "HOME") {
                Some(Variable::Value(value)) => value,
                Some(Variable::Unset) => &scan.config.context.home,
                Some(Variable::NonEmpty | Variable::Unknown) | None => {
                    return Err("无法确定波浪号对应的目录".into());
                }
            };
            scan.check_word_size(home.len().saturating_add(suffix.len()))?;
            word.text = format!("{home}{suffix}");
        } else if raw.starts_with('~') {
            return Err("无法确定其他用户的家目录".into());
        }
    }
    scan.charge(word.text.len())?;
    Ok(word)
}
