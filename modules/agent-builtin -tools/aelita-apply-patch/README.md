# aelita-apply-patch

独立自包含的补丁解析、流式增量解析、Bash Heredoc 拦截校验、统一 Diff/Delta 计算与跨平台防符号链接穿透文件系统执行库。

## 内部依赖

- `aelita-absolute-path`
- `aelita-path-uri`

## 职责与模块

- **补丁语法与流式解析（`parser` / `streaming_parser`）**：支持 `*** Begin Patch` / `*** Add File` / `*** Delete File` / `*** Update File` / `*** Move to` / `*** End of File` / `*** Environment ID` 语法，提供完整解析（`parse_patch`，支持宽松 Heredoc 包裹剥离）与逐字符流式增量解析（`StreamingPatchParser`）。
- **命令调用识别与预检（`invocation`）**：基于 `tree-sitter-bash` 识别裸 `apply_patch` 与 `bash`/`sh`/`pwsh`/`powershell`/`cmd` 中的 `apply_patch <<EOF`（含 `cd <dir> && apply_patch` 工作目录提取），并通过 `verify_apply_patch_args` 预演并校验目标文件变更。
- **模糊行匹配与换行保真更新（`seek_sequence` / `text_file` / `file_update`）**：支持四级回退行序列匹配（精确 → 去尾空白 → 去首尾空白 → Unicode 标点归一化），保留原文件 LF/CRLF/CR 混合换行符，生成统一 Diff（`unified_diff_from_chunks`）与精确变更集（`AppliedPatchDelta`）。
- **自包含文件系统抽象与严格 No-Follow 保护（`fs`）**：定义 `PatchFileSystem` trait 与 `LocalFileSystem` / `LOCAL_FS`（512 MiB 读取上限、可取消读取、防 Unix FIFO 阻塞与 Windows 命名管道模拟）；当 `ApplyPatchOptions { follow_symlinks: false }` 时，Unix 通过 `libc` `openat(..., O_NOFOLLOW)` / `fstatat` / `mkdirat` / `unlinkat` 逐级无跟随打开，Windows 通过 `ntdll` `NtCreateFile`（`OBJ_DONT_REPARSE`）与 `kernel32` 拦截符号链接与 NTFS Junction。
- **进程内/独立 CLI 入口（`standalone_executable` / `main`）**：提供 `run_with_args`、`run_main` 与 `main`，支持单参数或 stdin 传入补丁。
