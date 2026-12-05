# aelita-path-uri

跨平台不可变 `file:` URI 模型、配置路径/Glob 解析、压缩包虚拟子路径语法与带查询参数 `file:` URI 构造库。

## 内部依赖

- `aelita-absolute-path`

## 职责与模块

- **不可变跨平台 `PathUri`（`lib` / `absolute_path_normalization` / `native_path_bytes`）**：仅接受 `file:` scheme，拒绝凭据/端口/查询/片段与 NUL 字节，统一规范化 `localhost` authority 与 Windows 盘符大小写；无法直转 URI 的路径（如非 UTF-8 或设备路径）经 `file:///%00/bad/path/<base64>` 兜底实现无损往返；提供与宿主无关的 `join`、`join_descendant`、`parent`、`ancestors`、`basename`、`starts_with`、`overlaps`、`relative_path_from`、`lexical_depth` 及 Windows 大小写不敏感相等与哈希。
- **平台与路径语法约定（`platform` / `api_path_string`）**：提供 `Platform`、`PathConvention`（`Posix` / `Windows`）以及用于外部 JSON/CLI 边界兼容裸路径字符串转换的 `LegacyAppPathString`。
- **配置路径与 Glob 解析（`config_path`）**：提供 `PathUri::resolve_configuration_path` 与 `resolve_configuration_glob`，支持跨平台 `~` 展开、相对基准目录解析及 Glob 元字符目录边界校验。
- **压缩包虚拟子路径与 Zip-Slip 校验（`archive_path`）**：提供 `<archive_path>!/<inner_path>` 候选拆分（`ArchiveMemberTarget`、`archive_member_split_candidates`、`split_archive_member_syntax`）、拒绝 `..` 父目录遍历的内部路径归一化（`ArchiveInnerPathError`、`normalize_archive_inner_path`）与成员名规范化（`canonicalize_archive_member_name`）。
- **带查询参数的 `file:` URI 构造（`lib`）**：提供 `PathUri::to_file_uri_with_query` 与 `build_file_uri_with_query`（如 SQLite 只读不可变模式 `file:///...?immutable=1`）。
