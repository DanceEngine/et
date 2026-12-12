//! Messages 文档的 data URL 正文。纯文本先还原 URL 字节，再按声明解码 Base64。

use std::fmt::{self, Display, Formatter};

use serde::{Serialize, Serializer};

pub(super) enum DocumentData<'a> {
    Raw(&'a str),
    Escaped(&'a str),
    Base64Text(&'a str),
}

impl<'a> DocumentData<'a> {
    pub(super) fn from_url(body: &'a str, decode_base64: bool) -> Option<Self> {
        if body.is_empty() {
            return None;
        }
        let data = if decode_base64 {
            Self::Base64Text(body)
        } else if body.contains('%') {
            Self::Escaped(body)
        } else {
            return Some(Self::Raw(body));
        };
        // 预扫与写入使用同一解码规则，不能让无效附件生成空消息或中断相邻正文。
        data.write_decoded(None).is_ok().then_some(data)
    }

    fn write_decoded(&self, mut output: Option<&mut Formatter<'_>>) -> fmt::Result {
        let (body, decode_base64) = match self {
            Self::Raw(text) => return write_chunk(text.as_bytes(), output),
            Self::Escaped(body) => (body, false),
            Self::Base64Text(body) => (body, true),
        };
        let mut bytes = body.as_bytes();
        let mut bits = 0;
        let mut pending = 0u16;
        let mut padding = 0;
        // 以完整 UTF-8 字符为边界分段直写，不按整个附件大小分配解码缓冲区。
        let mut chunk = [0u8; 512];
        let mut len = 0;
        while let Some(byte) = next_url_byte(&mut bytes) {
            let decoded = if decode_base64 {
                let digit = match byte {
                    b'A'..=b'Z' => byte - b'A',
                    b'a'..=b'z' => byte - b'a' + 26,
                    b'0'..=b'9' => byte - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    b'=' => {
                        padding += 1;
                        if padding > 2 {
                            return Err(fmt::Error);
                        }
                        continue;
                    }
                    b if b.is_ascii_whitespace() => continue,
                    _ => return Err(fmt::Error),
                };
                if padding != 0 {
                    return Err(fmt::Error);
                }
                pending = (pending << 6) | u16::from(digit);
                bits += 6;
                if bits < 8 {
                    continue;
                }
                bits -= 8;
                (pending >> bits) as u8
            } else {
                byte
            };
            if len >= chunk.len() - 3 && decoded & 0xc0 != 0x80 {
                write_chunk(&chunk[..len], output.as_deref_mut())?;
                len = 0;
            }
            *chunk.get_mut(len).ok_or(fmt::Error)? = decoded;
            len += 1;
        }
        // 无填充的最后一组允许 2 或 3 个字符。出现填充时，数量必须与余位对应。
        if len == 0 || bits == 6 || (padding != 0 && bits != padding * 2) {
            return Err(fmt::Error);
        }
        write_chunk(&chunk[..len], output)
    }
}

fn write_chunk(bytes: &[u8], output: Option<&mut Formatter<'_>>) -> fmt::Result {
    let text = str::from_utf8(bytes).map_err(|_invalid_utf8| fmt::Error)?;
    match output {
        Some(writer) => writer.write_str(text),
        None => Ok(()),
    }
}

// data URL 不采用表单编码，正文中的 '+' 必须原样保留。
fn next_url_byte(bytes: &mut &[u8]) -> Option<u8> {
    let (&first, rest) = bytes.split_first()?;
    *bytes = rest;
    if first != b'%' {
        return Some(first);
    }
    let Some(([hi, lo], tail)) = rest.split_first_chunk::<2>() else {
        return Some(first);
    };
    let (Some(a), Some(b)) = (char::from(*hi).to_digit(16), char::from(*lo).to_digit(16)) else {
        return Some(first);
    };
    *bytes = tail;
    Some(((a << 4) | b) as u8)
}

impl Display for DocumentData<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.write_decoded(Some(f))
    }
}

impl Serialize for DocumentData<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(text) => serializer.serialize_str(text),
            Self::Escaped(_) | Self::Base64Text(_) => serializer.collect_str(self),
        }
    }
}
