//! 逐块采集。正文共享字节和块数上限，截断时额外返回一条状态说明。

use std::io::{self, BufWriter, Write};
use std::iter::empty;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use aelita_types::basic_types::{ImageSource, ToolExecOutput, ToolUse};
use aelita_types::context::ToolResultItem;
use futures_util::future::BoxFuture;
use tempfile::{Builder, NamedTempFile};
use thiserror::Error;
use tokio::task::spawn_blocking;

use crate::ToolError;

pub struct OutputLimits {
    /// 单次调用保留的正文总字节数。文本按 UTF-8，二进制块按实际承载的编码长度。
    pub max_bytes: NonZeroUsize,
    pub max_blocks: NonZeroUsize,
    /// 超限时完整内容按块写入这个目录。None 表示只保留有界预览。
    pub spill_directory: Option<PathBuf>,
}

pub(crate) struct Output {
    pub content: Vec<ToolExecOutput>,
    pub failed: bool,
}

/// 单块直接随业务结果移交。多块和长度未知的输出保留原迭代器，按限额取用。
pub(crate) enum Blocks {
    Single(Option<ToolExecOutput>),
    Many(Box<dyn Iterator<Item = ToolExecOutput> + Send>),
}

impl Blocks {
    pub(crate) fn new(mut items: impl Iterator<Item = ToolExecOutput> + Send + 'static) -> Self {
        if items.size_hint() != (1, Some(1)) {
            return Self::Many(Box::new(items));
        }

        // 数量提示只用于选择分支。若实际还有后续块，将已读取的两块按原顺序交还。
        let Some(first) = items.next() else {
            return Self::Single(None);
        };
        match items.next() {
            None => Self::Single(Some(first)),
            Some(second) => Self::Many(Box::new([first, second].into_iter().chain(items))),
        }
    }
}

impl Iterator for Blocks {
    type Item = ToolExecOutput;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(block) => block.take(),
            Self::Many(items) => items.next(),
        }
    }
}

fn bytes(block: &ToolExecOutput) -> usize {
    match block {
        ToolExecOutput::Text(text) => text.as_str().len(),
        ToolExecOutput::Image(image) => match &image.source {
            ImageSource::Base64(value) => value.data.len(),
            ImageSource::Url(url) => url.as_str().len(),
            ImageSource::FileId(id) => id.as_str().len(),
        },
        ToolExecOutput::File(file) => {
            file.file_data.as_deref().map_or(0, str::len)
                + file.filename.as_deref().map_or(0, str::len)
                + file.file_url.as_ref().map_or(0, |url| url.as_str().len())
                + file.file_id.as_ref().map_or(0, |id| id.as_str().len())
                + file.detail.as_deref().map_or(0, str::len)
        }
    }
}

#[derive(Debug, Error)]
enum SpillError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
}

/// 在专用阻塞任务内写完整 JSON Lines。只有写入和刷新都成功才保留产物。
fn spill(
    directory: &Path,
    blocks: impl Iterator<Item = ToolExecOutput>,
) -> Result<(NamedTempFile, usize), SpillError> {
    let mut file = Builder::new()
        .prefix("tool-")
        .suffix(".jsonl")
        .tempfile_in(directory)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    let mut total = 0usize;
    for block in blocks {
        total = total.saturating_add(bytes(&block));
        serde_json::to_writer(&mut writer, &block)?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    drop(writer);
    Ok((file, total))
}

/// 只在失败时创建错误处理任务。过长的错误文本与正常输出共用截断和落盘流程。
pub(crate) fn failure<'a>(
    call: &'a ToolUse,
    error: ToolError,
    limits: &'a OutputLimits,
) -> BoxFuture<'a, ToolResultItem> {
    Box::pin(async move {
        let message = format!("{}，{error}", call.name);
        if message.len() <= limits.max_bytes.get() {
            return ToolResultItem::error_text(call.id.clone(), message);
        }
        let block = ToolExecOutput::text(message, None);
        let output = truncate(Vec::new(), 0, block, empty(), limits).await;
        ToolResultItem::with_outputs(call.id.clone(), output.content, true)
    })
}

pub(crate) async fn collect(mut blocks: Blocks, limits: &OutputLimits) -> Output {
    // 大部分结果只有一个文本块，避免 Vec 第一次增长时为多个大枚举预留空间。
    let mut content = Vec::with_capacity(1);
    let mut retained = 0;
    let overflow = loop {
        let block = match blocks.next() {
            Some(block) => block,
            None => {
                return Output {
                    content,
                    failed: false,
                };
            }
        };
        let size = bytes(&block);
        if content.len() == limits.max_blocks.get() || size > limits.max_bytes.get() - retained {
            break block;
        }
        retained += size;
        content.push(block);
    };

    // 超限后才给截断与异步落盘分配空间，正常结果无需携带这段状态。
    Box::pin(truncate(content, retained, overflow, blocks, limits)).await
}

async fn truncate(
    mut content: Vec<ToolExecOutput>,
    mut retained: usize,
    overflow: ToolExecOutput,
    blocks: impl Iterator<Item = ToolExecOutput> + Send + 'static,
    limits: &OutputLimits,
) -> Output {
    // 只允许文本拆分，引用型内容和图片保持完整。落盘时仍保留拆分前的原始块。
    let preview = match &overflow {
        ToolExecOutput::Text(text) if content.len() < limits.max_blocks.get() => {
            let value = text.as_str();
            let end = value.floor_char_boundary(limits.max_bytes.get() - retained);
            retained += end;
            (end > 0).then(|| ToolExecOutput::text(value.split_at(end).0, text.cache_control))
        }
        ToolExecOutput::Text(_) | ToolExecOutput::File(_) | ToolExecOutput::Image(_) => None,
    };
    let (detail, failed) = match &limits.spill_directory {
        None => (String::from("按配置未保存剩余内容"), false),
        Some(directory) => {
            // 只有超限且要求落盘时才共享已保留的内容块，避免重新拼接整个输出。
            let directory = directory.clone();
            let prefix = content.clone();
            let written = spawn_blocking(move || {
                let all = prefix.into_iter().chain([overflow]).chain(blocks);
                spill(&directory, all)
            })
            .await;
            match written {
                // 接收任务仍在运行才保留文件。等待期间批次被放弃时，临时文件随任务结果释放。
                Ok(Ok((file, total))) => match file.keep() {
                    Ok((_, path)) => (
                        format!("共 {total} 字节，完整内容见 {}", path.display()),
                        false,
                    ),
                    Err(error) => (format!("落盘失败，{}", error.error), true),
                },
                Ok(Err(error)) => (format!("落盘失败，{error}"), true),
                Err(error) => (format!("落盘任务异常，{error}"), true),
            }
        }
    };
    content.extend(preview);
    content.insert(
        0,
        ToolExecOutput::text(
            format!("输出已截断，保留前 {retained} 字节，{detail}\n"),
            None,
        ),
    );
    Output { content, failed }
}
