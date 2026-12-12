//! 在原文上校验单个 JSON 值。容器使用定长栈，数字只校验词法。

use std::cmp::Ordering;
use std::iter;

use thiserror::Error;

use crate::scan::Scanner;

/// 最多同时打开的对象和数组数量，空容器也占一层。
pub const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Error)]
#[error("JSON 字节 {offset} 处{kind}")]
pub struct JsonError {
    /// 从零开始的字节偏移，输入截断时等于原文长度。
    pub offset: usize,
    pub kind: JsonErrorKind,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Error)]
pub enum JsonErrorKind {
    #[error("需要一个值")]
    ExpectedValue,
    #[error("需要对象")]
    ExpectedObject,
    #[error("需要字符串键")]
    ExpectedKey,
    #[error("缺少冒号")]
    ExpectedColon,
    #[error("缺少逗号或结束括号")]
    ExpectedDelimiter,
    #[error("字面量无效")]
    InvalidLiteral,
    #[error("数字无效")]
    InvalidNumber,
    #[error("字符串未闭合")]
    UnterminatedString,
    #[error("控制字符未转义")]
    ControlCharacter,
    #[error("转义无效")]
    InvalidEscape,
    #[error("Unicode 代理项未配对")]
    UnpairedSurrogate,
    #[error("超出容器深度上限 {MAX_JSON_DEPTH}")]
    DepthLimit,
    #[error("根值后有多余内容")]
    TrailingCharacters,
}

impl JsonErrorKind {
    fn at(self, offset: usize) -> JsonError {
        JsonError { offset, kind: self }
    }
}

/// JSON 语法只允许空格、制表符、回车和换行作为分隔空白。
#[must_use]
pub const fn is_json_whitespace(byte: u8) -> bool {
    byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n'
}

/// 检查一个完整的 JSON 值，接受两端的 JSON 空白，拒绝孤立的 UTF-16 代理项。
pub fn validate_json(raw: &str) -> Result<(), JsonError> {
    let mut cursor = Cursor::new(raw);
    cursor.skip_value()?;
    cursor.finish()
}

/// 只需决定能否原样使用输入时的布尔判定。
#[must_use]
pub fn is_valid_json(raw: &str) -> bool {
    validate_json(raw).is_ok()
}

/// 工具参数只要求顶层是对象时，无需读取任何 Schema 关键字。
pub fn validate_raw_json_object(raw: &str) -> Result<(), JsonError> {
    let mut cursor = Cursor::new(raw);
    let start = cursor.pos;
    let object = cursor.peek() == Some(b'{');
    cursor.skip_value()?;
    cursor.finish()?;
    if !object {
        return Err(JsonErrorKind::ExpectedObject.at(start));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Cursor<'a> {
    source: &'a str,
    scan: Scanner,
    pub(crate) pos: usize,
    depth: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        let mut cursor = Self {
            source,
            scan: Scanner::detect(),
            pos: 0,
            depth: 0,
        };
        cursor.whitespace();
        cursor
    }

    #[inline]
    pub(crate) fn peek(&self) -> Option<u8> {
        self.source.as_bytes().get(self.pos).copied()
    }

    #[inline]
    fn whitespace(&mut self) {
        while self.peek().is_some_and(is_json_whitespace) {
            self.pos += 1;
        }
    }

    pub(crate) fn finish(mut self) -> Result<(), JsonError> {
        self.whitespace();
        if self.pos != self.source.len() {
            return Err(JsonErrorKind::TrailingCharacters.at(self.pos));
        }
        Ok(())
    }

    /// 进入已识别的容器，返回是否有第一个成员。
    pub(crate) fn open(&mut self, close: u8) -> Result<bool, JsonError> {
        if self.depth == MAX_JSON_DEPTH {
            return Err(JsonErrorKind::DepthLimit.at(self.pos));
        }
        self.pos += 1;
        self.whitespace();
        if self.peek() == Some(close) {
            self.pos += 1;
            return Ok(false);
        }
        self.depth += 1;
        Ok(true)
    }

    /// 逗号后必须再读一个成员，只有 open 允许直接遇到空容器的结束符。
    pub(crate) fn more(&mut self, close: u8) -> Result<bool, JsonError> {
        self.whitespace();
        let next = self.peek();
        if next == Some(close) {
            self.pos += 1;
            self.depth -= 1;
            return Ok(false);
        }
        if next != Some(b',') {
            return Err(JsonErrorKind::ExpectedDelimiter.at(self.pos));
        }
        self.pos += 1;
        self.whitespace();
        Ok(true)
    }

    pub(crate) fn key(&mut self) -> Result<JsonString<'a>, JsonError> {
        if self.peek() != Some(b'"') {
            return Err(JsonErrorKind::ExpectedKey.at(self.pos));
        }
        let key = self.string()?;
        self.whitespace();
        if self.peek() != Some(b':') {
            return Err(JsonErrorKind::ExpectedColon.at(self.pos));
        }
        self.pos += 1;
        self.whitespace();
        Ok(key)
    }

    /// 调用处已识别开引号。扫描只在 ASCII 特殊字符或输入末尾停下。
    pub(crate) fn string(&mut self) -> Result<JsonString<'a>, JsonError> {
        let bytes = self.source.as_bytes();
        self.pos += 1;
        let start = self.pos;
        let mut escaped = false;
        loop {
            self.pos += self.scan.special(&bytes[self.pos..]);
            match self.peek() {
                Some(b'"') => {
                    let text = self
                        .source
                        .get(start..self.pos)
                        .ok_or_else(|| JsonErrorKind::UnterminatedString.at(self.pos))?;
                    self.pos += 1;
                    return Ok(JsonString { text, escaped });
                }
                Some(b'\\') => {
                    escaped = true;
                    self.pos = escape(bytes, self.pos + 1)?.1;
                }
                Some(_) => return Err(JsonErrorKind::ControlCharacter.at(self.pos)),
                None => return Err(JsonErrorKind::UnterminatedString.at(self.pos)),
            }
        }
    }

    fn literal(&mut self, expected: &[u8]) -> Result<(), JsonError> {
        for &byte in expected {
            if self.peek() != Some(byte) {
                return Err(JsonErrorKind::InvalidLiteral.at(self.pos));
            }
            self.pos += 1;
        }
        Ok(())
    }

    fn digits(&mut self) -> Result<(), JsonError> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(JsonErrorKind::InvalidNumber.at(start));
        }
        Ok(())
    }

    fn number(&mut self) -> Result<(), JsonError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        if self.peek() == Some(b'0') {
            self.pos += 1;
            if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(JsonErrorKind::InvalidNumber.at(self.pos));
            }
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            self.digits()?;
        }
        if self.peek() == Some(b'e') || self.peek() == Some(b'E') {
            self.pos += 1;
            if self.peek() == Some(b'+') || self.peek() == Some(b'-') {
                self.pos += 1;
            }
            self.digits()?;
        }
        Ok(())
    }

    /// 从当前深度开始跳过一个完整值，保留外层 Schema 容器的深度。
    pub(crate) fn skip_value(&mut self) -> Result<(), JsonError> {
        let base = self.depth;
        let mut stack = [0; MAX_JSON_DEPTH];
        loop {
            match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    let close = if open == b'{' { b'}' } else { b']' };
                    if self.open(close)? {
                        stack[self.depth - 1] = close;
                        if open == b'{' {
                            self.key()?;
                        }
                        continue;
                    }
                }
                Some(b'"') => {
                    self.string()?;
                }
                Some(b't') => self.literal(b"true")?,
                Some(b'f') => self.literal(b"false")?,
                Some(b'n') => self.literal(b"null")?,
                Some(b'-' | b'0'..=b'9') => self.number()?,
                Some(_) | None => return Err(JsonErrorKind::ExpectedValue.at(self.pos)),
            }
            while self.depth > base {
                let close = stack[self.depth - 1];
                if self.more(close)? {
                    if close == b'}' {
                        self.key()?;
                    }
                    break;
                }
            }
            if self.depth == base {
                return Ok(());
            }
        }
    }
}

fn hex4(bytes: &[u8], start: usize) -> Result<u32, JsonError> {
    let mut value = 0;
    for index in start..start + 4 {
        let digit = bytes
            .get(index)
            .and_then(|&b| char::from(b).to_digit(16))
            .ok_or_else(|| JsonErrorKind::InvalidEscape.at(index))?;
        value = value * 16 + digit;
    }
    Ok(value)
}

/// 语法校验和 Schema 键比较共用同一套转义与代理对解码规则。
fn escape(bytes: &[u8], pos: usize) -> Result<(char, usize), JsonError> {
    let ch = match bytes.get(pos) {
        Some(b'"') => '"',
        Some(b'\\') => '\\',
        Some(b'/') => '/',
        Some(b'b') => '\u{8}',
        Some(b'f') => '\u{c}',
        Some(b'n') => '\n',
        Some(b'r') => '\r',
        Some(b't') => '\t',
        Some(b'u') => {
            let high = hex4(bytes, pos + 1)?;
            let mut end = pos + 5;
            let code = if (0xd800..=0xdbff).contains(&high) {
                if bytes.get(end) != Some(&b'\\') {
                    return Err(JsonErrorKind::UnpairedSurrogate.at(end));
                }
                if bytes.get(end + 1) != Some(&b'u') {
                    return Err(JsonErrorKind::UnpairedSurrogate.at(end + 1));
                }
                let low = hex4(bytes, end + 2)?;
                if !(0xdc00..=0xdfff).contains(&low) {
                    return Err(JsonErrorKind::UnpairedSurrogate.at(end + 2));
                }
                end += 6;
                0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
            } else {
                high
            };
            let scalar =
                char::from_u32(code).ok_or_else(|| JsonErrorKind::UnpairedSurrogate.at(pos + 1))?;
            return Ok((scalar, end));
        }
        Some(_) | None => return Err(JsonErrorKind::InvalidEscape.at(pos)),
    };
    Ok((ch, pos + 1))
}

/// 只借用引号内的原文，遇到转义时再按 Unicode 标量比较。
#[derive(Clone, Copy)]
pub(crate) struct JsonString<'a> {
    text: &'a str,
    escaped: bool,
}

impl<'a> JsonString<'a> {
    pub(crate) fn plain(text: &'a str) -> Self {
        Self {
            text,
            escaped: false,
        }
    }

    pub(crate) fn chars(self) -> impl Iterator<Item = Result<char, JsonError>> + 'a {
        let mut chars = self.text.char_indices();
        iter::from_fn(move || {
            let (index, ch) = chars.next()?;
            if !self.escaped || ch != '\\' {
                return Some(Ok(ch));
            }
            Some(
                escape(self.text.as_bytes(), index + 1).map(|(decoded, end)| {
                    // 反斜杠已消费，后续转义序列只含 ASCII 字符。
                    let _last = chars.nth(end - index - 2);
                    decoded
                }),
            )
        })
    }

    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        if self.escaped || other.escaped {
            self.chars().cmp(other.chars())
        } else {
            self.text.cmp(other.text)
        }
    }

    /// 方言关键字和格式名均为短 ASCII，超长或非 ASCII 名称不可能命中。
    pub(crate) fn keyword<'b>(self, buf: &'b mut [u8]) -> Result<Option<&'b str>, JsonError>
    where
        'a: 'b,
    {
        if !self.escaped {
            return Ok(Some(self.text));
        }
        let mut len = 0;
        for ch in self.chars() {
            let ch = ch?;
            if !ch.is_ascii() || len == buf.len() {
                return Ok(None);
            }
            buf[len] = ch as u8;
            len += 1;
        }
        // SAFETY: 写入的每个字节均已通过 is_ascii。
        Ok(Some(unsafe { str::from_utf8_unchecked(&buf[..len]) }))
    }
}

impl PartialEq for JsonString<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.compare(other) == Ordering::Equal
    }
}
