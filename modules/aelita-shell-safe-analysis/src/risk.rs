//! 已确认命令身份后的高危操作。只读取该命令自己的实参和上一段管道的来源。
use aelita_permission::Access;

use crate::Shell;
use crate::command::{Pipe, executable_name};
use crate::engine::{Scan, Stop};
use crate::word::Word;

/// 分离权限位和文件操作数，文件名即便是 777 也不会被当作权限。
pub(crate) fn world_writable(mode: &str) -> bool {
    if mode.bytes().all(|c| (b'0'..=b'7').contains(&c)) {
        return mode.ends_with(['2', '3', '6', '7']);
    }
    mode.split(',').any(|change| {
        change
            .split_once(['+', '='])
            .is_some_and(|(who, permissions)| who.contains(['o', 'a']) && permissions.contains('w'))
    })
}

/// 仅针对写入和删除识别设备与关键文件，读取仍走原有路径规则。
pub(crate) fn system_file(path: &str) -> bool {
    if [
        "/etc/passwd",
        "/etc/shadow",
        "/etc/sudoers",
        "/etc/fstab",
        "/etc/group",
        "/dev/mem",
        "/dev/kmem",
    ]
    .contains(&path)
        || path.starts_with("/etc/sudoers.d/")
        || path.starts_with("/dev/disk/")
        || path.starts_with("/dev/mapper/")
    {
        return true;
    }
    let Some(device) = path.strip_prefix("/dev/") else {
        return false;
    };
    ["sd", "hd", "vd", "xvd"].iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|tail| {
            tail.starts_with(|c: char| c.is_ascii_lowercase())
                && tail.chars().all(|c| c.is_ascii_alphanumeric())
        })
    }) || ["nvme", "mmcblk", "disk", "rdisk", "loop", "md", "dm-"]
        .iter()
        .any(|prefix| {
            device
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_digit()))
        })
}

fn deny(scan: &mut Scan<'_>, reason: &'static str) -> Result<(), Stop> {
    scan.effect(Access::Destructive);
    Err(reason.into())
}

/// Git 的全局参数由调用方处理。选项终止符后的文件名不作为开关。
pub(crate) fn git(scan: &mut Scan<'_>, sub: &str, args: &[Word]) -> Result<(), Stop> {
    let flags = args
        .iter()
        .take_while(|arg| arg.text != "--")
        .map(|arg| arg.text.as_str());
    let has = |option: &str| flags.clone().any(|value| value == option);
    let short = |option: char| {
        flags.clone().any(|arg| {
            arg.strip_prefix('-').is_some_and(|s| {
                !s.starts_with('-')
                    && s.chars().all(|c| c.is_ascii_alphabetic())
                    && s.contains(option)
            })
        })
    };
    match sub {
        "push" => {
            // dry-run 与 no-dry-run 按先后顺序覆盖。带租约推送仍交权限策略判断。
            let mut dry = false;
            let mut forced = false;
            let mut options = true;
            for arg in args {
                let value = arg.text.as_str();
                if options && value == "--" {
                    options = false;
                } else if options && value.starts_with('-') {
                    match value {
                        "--dry-run" => dry = true,
                        "--no-dry-run" => dry = false,
                        "--force" | "--mirror" | "--delete" | "--prune" => forced = true,
                        _ => {
                            for group in value
                                .strip_prefix('-')
                                .filter(|s| {
                                    !s.starts_with('-') && s.chars().all(|c| "fvqnud46".contains(c))
                                })
                                .into_iter()
                            {
                                dry |= group.contains('n');
                                forced |= group.contains(['f', 'd']);
                            }
                        }
                    }
                } else if value.starts_with('+') || (value.starts_with(':') && value.len() > 1) {
                    forced = true;
                }
            }
            if forced && !dry {
                return deny(scan, "禁止强制覆盖或删除远端 Git 引用");
            }
        }
        "checkout" if has("--force") || short('f') || args.iter().any(|arg| arg.text == "--") => {
            return deny(scan, "禁止 Git 强制切换或丢弃工作区文件修改");
        }
        "switch" if has("--discard-changes") || has("--force") || short('f') => {
            return deny(scan, "禁止 Git 切换分支时丢弃工作区修改");
        }
        "restore" if !has("--staged") && !short('S') || has("--worktree") || short('W') => {
            return deny(scan, "禁止 Git 还原并覆盖工作区文件");
        }
        "stash"
            if flags
                .clone()
                .next()
                .is_some_and(|action| ["clear", "drop"].contains(&action)) =>
        {
            return deny(scan, "禁止删除 Git 暂存的工作进度");
        }
        "branch"
            if short('D')
                || ((short('d') || has("--delete")) && (short('f') || has("--force"))) =>
        {
            return deny(scan, "禁止强制删除 Git 分支");
        }
        "tag" if short('d') || has("--delete") => {
            return deny(scan, "禁止删除 Git 标签");
        }
        _ => return Ok(()),
    }
    Ok(())
}

/// 跳过工具的全局选项和它们占用的值，保留从动作开始的完整参数序列。
fn operation<'a>(program: &str, mut args: &'a [Word]) -> Option<&'a [Word]> {
    while let Some((arg, tail)) = args.split_first() {
        if arg.dynamic || arg.glob {
            return None;
        }
        if arg.text == "--" {
            return Some(tail);
        }
        if !arg.text.starts_with('-') {
            return Some(args);
        }
        // 同一拼写在不同工具里可能是开关，也可能另占一个实参，如 systemctl 和 kubectl 的 --user。
        let values: &[&str] = match program {
            "systemctl" => &[
                "--host",
                "-H",
                "--machine",
                "-M",
                "--root",
                "--image",
                "--type",
                "-t",
                "--state",
                "--property",
                "-p",
                "--lines",
                "-n",
            ],
            "docker" | "podman" | "docker-compose" => &[
                "--context",
                "-c",
                "--config",
                "--host",
                "-H",
                "--profile",
                "--file",
                "-f",
                "--project-name",
                "-p",
                "--project-directory",
                "--env-file",
            ],
            "kubectl" | "helm" => &[
                "--context",
                "--kube-context",
                "--namespace",
                "-n",
                "--kubeconfig",
                "--user",
                "--cluster",
                "--server",
                "-s",
                "--as",
                "--as-group",
                "--token",
            ],
            "aws" => &["--profile", "--region", "--endpoint-url", "--output"],
            "gcloud" | "gsutil" | "az" => &["--project", "--subscription", "--account", "--region"],
            _ => &[],
        };
        args = if values.contains(&arg.text.as_str()) {
            tail.split_first()?.1
        } else {
            tail
        };
    }
    None
}

/// Bash 的第一个负数可以是信号编号，只有目标位置的 0 或负数才表示进程组。
fn signals_group(args: &[Word]) -> bool {
    let Some((first, tail)) = args.split_first() else {
        return false;
    };
    let targets = match first.text.as_str() {
        "-l" | "-L" | "-0" | "--signal=0" => return false,
        "-s" | "-n" | "--signal" => {
            let Some((signal, targets)) = tail.split_first() else {
                return false;
            };
            if signal.text == "0" {
                return false;
            }
            targets
        }
        value if value.starts_with('-') => tail,
        _ => args,
    };
    targets
        .iter()
        .any(|target| !target.dynamic && target.text.parse::<i32>().is_ok_and(|pid| pid <= 0))
}

fn infrastructure(name: &str, args: &[Word], command: &[Word]) -> Option<&'static str> {
    let words = args
        .iter()
        .take_while(|arg| arg.text != "--")
        .filter(|arg| !arg.dynamic && !arg.glob)
        .map(|arg| arg.text.as_str());
    let has = |value: &str| words.clone().any(|word| word == value);
    if name == "rsync" {
        let delete = words
            .clone()
            .any(|word| word == "--delete" || word.starts_with("--delete-"));
        let dry = has("--dry-run")
            || words.clone().any(|word| {
                word.strip_prefix('-').is_some_and(|flags| {
                    !flags.starts_with('-')
                        && flags.chars().all(|f| f.is_ascii_alphabetic())
                        && flags.contains('n')
                })
            });
        return (delete && !dry).then_some("禁止同步时批量删除目标端文件");
    }
    let (verb, tail) = command.split_first()?;
    let next = operation(name, tail).and_then(|words| words.split_first());
    let sub = next.map(|(action, _)| action.text.as_str());
    match (name, verb.text.as_str(), sub) {
        ("systemctl", "reboot" | "poweroff" | "halt" | "kexec" | "rescue" | "emergency", _) => {
            Some("禁止关闭或重启系统")
        }
        ("systemctl", "stop" | "disable" | "mask", _) => Some("禁止停止或禁用系统服务"),
        (
            "docker" | "podman",
            "system" | "volume" | "image" | "container" | "builder" | "network",
            Some("prune"),
        ) => Some("禁止批量清理容器资源"),
        ("docker" | "podman", "compose", Some("down")) | ("docker-compose", "down", _)
            if has("-v") || has("--volumes") =>
        {
            Some("禁止销毁容器编排的持久卷")
        }
        ("docker" | "podman", "volume", Some("rm")) => Some("禁止删除容器持久卷"),
        ("kubectl", "delete", _) => {
            let dry = words
                .filter_map(|word| word.strip_prefix("--dry-run="))
                .last();
            (dry != Some("client") && dry != Some("server")).then_some("禁止删除 Kubernetes 资源")
        }
        ("terraform" | "tofu", "destroy", _) => Some("禁止销毁基础设施资源"),
        ("terraform" | "tofu", "apply", _) if has("-destroy") => Some("禁止销毁基础设施资源"),
        ("helm", "uninstall" | "delete", _) if !has("--dry-run") => {
            Some("禁止卸载集群中的发布版本")
        }
        ("aws", "s3", Some("rm" | "rb")) if !has("--dryrun") => Some("禁止删除云资源或终止实例"),
        ("aws", _, Some(action))
            if action.starts_with("delete-") || action.starts_with("terminate-") =>
        {
            Some("禁止删除云资源或终止实例")
        }
        ("gcloud" | "az", _, Some("delete")) => Some("禁止删除云资源"),
        ("gcloud" | "az", _, _)
            if next
                .and_then(|(_, after)| operation(name, after))
                .and_then(|words| words.first())
                .is_some_and(|action| action.text == "delete") =>
        {
            Some("禁止删除云资源")
        }
        ("gsutil", "rm", _) => Some("禁止删除云存储对象"),
        _ => None,
    }
}

/// 标准程序和显式程序路径共用拒绝规则。程序名相似不能授予只读权限。
pub(crate) fn check(
    scan: &mut Scan<'_>,
    name: &str,
    args: &[Word],
    pipe: &Pipe,
) -> Result<(), Stop> {
    let name = executable_name(name);
    let has = |value: &str| {
        args.iter()
            .any(|arg| !arg.dynamic && arg.text.eq_ignore_ascii_case(value))
    };
    let has_any = |values: &[&str]| values.iter().any(|v| has(v));
    let ps = scan.shell != Shell::Bash;
    let preview = ps
        && args
            .iter()
            .any(|arg| arg.parameter && arg.text.eq_ignore_ascii_case("-whatif"));
    if *pipe == Pipe::Download
        && [
            "sh",
            "bash",
            "dash",
            "zsh",
            "pwsh",
            "powershell",
            "python",
            "python3",
            "node",
            "perl",
            "ruby",
            "invoke-expression",
            "eval",
        ]
        .contains(&name)
    {
        return deny(scan, "禁止将下载内容通过管道直接交给解释器执行");
    }
    let reason = match name {
        "format" | "format.com" | "diskpart" | "mkfs" | "wipefs" | "shred" | "dd"
        | "blkdiscard" | "mkswap" | "sgdisk" | "sfdisk" | "parted" => {
            "禁止直接覆写磁盘、分区或文件系统"
        }
        "fdisk" if !has_any(&["-l", "--list", "--list-details"]) => "禁止写入磁盘分区表",
        other if other.starts_with("mkfs.") => "禁止重新格式化文件系统",
        "format-volume" | "clear-disk" | "remove-partition" | "initialize-disk"
        | "clear-physicaldisk"
            if !preview =>
        {
            "禁止清空磁盘、分区或卷"
        }
        "shutdown" | "reboot" | "halt" | "poweroff" | "logoff" => "禁止关闭或重启系统",
        "stop-computer" | "restart-computer" if !preview => "禁止关闭或重启系统",
        "service" if args.get(1).is_some_and(|arg| arg.text == "stop") => "禁止停止或禁用系统服务",
        "sc" | "net" => {
            // sc.exe 允许在动作前指定远程服务器。服务名可以正好叫 stop。
            let mut words = args.iter().map(|arg| arg.text.as_str());
            let mut action = words.next();
            if name == "sc" && action.is_some_and(|word| word.starts_with(r"\\")) {
                action = words.next();
            }
            if !action.is_some_and(|verb| {
                verb.eq_ignore_ascii_case("stop") || verb.eq_ignore_ascii_case("delete")
            }) {
                return Ok(());
            }
            "禁止停止或删除系统服务"
        }
        "stop-service" | "suspend-service" | "remove-service" if ps && !preview => {
            "禁止停止或删除系统服务"
        }
        "kill" if signals_group(args) => "禁止向进程组或全部进程发送信号",
        "killall" | "pkill" if !has_any(&["-0", "--signal=0"]) => "禁止按名称或模式批量终止进程",
        "taskkill" if has_any(&["/im", "/fi", "/t", "/f"]) => "禁止强制终止进程或进程树",
        "stop-process"
            if ps && !preview && (*pipe != Pipe::Start || has_any(&["-force", "-name", "-f"])) =>
        {
            "禁止强制或批量终止进程"
        }
        "reg"
            if args.first().is_some_and(|arg| {
                ["delete", "restore", "import", "unload"]
                    .iter()
                    .any(|action| arg.text.eq_ignore_ascii_case(action))
            }) =>
        {
            "禁止删除或批量覆盖注册表数据"
        }
        "bcdedit" if has_any(&["/delete", "/deletevalue", "/set", "/import"]) => {
            "禁止改写系统启动配置"
        }
        "takeown" if has("/r") => "禁止递归接管文件所有权",
        "icacls"
            if has("/t")
                && has_any(&[
                    "/reset",
                    "/grant",
                    "/grant:r",
                    "/deny",
                    "/setowner",
                    "/remove",
                ]) =>
        {
            "禁止递归重写访问控制列表"
        }
        "docker" | "podman" | "docker-compose" | "kubectl" | "terraform" | "tofu" | "helm"
        | "aws" | "gsutil" | "gcloud" | "az" | "systemctl" | "rsync" => {
            let command = match name {
                "rsync" => args,
                _ => {
                    let Some(command) = operation(name, args) else {
                        return Ok(());
                    };
                    command
                }
            };
            // 保留原调用的匹配结果，也按去掉全局选项后的子命令检查用户规则。
            if !command.is_empty() && command.len() < args.len() {
                scan.config
                    .blacklist
                    .check(scan.shell, name, name, command)?;
            }
            let Some(reason) = infrastructure(name, args, command) else {
                return Ok(());
            };
            reason
        }
        _ => return Ok(()),
    };
    deny(scan, reason)
}
