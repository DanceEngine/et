//! 按 cmdlet 参数集区分文件目标、写入正文和对象管道。
use aelita_permission::Access;

use crate::command::{PathUse, Pipe, change_dir, file};
use crate::engine::{Pending, Scan, State, Stop};
use crate::paths;
use crate::syntax::Status;
use crate::word::Word;

/// 逗号数组占一个位置。保留每个成员，避免把第二个路径误认为 Set-Content 的正文。
fn argument(args: &[Word]) -> Result<(&[Word], &[Word]), Stop> {
    let Some((first, rest)) = args.split_first() else {
        return Err("PowerShell 参数缺少值".into());
    };
    if first.parameter {
        return Err("无法确认 PowerShell 参数的边界".into());
    }
    let count = rest.iter().take_while(|item| item.array_tail).count();
    Ok(args.split_at(1 + count))
}

pub(crate) fn files(
    scan: &mut Scan<'_>,
    state: &mut State,
    name: &str,
    mut args: &[Word],
    pipe: &mut Pipe,
) -> Status {
    let mut access = match name {
        "remove-item" | "clear-content" | "set-content" | "out-file" => Access::Destructive,
        "add-content" => Access::Edit,
        _ => Access::ReadOnly,
    };
    let mut literal = false;
    let mut filtered = false;
    let mut preview = false;
    let mut paths = None;
    let mut positional = Vec::new();
    while let Some((arg, rest)) = args.split_first() {
        if !arg.parameter {
            let (values, remaining) = argument(args)?;
            positional.push(values);
            args = remaining;
            continue;
        }
        args = rest;
        let flag = arg.text.to_ascii_lowercase();
        match flag.as_str() {
            "-literalpath" | "-pspath" | "-lp" | "-path" | "-pa" | "-p" | "-filepath" => {
                if paths.is_some() {
                    return Err("PowerShell 路径参数重复绑定".into());
                }
                literal = ["-literalpath", "-pspath", "-lp"].contains(&flag.as_str());
                let (values, remaining) = argument(args)?;
                paths = Some(values);
                args = remaining;
            }
            "-rf" if name == "remove-item" => {
                // -rf 是单个不存在的参数名，实参求值已完成，后续语句仍需检查。
                *pipe = Pipe::Stream;
                return Ok(Some(false));
            }
            "-recurse" | "-rec" | "-r" | "-force" | "-fo" | "-f" | "-raw" | "-verbose"
            | "-passthru" | "-confirm" => continue,
            "-whatif" if access != Access::ReadOnly => preview = true,
            "-append" if name == "out-file" => access = Access::Edit,
            "-hidden" | "-name" | "-file" | "-directory" => filtered = true,
            "-value" if name == "set-content" || name == "add-content" => {
                let (_, remaining) = argument(args)?;
                args = remaining;
            }
            "-filter" | "-include" | "-exclude" | "-encoding" | "-erroraction" | "-ea"
            | "-first" | "-last" => {
                filtered |=
                    ["-filter", "-include", "-exclude", "-first", "-last"].contains(&flag.as_str());
                let (values, remaining) = argument(args)?;
                if values.iter().any(|value| value.dynamic) {
                    return Err("无法确定 PowerShell 选项的值".into());
                }
                args = remaining;
            }
            _ => return Err("无法确认 PowerShell 路径参数绑定".into()),
        }
    }
    let mut positions = positional.into_iter();
    let operands = paths.or_else(|| positions.next());
    // 位置 1 绑定到 Value 或 Encoding，不会增加目标路径。
    if positions.len() > usize::from(["set-content", "add-content", "out-file"].contains(&name)) {
        return Err("无法完整绑定 PowerShell 位置参数".into());
    }
    if preview {
        access = Access::ReadOnly;
    }
    scan.effect(access);
    if name == "set-location" {
        let Some([dir]) = operands else {
            return Err("无法确定切换目录目标".into());
        };
        if !literal && dir.text.contains(['*', '?', '[']) {
            return Err("无法确定通配目录的实际落点".into());
        }
        return change_dir(scan, state, dir);
    }
    if name == "remove-item" && operands.is_none() {
        let Pipe::Children(parent) = pipe else {
            return Err("无法限定管道删除对象".into());
        };
        if !preview {
            if filtered {
                scan.defer(Pending::Pattern(parent.clone(), false));
            } else {
                scan.defer(Pending::Sweep(parent.clone()));
            }
        }
        *pipe = Pipe::Stream;
        return Ok(None);
    }
    if name == "get-childitem" && !filtered {
        let base = match operands {
            Some([arg]) if !arg.dynamic && (literal || !arg.text.contains(['*', '?', '['])) => {
                let raw = paths::operand(scan, &arg.text);
                Some(paths::resolve(&scan.config.context, &state.cwd, &raw)?)
            }
            None => Some(state.cwd.clone()),
            Some(_) => None,
        };
        for dir in base.iter() {
            scan.path(dir.clone())?;
            *pipe = Pipe::Children(dir.clone());
        }
        if base.is_some() {
            return Ok(None);
        }
    }
    *pipe = Pipe::Stream;
    let Some(operands) = operands else {
        if name == "get-childitem" {
            scan.path(state.cwd.clone())?;
            return Ok(None);
        }
        return Err("文件操作缺少确定的目标".into());
    };
    let usage = match (name == "remove-item", literal) {
        (true, true) => PathUse::RemoveLiteral,
        (true, false) => PathUse::Remove,
        (false, true) => PathUse::Literal,
        (false, false) => PathUse::Resolved,
    };
    for operand in operands {
        file(scan, state, operand, access, usage)?;
    }
    Ok(None)
}
