//! 用目标 Shell 的路径方言求落点。真实家目录和工作区始终取自启动契约。
use std::borrow::Cow;
use std::iter::once;
use std::path::Path;

use aelita_absolute_path::{
    is_path_within_root, lexical_normalize_path, normalize_windows_device_path,
};
use typed_path::Utf8TypedPath;

use crate::engine::Scan;
use crate::{Shell, ShellContext};

/// PowerShell 的 FileSystem 提供程序负责解释家目录，Bash 的波浪号在分词时已处理。
pub(crate) fn operand<'a>(scan: &Scan<'_>, raw: &'a str) -> Cow<'a, str> {
    if scan.shell != Shell::Bash && (raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\"))
    {
        return Cow::Owned(format!(
            "{}{}",
            scan.config.context.home,
            raw.trim_start_matches('~')
        ));
    }
    Cow::Borrowed(raw)
}

fn path<'a>(context: &ShellContext, text: &'a str) -> Utf8TypedPath<'a> {
    if context.cwd.is_windows() {
        Utf8TypedPath::windows(text)
    } else {
        Utf8TypedPath::unix(text)
    }
}

pub(crate) fn native(context: &ShellContext) -> bool {
    context.cwd.is_windows() == cfg!(windows)
}

fn equal(context: &ShellContext, left: &str, right: &str) -> bool {
    if context.cwd.is_windows() {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// 从原始分量依次解析中间链接，再处理父目录。删除末端链接只作用于链接本身。
pub(crate) fn resolve(
    context: &ShellContext,
    cwd: &str,
    raw: &str,
) -> Result<String, &'static str> {
    resolve_target(context, cwd, raw, true)
}

pub(crate) fn resolve_target(
    context: &ShellContext,
    cwd: &str,
    raw: &str,
    follow_last: bool,
) -> Result<String, &'static str> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("目标路径为空或包含无效字符");
    }
    let windows = context.cwd.is_windows();
    let device;
    let target = if windows {
        device = normalize_windows_device_path(raw);
        let text = device.as_deref().unwrap_or(raw);
        let tail = text
            .strip_prefix(|ch: char| ch.is_ascii_alphabetic())
            .and_then(|rest| rest.strip_prefix(':'));
        if tail.is_some_and(|rest| !rest.starts_with(['/', '\\']) || rest.contains(':'))
            || (tail.is_none() && text.contains(':'))
            || text.starts_with(r"\\?\")
            || text.starts_with(r"\\.\")
        {
            return Err("无法确定驱动器相对路径或 PowerShell 提供程序");
        }
        text
    } else if raw.starts_with(r"\\")
        || raw
            .strip_prefix(|ch: char| ch.is_ascii_alphabetic())
            .is_some_and(|tail| tail.starts_with(':'))
    {
        return Err("缺少 Windows 路径到当前 Shell 的映射");
    } else {
        raw
    };
    let base = path(context, cwd);
    if !base.is_absolute() {
        return Err("启动目录不是绝对路径");
    }
    let combined = base.join(target);
    if !combined.is_absolute() {
        return Err("无法确定目标的绝对路径");
    }
    // 只在有映射的执行环境中逐段解析，保留中间链接对后续 .. 的影响。
    let mut absolute = combined;
    if !context.path_mappings.is_empty() {
        let mut parts = absolute.to_path().iter().peekable();
        let mut resolved = path(context, "").to_path_buf();
        while let Some(part) = parts.next() {
            resolved.push(part);
            if part == ".." {
                resolved = resolved.to_path().normalize();
            }
            if follow_last || parts.peek().is_some() {
                for (logical, physical) in &context.path_mappings {
                    if equal(context, logical, resolved.as_str()) {
                        if !path(context, physical).is_absolute() {
                            return Err("映射目标不是绝对路径");
                        }
                        resolved = path(context, physical).to_path_buf();
                        break;
                    }
                }
            }
        }
        absolute = resolved;
    }
    if native(context) {
        return lexical_normalize_path(Path::new(absolute.as_str()))
            .into_os_string()
            .into_string()
            .map_err(|_path| "无法表示目标路径");
    }
    Ok(absolute.to_path().normalize().into_string())
}

/// 删除目标等于根或包含任一受保护目录时必须阻断。普通后代不受此条限制。
pub(crate) fn protected(context: &ShellContext, target: &str) -> bool {
    let candidate = path(context, target);
    if candidate.parent().is_none() || !candidate.is_absolute() {
        return true;
    }
    once(&context.home).chain(&context.workspaces).any(|root| {
        if !path(context, root).is_absolute() {
            return true;
        }
        if native(context) {
            is_path_within_root(Path::new(root), Path::new(target))
        } else {
            path(context, root)
                .normalize()
                .to_path()
                .ancestors()
                .any(|ancestor| equal(context, ancestor.as_str(), target))
        }
    })
}
