//! 用户黑名单在装配时编译，每次只匹配当前可执行命令，不扫描整段脚本。
use std::str::FromStr;

use regex::Regex;
use regex_syntax::hir::literal::{Extractor, Seq};
use thiserror::Error;
use wildmatch::WildMatch;

use crate::Shell;
use crate::command::{command_label, executable_name};
use crate::engine::Stop;
use crate::word::Word;

/// 一行一条规则，空行和以 # 开头的行忽略。普通规则按程序名和参数前缀匹配。
/// 用引号包住含空格的参数，* 和 ? 只在一个参数内生效，独立的 ** 跨零个或多个参数。
/// regex: 后使用 Rust 正则，从命令名开头匹配，末尾需要精确边界时加 $。
/// 参数间使用一个空格，空参数和含空白、反斜杠或引号的参数以 JSON 字符串表示。
/// 普通规则中的 PowerShell 程序名忽略大小写。参数保留大小写，正则可用 (?i) 忽略大小写。
/// 输入中的变量会先按 Shell 语义展开。未确定的参数若仍有可能命中规则，将拒绝本次调用。
///
/// 装配时将用户填写的多行文本解析后赋给 ShellAnalyzer 的 blacklist 字段。
/// ```
/// use aelita_shell_safe_analysis::{BlacklistError, CommandBlacklist};
/// let blacklist: CommandBlacklist = r#"
/// curl
/// git push ** --force*
/// regex:^(npm|pnpm) publish(?: |$)
/// "#.parse()?;
/// # Ok::<(), BlacklistError>(())
/// ```
#[derive(Debug, Default)]
pub struct CommandBlacklist(Vec<(usize, Rule)>);

#[derive(Debug)]
enum Rule {
    // 每个分组内的参数必须连续，不同分组由 ** 分隔。
    Prefix(String, Vec<Vec<WildMatch>>),
    Regex(Regex, Seq),
}

#[derive(Debug, Error)]
pub enum BlacklistError {
    #[error("命令黑名单第 {0} 行缺少程序名或引号未闭合")]
    InvalidCommand(usize),
    #[error("命令黑名单第 {0} 行缺少正则表达式")]
    EmptyRegex(usize),
    #[error("命令黑名单第 {0} 行的正则表达式无效，{1}")]
    InvalidRegex(usize, #[source] regex::Error),
    #[error("命令黑名单第 {0} 行无法确定正则前缀，{1}")]
    InvalidPrefix(usize, #[source] Box<regex_syntax::Error>),
}

impl FromStr for CommandBlacklist {
    type Err = BlacklistError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut rules = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let number = index + 1;
            let rule = match line.strip_prefix("regex:") {
                Some(pattern) => {
                    let pattern = pattern.trim();
                    if pattern.is_empty() {
                        return Err(BlacklistError::EmptyRegex(number));
                    }
                    let anchored = format!(r"\A(?:{pattern})");
                    let re = Regex::new(&anchored)
                        .map_err(|error| BlacklistError::InvalidRegex(number, error))?;
                    let hir = regex_syntax::parse(&anchored)
                        .map_err(|error| BlacklistError::InvalidPrefix(number, Box::new(error)))?;
                    Rule::Regex(re, Extractor::new().extract(&hir))
                }
                None => {
                    let mut words = shlex::split(line)
                        .ok_or(BlacklistError::InvalidCommand(number))?
                        .into_iter();
                    let name = words
                        .next()
                        .filter(|name| !name.is_empty())
                        .ok_or(BlacklistError::InvalidCommand(number))?;
                    let groups = words
                        .as_slice()
                        .split(|arg| arg == "**")
                        .map(|group| group.iter().map(|arg| WildMatch::new(arg)).collect())
                        .collect();
                    Rule::Prefix(name, groups)
                }
            };
            rules.push((number, rule));
        }
        Ok(Self(rules))
    }
}

/// 只在连续的实参上匹配一个分组，首组必须从参数零开始。后续组可跳过任意实参。
/// 若确定部分已不相符，后面的动态数据不影响判断。
fn prefix_matches(groups: &[Vec<WildMatch>], args: &[Word], dynamic: bool) -> Option<bool> {
    let mut rest = args;
    for (index, group) in groups.iter().enumerate() {
        if group.is_empty() {
            continue;
        }
        loop {
            if group
                .iter()
                .zip(rest)
                .all(|(pattern, arg)| pattern.matches(&arg.text))
            {
                if rest.len() < group.len() {
                    return if dynamic { None } else { Some(false) };
                }
                rest = rest.split_at(group.len()).1;
                break;
            }
            if index == 0 {
                return Some(false);
            }
            let Some((_, tail)) = rest.split_first() else {
                return if dynamic { None } else { Some(false) };
            };
            rest = tail;
        }
    }
    Some(true)
}

impl CommandBlacklist {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 既检查调用者写出的名字，也检查别名解析后的程序及其文件名。
    pub(crate) fn check(
        &self,
        shell: Shell,
        raw: &str,
        canonical: &str,
        args: &[Word],
    ) -> Result<(), Stop> {
        if self.is_empty() {
            return Ok(());
        }
        let program = executable_name(canonical);
        let fixed = args
            .iter()
            .take_while(|arg| !arg.dynamic && !arg.glob)
            .count();
        let dynamic = fixed < args.len();
        let known = args.split_at(fixed).0;
        let mut names = vec![canonical];
        for name in [raw, executable_name(raw), program] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let mut labels = Vec::new();
        for (line, rule) in &self.0 {
            let matched = match rule {
                Rule::Prefix(name, groups) => {
                    let same = names.iter().any(|actual| {
                        if shell == Shell::Bash {
                            *actual == name
                        } else {
                            actual.eq_ignore_ascii_case(name)
                        }
                    });
                    if !same {
                        continue;
                    }
                    prefix_matches(groups, known, dynamic)
                }
                Rule::Regex(regex, prefixes) => {
                    if labels.is_empty() {
                        for name in &names {
                            labels.push(command_label(name, known)?);
                        }
                    }
                    if !dynamic {
                        Some(labels.iter().any(|label| regex.is_match(label)))
                    } else {
                        // 未知参数不可按空串匹配。只在正则的所有可能前缀都冲突时排除此规则。
                        let possible = prefixes.literals().is_none_or(|literals| {
                            labels.iter().any(|label| {
                                literals.iter().any(|prefix| {
                                    let literal = prefix.as_bytes();
                                    let fixed = label.as_bytes();
                                    // 后续参数一定从分隔空格开始，不能再延长已确定的词。
                                    fixed.starts_with(literal)
                                        || literal
                                            .strip_prefix(fixed)
                                            .is_some_and(|tail| tail.starts_with(b" "))
                                })
                            })
                        });
                        if possible { None } else { Some(false) }
                    }
                }
            };
            let reason = match matched {
                Some(false) => continue,
                Some(true) => format!("命中用户命令黑名单第 {line} 行"),
                None => format!("动态参数无法排除用户命令黑名单第 {line} 行"),
            };
            return Err(Stop::Deny(reason.into()));
        }
        Ok(())
    }
}
