# aelita-read-tool

面向文件读取工具的多格式内容提取与元数据检查辅助库（图像、PDF、Office/电子书文档、压缩包、Jupyter Notebook、SQLite、Parquet、二进制摘要与链接披露）。

> 注：当前尚未加入根 `Cargo.toml` workspace 成员，部分模块仍依赖待迁移的 `aelita_tools_core` / `aelita_tool_runtime`。

## 内部依赖

- `aelita-absolute-path`
- `aelita-path-uri`

## 职责与模块

- **链接检测与 `.lnk` 解析（`link`）**：复用 `aelita_absolute_path::link`，提供异步封装的 OS 符号链接 / Windows NTFS Junction 披露与断链检测，并重导出 Windows `.lnk`（MS-SHLLINK）解析接口。
- **压缩包检查与成员提取（`archive`）**：支持 `.zip`/`.jar`/`.war`/`.whl`、`.tar`、`.tar.gz`/`.tgz`、`.tar.zst`/`.tzst` 及单文件 `.gz`/`.zst` 流检查与限额解压（防 Zip Bomb）；虚拟子路径拆分与 Zip-Slip 校验复用 `aelita_path_uri` 与 `aelita_absolute_path::path_filename`。
- **SQLite 只读检查（`sqlite`）**：只读模式提取表/视图 Schema、行数与样本行，自动回退至通过 `aelita_path_uri::build_file_uri_with_query` 构造的 `?immutable=1` URI 模式。
- **文档、媒体与结构化文件提取（`pdf` / `document` / `pptx` / `image` / `metadata` / `notebook` / `parquet_meta` / `binary_meta`）**：覆盖带超时与 panic 隔离的 PDF/Office/EPUB/PPTX 文本提取、会话内嵌图像压缩与 SVG 识别、`.ipynb` 结构化渲染、零 Arrow 依赖的 Parquet Thrift Compact Footer Schema 解析及二进制 Magic 摘要格式化。
