//! 零拷贝有界 SSE 流适配器（`SseStream<S>`）。

use std::pin::Pin;
use std::str::{self, Utf8Error};
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Buf, Bytes, BytesMut};
use futures::Stream;
use pin_project_lite::pin_project;
use thiserror::Error;

use crate::endpoint::error_detail;
use crate::error::TransportError;

pub const MAX_BUFFER: usize = 10 * 1024 * 1024;
pub const MAX_EVENT_DATA: usize = MAX_BUFFER;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
const DEFAULT_EVENT_NAME: &str = "message";
const LINE_LOOKAHEAD_SLACK: usize = 4;

#[inline]
fn find_newline(haystack: &[u8]) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const LF: u64 = 0x0A0A_0A0A_0A0A_0A0A;
    const CR: u64 = 0x0D0D_0D0D_0D0D_0D0D;
    let mut off = 0;
    let (chunks, rem) = haystack.as_chunks::<8>();
    for &arr in chunks {
        let w = u64::from_le_bytes(arr);
        let (lf, cr) = (w ^ LF, w ^ CR);
        let hits = ((lf.wrapping_sub(LO) & !lf) | (cr.wrapping_sub(LO) & !cr)) & HI;
        if hits != 0 {
            return Some(off + (hits.trailing_zeros() as usize >> 3));
        }
        off += 8;
    }
    rem.iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .map(|p| off + p)
}

fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(acc)
}

#[derive(Debug, Error)]
pub enum SseError<E = reqwest::Error> {
    #[error("sse transport error: {0}")]
    Transport(E),
    #[error("sse buffer exceeded {limit} byte limit")]
    BufferOverflow { limit: usize },
    #[error("invalid utf-8 in sse stream: {0}")]
    Utf8(#[from] Utf8Error),
}

impl SseError<reqwest::Error> {
    pub(crate) fn into_transport_error(self, frames_delivered: u64) -> TransportError {
        match self {
            Self::Transport(e) => TransportError::StreamBroken {
                frames_delivered,
                detail: error_detail(&e),
            },
            Self::BufferOverflow { limit } => TransportError::BufferOverflow { limit },
            Self::Utf8(e) => TransportError::ProtocolDecode {
                detail: format!("invalid UTF-8 in SSE stream: {e}"),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub data: Bytes,
    pub event: Option<String>,
    pub id: Option<Arc<str>>,
    pub retry: Option<u64>,
}

impl SseEvent {
    #[must_use]
    pub fn event_name(&self) -> &str {
        match self.event.as_deref() {
            Some(name) => name,
            None => DEFAULT_EVENT_NAME,
        }
    }

    pub fn data_str(&self) -> Result<&str, Utf8Error> {
        str::from_utf8(&self.data)
    }
}

#[derive(Debug)]
enum DataBuf {
    Single(Bytes),
    Multi(BytesMut),
}

#[derive(Debug)]
struct DataAcc(Option<DataBuf>);

impl DataAcc {
    const fn new() -> Self {
        Self(None)
    }

    fn push<E>(&mut self, value: Bytes) -> Result<(), SseError<E>> {
        let cur = match &self.0 {
            None => 0,
            Some(DataBuf::Single(s)) => s.len(),
            Some(DataBuf::Multi(m)) => m.len(),
        };
        let new_len = cur
            .checked_add(usize::from(self.0.is_some()))
            .and_then(|n| n.checked_add(value.len()))
            .filter(|&n| n <= MAX_EVENT_DATA)
            .ok_or(SseError::BufferOverflow {
                limit: MAX_EVENT_DATA,
            })?;
        match &mut self.0 {
            None => self.0 = Some(DataBuf::Single(value)),
            Some(DataBuf::Single(first)) => {
                let mut combined = BytesMut::with_capacity(new_len);
                combined.extend_from_slice(first);
                combined.extend_from_slice(b"\n");
                combined.extend_from_slice(&value);
                self.0 = Some(DataBuf::Multi(combined));
            }
            Some(DataBuf::Multi(buf)) => {
                buf.extend_from_slice(b"\n");
                buf.extend_from_slice(&value);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> Option<usize> {
        match &self.0 {
            None => None,
            Some(DataBuf::Single(s)) => Some(s.len()),
            Some(DataBuf::Multi(m)) => Some(m.len()),
        }
    }

    fn take(&mut self) -> Option<Bytes> {
        self.0.take().map(|b| match b {
            DataBuf::Single(s) => s,
            DataBuf::Multi(m) => m.freeze(),
        })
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
            data: DataAcc::new(),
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

    fn discard_pending(&mut self) {
        self.data.0 = None;
        self.event = None;
    }
}

pin_project! {
    /// 拉取式零拷贝有界 SSE 流适配器（单请求独占，无锁）。
    pub struct SseStream<S> {
        #[pin]
        inner: S,
        incoming: Bytes,
        buf: BytesMut,
        buf_scanned: usize,
        acc: Accumulator,
        at_stream_start: bool,
        eof: bool,
        done: bool,
    }
}

impl<S: Stream<Item = Result<Bytes, E>>, E> SseStream<S> {
    #[must_use]
    pub fn new(stream: S) -> Self {
        Self {
            inner: stream,
            incoming: Bytes::new(),
            buf: BytesMut::new(),
            buf_scanned: 0,
            acc: Accumulator::new(),
            at_stream_start: true,
            eof: false,
            done: false,
        }
    }

    fn line_end_from(buf: &[u8], start: usize, eof: bool) -> Option<(usize, usize)> {
        let tail = buf.get(start..)?;
        let pos = start + find_newline(tail)?;
        match buf.get(pos) {
            Some(b'\n') => Some((pos, 1)),
            Some(b'\r') => match buf.get(pos + 1) {
                Some(b'\n') => Some((pos, 2)),
                Some(_) => Some((pos, 1)),
                None if eof => Some((pos, 1)),
                None => None,
            },
            Some(_) | None => None,
        }
    }

    fn pending_line_len(buf: &[u8], at_start: bool) -> usize {
        let start = if at_start && buf.starts_with(UTF8_BOM) {
            UTF8_BOM.len()
        } else {
            0
        };
        buf.len()
            .saturating_sub(usize::from(buf.last() == Some(&b'\r')))
            .saturating_sub(start)
    }

    fn emit_line(
        acc: &mut Accumulator,
        mut line: Bytes,
        at_start: &mut bool,
    ) -> Result<Option<SseEvent>, SseError<E>> {
        if *at_start {
            *at_start = false;
            if line.starts_with(UTF8_BOM) {
                line.advance(UTF8_BOM.len());
            }
        }
        if line.len() > MAX_BUFFER {
            return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
        }
        if line.is_empty() {
            return Ok(acc.take());
        }
        if line.first() == Some(&b':') {
            return Ok(None);
        }
        let (field_len, val_start) = match line.iter().position(|&b| b == b':') {
            Some(p) => (p, p + 1 + usize::from(line.get(p + 1) == Some(&b' '))),
            None => (line.len(), line.len()),
        };
        let field = match line.get(..field_len) {
            Some(slice) => slice,
            None => &[],
        };
        let val = match line.get(val_start..) {
            Some(slice) => slice,
            None => &[],
        };
        match field {
            b"data" => acc.push_data(line.slice(val_start..))?,
            b"event" => {
                acc.event = if val.is_empty() || val == DEFAULT_EVENT_NAME.as_bytes() {
                    None
                } else {
                    Some(str::from_utf8(val)?.to_owned())
                };
            }
            b"id" if !val.contains(&0) => {
                acc.last_event_id = Some(Arc::<str>::from(str::from_utf8(val)?));
            }
            b"id" => {
                // 按 WHATWG SSE 规范忽略含 NUL 字节的 id 字段。
            }
            b"retry" => match parse_ascii_u64(val) {
                Some(ms) => acc.retry = Some(ms),
                None => {
                    // 非纯十进制毫秒值的 retry 按规范忽略。
                }
            },
            unknown => {
                tracing::trace!(
                    field = %String::from_utf8_lossy(unknown),
                    "sse unknown field ignored"
                );
            }
        }
        Ok(None)
    }

    fn drain_buffers(
        acc: &mut Accumulator,
        buf: &mut BytesMut,
        scanned: &mut usize,
        incoming: &mut Bytes,
        at_start: &mut bool,
        eof: bool,
    ) -> Result<Option<SseEvent>, SseError<E>> {
        while !buf.is_empty() {
            let (line_len, term) = match Self::line_end_from(buf, *scanned, eof) {
                Some(found) => found,
                None => {
                    *scanned = buf
                        .len()
                        .saturating_sub(usize::from(buf.last() == Some(&b'\r')));
                    if Self::pending_line_len(buf, *at_start) > MAX_BUFFER {
                        return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
                    }
                    break;
                }
            };
            let raw = buf.split_to(line_len + term).freeze();
            *scanned = 0;
            if let Some(ev) = Self::emit_line(acc, raw.slice(..line_len), at_start)? {
                return Ok(Some(ev));
            }
        }
        while !incoming.is_empty() {
            let probe_end = incoming.len().min(MAX_BUFFER + LINE_LOOKAHEAD_SLACK + 1);
            let probe = match incoming.get(..probe_end) {
                Some(slice) => slice,
                None => &[],
            };
            let (line_len, term) = match Self::line_end_from(probe, 0, eof) {
                Some(found) => found,
                None => {
                    if Self::pending_line_len(incoming, *at_start) > MAX_BUFFER {
                        return Err(SseError::BufferOverflow { limit: MAX_BUFFER });
                    }
                    buf.extend_from_slice(incoming);
                    *scanned = buf
                        .len()
                        .saturating_sub(usize::from(buf.last() == Some(&b'\r')));
                    incoming.clear();
                    break;
                }
            };
            let raw = incoming.split_to(line_len + term);
            if let Some(ev) = Self::emit_line(acc, raw.slice(..line_len), at_start)? {
                return Ok(Some(ev));
            }
        }
        Ok(None)
    }

    fn ingest_chunk(
        acc: &mut Accumulator,
        buf: &mut BytesMut,
        scanned: &mut usize,
        incoming: &mut Bytes,
        at_start: &mut bool,
        mut chunk: Bytes,
    ) -> Result<Option<SseEvent>, SseError<E>> {
        if buf.is_empty() {
            *incoming = chunk;
            return Ok(None);
        }
        if buf.last() == Some(&b'\r') {
            if chunk.first() == Some(&b'\n') {
                buf.extend_from_slice(b"\n");
                chunk.advance(1);
                *incoming = chunk;
                return Ok(None);
            }
            let raw = buf.split().freeze();
            *scanned = 0;
            *incoming = chunk;
            return Self::emit_line(acc, raw.slice(..raw.len().saturating_sub(1)), at_start);
        }
        let budget = (MAX_BUFFER + LINE_LOOKAHEAD_SLACK).saturating_sub(buf.len());
        let probe_end = chunk.len().min(budget.saturating_add(1));
        let probe = match chunk.get(..probe_end) {
            Some(slice) => slice,
            None => &[],
        };
        match find_newline(probe) {
            None if chunk.len() > budget => Err(SseError::BufferOverflow { limit: MAX_BUFFER }),
            None => {
                buf.extend_from_slice(&chunk);
                *scanned = buf.len();
                Ok(None)
            }
            Some(nl) if chunk.get(nl) == Some(&b'\r') && nl + 1 == chunk.len() => {
                buf.extend_from_slice(&chunk);
                *scanned = buf.len().saturating_sub(1);
                Ok(None)
            }
            Some(nl) => {
                let term = if chunk.get(nl) == Some(&b'\r') && chunk.get(nl + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                let prefix = chunk.split_to(nl + term);
                buf.extend_from_slice(&prefix);
                *incoming = chunk;
                Ok(None)
            }
        }
    }
}

impl<S: Stream<Item = Result<Bytes, E>>, E> Stream for SseStream<S> {
    type Item = Result<SseEvent, SseError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.done {
            return Poll::Ready(None);
        }
        loop {
            match Self::drain_buffers(
                this.acc,
                this.buf,
                this.buf_scanned,
                this.incoming,
                this.at_stream_start,
                *this.eof,
            ) {
                Ok(Some(ev)) => return Poll::Ready(Some(Ok(ev))),
                Ok(None) => {}
                Err(err) => {
                    *this.done = true;
                    return Poll::Ready(Some(Err(err)));
                }
            }
            if *this.eof {
                this.incoming.clear();
                this.buf.clear();
                *this.buf_scanned = 0;
                this.acc.discard_pending();
                *this.done = true;
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => continue,
                Poll::Ready(Some(Ok(chunk))) => match Self::ingest_chunk(
                    this.acc,
                    this.buf,
                    this.buf_scanned,
                    this.incoming,
                    this.at_stream_start,
                    chunk,
                ) {
                    Ok(Some(ev)) => return Poll::Ready(Some(Ok(ev))),
                    Ok(None) => {}
                    Err(err) => {
                        *this.done = true;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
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
