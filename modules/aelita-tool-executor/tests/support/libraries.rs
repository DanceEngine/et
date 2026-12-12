//! 调用方按业务分库，复用同一批真实源码和独立的临时备份目录。

use std::fmt::Display;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aelita_tool_executor::{
    ExecutionConfig, Invocation, OutputLimits, ToolBinding, ToolError, ToolSet,
};
use aelita_tools::{ToolContract, ToolExposure, ToolMetadata, ToolSource};
use aelita_types::basic_types::ToolExecOutput;
use aelita_types::id::{Namespace, ToolName};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

pub fn name(value: &str) -> ToolName {
    ToolName::try_new(Arc::from(value)).unwrap()
}

pub fn metadata(group: &str) -> ToolMetadata {
    ToolMetadata {
        source: ToolSource::Builtin,
        exposure: ToolExposure::Direct,
        aliases: Box::new([]),
        namespace: Some(aelita_tools::ToolNamespace {
            name: Namespace::try_new(Arc::from(group)).unwrap(),
            description: None,
        }),
        search_hint: None,
    }
}

/// 限定为本库实际存在的源文件，模型参数不能指向其他目录。
#[derive(Deserialize, JsonSchema)]
pub enum Source {
    #[serde(rename = "src/lib.rs")]
    Library,
    #[serde(rename = "src/executor.rs")]
    Executor,
    #[serde(rename = "src/run.rs")]
    Runtime,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileInput {
    pub path: Source,
}

impl FileInput {
    pub fn source(&self) -> PathBuf {
        root().join(self.relative_path())
    }

    pub fn relative_path(&self) -> &'static str {
        match self.path {
            Source::Library => "src/lib.rs",
            Source::Executor => "src/executor.rs",
            Source::Runtime => "src/run.rs",
        }
    }
}

pub struct FileBytes;
pub struct RustLines;
pub struct Backup;

impl ToolContract for FileBytes {
    type Input = FileInput;
    type Output = u64;
}

impl ToolContract for RustLines {
    type Input = FileInput;
    type Output = usize;
}

impl ToolContract for Backup {
    type Input = FileInput;
    type Output = u64;
}

pub fn number(value: impl Display) -> Result<[ToolExecOutput; 1], ToolError> {
    Ok([ToolExecOutput::text(value.to_string(), None)])
}

pub fn files() -> ToolBinding<PathBuf> {
    ToolBinding::typed::<FileBytes>(
        name("file_bytes"),
        Some(Arc::from("读取指定源文件的实际字节数。")),
        metadata("filesystem"),
        |args| {
            Ok(Invocation::concurrent(
                async move { Ok(fs::metadata(args.source()).await?.len()) },
                number,
            ))
        },
    )
    .unwrap()
}

pub fn rust_sources() -> ToolBinding<PathBuf> {
    ToolBinding::typed::<RustLines>(
        name("rust_lines"),
        Some(Arc::from("统计 Rust 源文件包括空行在内的总行数。")),
        metadata("rust"),
        |args| {
            Ok(Invocation::concurrent(
                async move {
                    let mut reader = BufReader::new(fs::File::open(args.source()).await?);
                    let mut count = 0;
                    let mut unterminated = false;
                    // 分块复用文件缓冲区。文件末尾没有换行时，最后一行也计入总数。
                    loop {
                        let chunk = reader.fill_buf().await?;
                        if chunk.is_empty() {
                            return Ok(count + usize::from(unterminated));
                        }
                        count += chunk.iter().filter(|&&byte| byte == b'\n').count();
                        unterminated = !chunk.ends_with(b"\n");
                        let consumed = chunk.len();
                        reader.consume(consumed);
                    }
                },
                number,
            ))
        },
    )
    .unwrap()
}

pub fn backups(destination: &'static str) -> ToolBinding<PathBuf> {
    ToolBinding::typed::<Backup>(
        name("backup_source"),
        Some(Arc::from(
            "把指定源文件复制到本批独立临时目录，返回实际写入字节数。",
        )),
        metadata("archive"),
        move |args| {
            Ok(Invocation::exclusive(
                move |directory: &mut PathBuf| {
                    Box::pin(async move {
                        Ok(fs::copy(args.source(), directory.join(destination)).await?)
                    })
                },
                number,
            ))
        },
    )
    .unwrap()
}

pub fn tools() -> Arc<ToolSet<PathBuf>> {
    ToolSet::build([files(), rust_sources(), backups("backup.rs")]).unwrap()
}

pub fn config(tools: Arc<ToolSet<PathBuf>>, directory: &Path) -> ExecutionConfig<PathBuf> {
    ExecutionConfig {
        tools,
        exclusive: directory.to_path_buf(),
        max_concurrency: NonZeroUsize::new(2).unwrap(),
        queue_capacity: NonZeroUsize::new(1).unwrap(),
        timeout: Some(Duration::from_secs(15)),
        cancellation: CancellationToken::new(),
        output: OutputLimits {
            max_bytes: NonZeroUsize::new(4096).unwrap(),
            max_blocks: NonZeroUsize::new(32).unwrap(),
            spill_directory: Some(directory.to_path_buf()),
        },
    }
}

pub fn workspace_temp() -> tempfile::TempDir {
    tempfile::tempdir_in(root().join("../../target")).unwrap()
}
