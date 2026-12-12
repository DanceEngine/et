//! Serde 字符串和工具参数格式化共用转义规则。每次只向外写完整的 UTF-8 片段。

use std::collections::BTreeMap;
use std::fmt::{self, Write};

use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::fast_json::is_valid_json;
use crate::scan::{Scanner, short_escape};

const HEX: &[u8; 16] = b"0123456789abcdef";
const STACK_CAPACITY: usize = 512;

/// 跳过连续的普通字符，只有引号、反斜杠和 ASCII 控制字符需要改写。
#[inline]
pub(super) fn write_escaped(out: &mut impl Write, mut text: &str, scan: Scanner) -> fmt::Result {
    while !text.is_empty() {
        let offset = scan.special(text.as_bytes());
        let (clean, rest) = text.split_at(offset);
        if !clean.is_empty() {
            out.write_str(clean)?;
        }
        let Some(&byte) = rest.as_bytes().first() else {
            break;
        };
        let digits;
        let escaped = match short_escape(byte) {
            Some(escaped) => escaped,
            None => {
                digits = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 15)],
                ];
                // SAFETY: 固定前缀和十六进制数字均由 ASCII 字节组成。
                unsafe { str::from_utf8_unchecked(&digits) }
            }
        };
        out.write_str(escaped)?;
        text = rest.split_at(1).1;
    }
    Ok(())
}

/// 在调用方的格式化目标上批量写入，减少 collect_str 二次转义时的碎片。
struct StackText<'a> {
    out: &'a mut dyn Write,
    bytes: [u8; STACK_CAPACITY],
    len: usize,
    scan: Scanner,
}

impl Write for StackText<'_> {
    #[inline]
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > STACK_CAPACITY - self.len {
            self.flush()?;
            if text.len() > STACK_CAPACITY {
                return self.out.write_str(text);
            }
        }
        let end = self.len + text.len();
        self.bytes[self.len..end].copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl<'a> StackText<'a> {
    fn new(out: &'a mut dyn Write) -> Self {
        Self {
            out,
            bytes: [0; STACK_CAPACITY],
            len: 0,
            scan: Scanner::detect(),
        }
    }

    fn flush(&mut self) -> fmt::Result {
        if self.len != 0 {
            // SAFETY: write_str 仅追加完整的 &str，len 始终指向最后一个片段的末尾。
            let text = unsafe { str::from_utf8_unchecked(&self.bytes[..self.len]) };
            self.out.write_str(text)?;
            self.len = 0;
        }
        Ok(())
    }

    fn quoted(&mut self, text: &str) -> fmt::Result {
        self.write_str("\"")?;
        let scan = self.scan;
        write_escaped(self, text, scan)?;
        self.write_str("\"")
    }

    fn object<'v>(
        &mut self,
        entries: impl Iterator<Item = (&'v String, &'v Value)>,
    ) -> fmt::Result {
        self.write_str("{")?;
        for (index, (key, value)) in entries.enumerate() {
            if index != 0 {
                self.write_str(",")?;
            }
            self.quoted(key)?;
            self.write_str(":")?;
            self.value(value)?;
        }
        self.write_str("}")
    }

    fn value(&mut self, value: &Value) -> fmt::Result {
        match value {
            Value::Null => self.write_str("null"),
            Value::Bool(flag) => self.write_str(if *flag { "true" } else { "false" }),
            Value::Number(number) => write!(self, "{number}"),
            Value::String(text) => self.quoted(text),
            Value::Array(items) => {
                self.write_str("[")?;
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        self.write_str(",")?;
                    }
                    self.value(item)?;
                }
                self.write_str("]")
            }
            Value::Object(map) => self.object(map.iter()),
        }
    }
}

/// 输出紧凑 JSON，可在 Display::fmt 内直接传入 Formatter。
pub fn fmt_json_value(value: &Value, out: &mut impl Write) -> fmt::Result {
    let mut text = StackText::new(out);
    text.value(value)?;
    text.flush()
}

/// 按有序字段表的迭代顺序输出对象，无需转换成 Value。
pub fn fmt_json_map(map: &BTreeMap<String, Value>, out: &mut impl Write) -> fmt::Result {
    let mut text = StackText::new(out);
    text.object(map.iter())?;
    text.flush()
}

/// 将借用的 JSON 编码成一个字符串字段。原文有效时保留空白、键顺序和数字拼写。
pub enum JsonText<'a> {
    Value {
        value: &'a Value,
        raw: Option<&'a str>,
    },
    Map(&'a BTreeMap<String, Value>),
}

impl Serialize for JsonText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value { raw: Some(raw), .. } if is_valid_json(raw) => {
                serializer.serialize_str(raw)
            }
            Self::Value { value, .. } => {
                serializer.collect_str(&fmt::from_fn(|out| fmt_json_value(value, out)))
            }
            Self::Map(map) => serializer.collect_str(&fmt::from_fn(|out| fmt_json_map(map, out))),
        }
    }
}
