# aelita-absolute-path

主机本地绝对路径类型、词法归一化、根目录归属判定、OS 符号链接/NTFS Junction 检测与 Windows `.lnk` 解析库。

## 内部依赖

无。

## 职责与模块

- **强类型绝对路径（`lib` / `absolutize`）**：提供 `AbsolutePathBuf`，构造时自动展开 `~` 家目录、规范化 Windows 设备/长路径前缀（`\\?\`、`\\.\`、`\\?\UNC\`）、消除 `.` / `..` 相对段，并通过线程局部 `AbsolutePathBufGuard` 支持反序列化期基于基准目录解析相对路径（兼容 `serde`、`schemars`、`ts-rs`）。
- **无 I/O 词法归一化与归属校验（`lib`）**：提供 `lexical_normalize_path`、`is_path_within_root`（组件边界判定，Windows 下 ASCII 大小写不敏感）、`AbsolutePathBuf::is_within` 与 `path_filename`。
- **符号链接感知规范化与系统别名（`lib` / `system_aliases`）**：提供 `canonicalize_preserving_symlinks`、`canonicalize_existing_preserving_symlinks` 与 `AbsolutePathBuf::normalize_system_aliases`（仅解析如 macOS `/var` → `/private/var`、`/tmp` → `/private/tmp` 等顶层系统别名，保留下级逻辑路径）。
- **链接检测与 Windows `.lnk` 解析（`link`）**：提供 OS 符号链接 / Windows NTFS Junction 与断链检测（`OsLinkInfo`、`BrokenLinkInfo`、`inspect_os_link`、`inspect_broken_link`、`detect_os_link_info`、`detect_broken_link_message`、`candidate_link_ancestors`），以及零外部依赖的 Windows `.lnk`（MS-SHLLINK）二进制目标解析（`LnkTargetInfo`、`is_windows_lnk`、`parse_windows_lnk_target`）。
