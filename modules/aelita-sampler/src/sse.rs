//! 零拷贝有界 SSE 流适配器（`SseStream<S>`）。

use std::mem;
use std::pin::Pin;
use std::str::{self, Utf8Error};
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use futures::Stream;
use pin_project_lite::pin_project;
use thiserror::Error;

/// 单行未闭合输入字节上限（10 MiB）。
pub const MAX_BUFFER: usize = 10 * 1024 * 1024;

/// 单条事件累积 `data:` 载荷字节上限（10 MiB）。
pub const MAX_EVENT_DATA: usize = MAX_BUFFER;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const DEFAULT_EVENT_NAME: &str = "message";

fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some(acc)
}

/// `SseStream` 产生的流式解码或传输错误。
#[derive(Debug, Error)]
pub enum SseError<E = reqwest::Error> {
    /// 底层字节流传输错误。
    #[error("sse transport error: {0}")]
    Transport(E),
    /// 单行缓冲或单事件累积 `data:` 超过上限。
    #[error("sse buffer exceeded {limit} byte limit")]
    BufferOverflow {
        /// 触发熔断的字节上限。
        limit: usize,
    },
    /// SSE 元数据字段包含非法 UTF-8。
    #[error("invalid utf-8 in sse stream: {0}")]
    Utf8(#[from] Utf8Error),
}

/// 单条完整闭合的 SSE 事件帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// 零拷贝或拼接后的 `data:` 字节载荷（多行以 `\n` 连接）。
    pub data: Bytes,
    /// SSE `event:` 字段值；缺省或 `"message"` 时规范化为 `None`。
    pub event: Option<String>,
    /// 最近一条合法 `id:` 字段值（不含 `\0`，跨事件持久保持）。
    pub id: Option<Arc<str>>,
    /// 最近一条合法 `retry:` 重连间隔毫秒数。
    pub retry: Option<u64>,
}

impl SseEvent {
    /// 返回规范化事件名称切片（缺省返回 `"message"`）。
    #[must_use]
    pub fn event_name(&self) -> &str {
        self.event.as_deref().unwrap_or(DEFAULT_EVENT_NAME)
    }

    /// 零拷贝借用为 UTF-8 字符串切片。
    pub fn data_str(&self) -> Result<&str, Utf8Error> {
        str::from_utf8(&self.data)
    }
}

#[derive(Debug, Default)]
enum DataAcc {
    #[default]
    Empty,
    Single(Bytes),
    Multi(BytesMut),
}

impl DataAcc {
    #[cfg(test)]
    fn len(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::Single(bytes) => Some(bytes.len()),
            Self::Multi(buf) => Some(buf.len()),
        }
    }

    fn push<E>(&mut self, value: Bytes) -> Result<(), SseError<E>> {
        match self {
            Self::Empty => {
                if value.len() > MAX_EVENT_DATA {
                    return Err(SseError::BufferOverflow {
                        limit: MAX_EVENT_DATA,
                    });
                }
                *self = Self::Single(value);
            }
            Self::Single(first) => {
                let new_len = first
                    .len()
                    .checked_add(1)
                    .and_then(|len| len.checked_add(value.len()))
                    .ok_or(SseError::BufferOverflow {
                        limit: MAX_EVENT_DATA,
                    })?;
                if new_len > MAX_EVENT_DATA {
                    return Err(SseError::BufferOverflow {
                        limit: MAX_EVENT_DATA,
                    });
                }
                let mut combined = BytesMut::with_capacity(new_len);
                combined.extend_from_slice(first);
                combined.extend_from_slice(b"\n");
                combined.extend_from_slice(&value);
                *self = Self::Multi(combined);
            }
            Self::Multi(buf) => {
                let new_len = buf
                    .len()
                    .checked_add(1)
                    .and_then(|len| len.checked_add(value.len()))
                    .ok_or(SseError::BufferOverflow {
                        limit: MAX_EVENT_DATA,
                    })?;
                if new_len > MAX_EVENT_DATA {
                    return Err(SseError::BufferOverflow {
                        limit: MAX_EVENT_DATA,
                    });
                }
                buf.extend_from_slice(b"\n");
                buf.extend_from_slice(&value);
            }
        }
        Ok(())
    }

    fn take(&mut self) -> Option<Bytes> {
        match mem::take(self) {
            Self::Empty => None,
            Self::Single(bytes) => Some(bytes),
            Self::Multi(buf) => Some(buf.freeze()),
        }
    }

    fn clear(&mut self) {
        *self = Self::Empty;
    }
}

#[derive(Debug)]
struct Accumulator {
    data: DataAcc,
    event: Option<String>,
    last_event_id: Option<Arc<str>>,
    retry: Option<u64>,
}

impl Accumulator {
    const fn new() -> Self {
        Self {
            data: DataAcc::Empty,
            event: None,
            last_event_id: None,
            retry: None,
        }
    }

    fn take(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        let data = self.data.take()?;
        Some(SseEvent {
            data,
            event,
            id: self.last_event_id.as_ref().map(Arc::clone),
            retry: self.retry,
        })
    }

    fn push_data<E>(&mut self, value: Bytes) -> Result<(), SseError<E>> {
        self.data.push(value)
    }

    fn discard_pending_event(&mut self) {
        self.data.clear();
        self.event = None;
    }
}

pin_project! {
    /// 拉取式零拷贝有界 SSE 流适配器（单请求任务独占，无锁）。
    pub struct SseStream<S> {
        #[pin]
        inner: S,
        incoming: Bytes,
        buf: BytesMut,
        acc: Accumulator,
        at_stream_start: bool,
        eof: bool,
        done: bool,
    }
}

impl<S, E> SseStream<S>
where
    S: Stream<Item = Result<Bytes, E>>,
{
    /// 包装底层 `Bytes` 流构造有界零拷贝 SSE 流。
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self {
            inner: stream,
            incoming: Bytes::new(),
            buf: BytesMut::new(),
            acc: Accumulator::new(),
            at_stream_start: true,
            eof: false,
            done: false,
        }
    }

    fn process_line(acc: &mut Accumulator, line: Bytes) -> Result<Option<SseEvent>, SseError<E>> {
        if line.is_empty() {
            return Ok(acc.take());
        }

        if line.first() == Some(&b':') {
            return Ok(None);
        }

        let (field_len, val_start) = match line.iter().position(|&b| b == b':') {
            Some(pos) => {
                let after = pos + 1;
                let start = if line.get(after) == Some(&b' ') {
                    after + 1
                } else {
                    after
                };
                (pos, start)
            }
            None => (line.len(), line.len()),
        };

        let field_bytes = line.get(..field_len).unwrap_or(&[]);
        let val_bytes = line.get(val_start..).unwrap_or(&[]);

        match field_bytes {
            b"data" => acc.push_data(line.slice(val_start..))?,
            b"event" => {
                if val_bytes.is_empty() || val_bytes == DEFAULT_EVENT_NAME.as_bytes() {
                    acc.event = None;
                } else {
                    let value = str::from_utf8(val_bytes)?;
                    acc.event = Some(value.to_owned());
                }
            }
            b"id" => {
                if !val_bytes.contains(&0) {
                    let value = str::from_utf8(val_bytes)?;
                    acc.last_event_id = Some(Arc::<str>::from(value));
                }
            }
            b"retry" => {
                if let Some(ms) = parse_ascii_u64(val_bytes) {
                    acc.retry = Some(ms);
                }
            }
            unknown => {
                tracing::trace!(
                    field = %String::from_utf8_lossy(unknown),
                    "sse unknown field ignored per spec"
                );
            }
        }

        Ok(None)
    }

    fn line_end(buf: &[u8], eof: bool) -> Option<(usize, usize)> {
        let pos = buf.iter().position(|&b| b == b'\n' || b == b'\r')?;
        match buf.get(pos) {
            Some(b'\n') => Some((pos, 1)),
            Some(b'\r') => match buf.get(pos + 1) {
                Some(b'\n') => Some((pos, 2)),
                Some(_) => Some((pos, 1)),
                None if eof => Some((pos, 1)),
                None => None,
            },
            _ => None,
        }
    }

    fn pending_line_len(buf: &[u8], at_stream_start: bool) -> usize {
        let start = if at_stream_start && buf.starts_with(UTF8_BOM) {
            UTF8_BOM.len()
        } else {
            0
        };
        let end = buf
            .len()
            .saturating_sub(usize::from(buf.last() == Some(&b'\r')));
        end.saturating_sub(start)
    }

    fn strip_leading_bom(line: &mut Bytes, at_stream_start: &mut bool) {
        if *at_stream_start {
            *at_stream_start = false;
            if line.starts_with(UTF8_BOM) {
                line.advance(UTF8_BOM.len());
            }
        }
    }

    fn drain_incoming(
        acc: &mut Accumulator,
        incoming: &mut Bytes,
        buf: &mut BytesMut,
        at_stream_start: &mut bool,
        eof: bool,
    ) -> Result<Option<SseEvent>, SseError<E>> {
        loop {
            let Some((line_len, terminator_len)) = Self::line_end(incoming, eof) else {
                if Self::pending_line_len(incoming, *at_stream_start) > MAX_BUFFER {
                    return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
                }
                if !incoming.is_empty() {
                    buf.extend_from_slice(incoming);
                    incoming.clear();
                }
                return Ok(None);
            };

            let raw = incoming.split_to(line_len + terminator_len);
            let mut line = raw.slice(..line_len);
            Self::strip_leading_bom(&mut line, at_stream_start);

            if line.len() > MAX_BUFFER {
                return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
            }

            if let Some(event) = Self::process_line(acc, line)? {
                return Ok(Some(event));
            }
        }
    }

    fn drain_buffer(
        acc: &mut Accumulator,
        buf: &mut BytesMut,
        at_stream_start: &mut bool,
        eof: bool,
    ) -> Result<Option<SseEvent>, SseError<E>> {
        loop {
            let Some((line_len, terminator_len)) = Self::line_end(buf, eof) else {
                if Self::pending_line_len(buf, *at_stream_start) > MAX_BUFFER {
                    return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
                }
                return Ok(None);
            };

            let raw = buf.split_to(line_len + terminator_len).freeze();
            let mut line = raw.slice(..line_len);
            Self::strip_leading_bom(&mut line, at_stream_start);

            if line.len() > MAX_BUFFER {
                return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
            }

            if let Some(event) = Self::process_line(acc, line)? {
                return Ok(Some(event));
            }
        }
    }
}

impl<S, E> Stream for SseStream<S>
where
    S: Stream<Item = Result<Bytes, E>>,
{
    type Item = Result<SseEvent, SseError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        if *this.done {
            return Poll::Ready(None);
        }

        loop {
            if !this.incoming.is_empty() {
                match Self::drain_incoming(
                    this.acc,
                    this.incoming,
                    this.buf,
                    this.at_stream_start,
                    *this.eof,
                ) {
                    Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
                    Ok(None) => {}
                    Err(err) => {
                        *this.done = true;
                        return Poll::Ready(Some(Err(err)));
                    }
                }
            }

            if !this.buf.is_empty() {
                match Self::drain_buffer(this.acc, this.buf, this.at_stream_start, *this.eof) {
                    Ok(Some(event)) => return Poll::Ready(Some(Ok(event))),
                    Ok(None) => {}
                    Err(err) => {
                        *this.done = true;
                        return Poll::Ready(Some(Err(err)));
                    }
                }
            }

            if *this.eof {
                this.incoming.clear();
                this.buf.clear();
                this.acc.discard_pending_event();
                *this.done = true;
                return Poll::Ready(None);
            }

            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,

                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if this.buf.is_empty() {
                        *this.incoming = chunk;
                    } else {
                        this.buf.extend_from_slice(&chunk);
                    }
                }

                Poll::Ready(Some(Err(err))) => {
                    *this.done = true;
                    return Poll::Ready(Some(Err(SseError::Transport(err))));
                }

                Poll::Ready(None) => {
                    *this.eof = true;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "sse_tests.rs"]
mod tests;
