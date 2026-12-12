//! 向字节缓冲区或外部流输出紧凑 JSON。嵌套值复用同一写入目标和字符串扫描器。

use std::fmt::{self, Display, Write};
use std::io;

use itoa::Buffer as Integer;
use serde::ser::{
    Error as SerError, Serialize, SerializeMap, SerializeSeq, SerializeStruct,
    SerializeStructVariant, SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
    Serializer,
};
use serde_json::Error;
use zmij::Buffer as Float;

use crate::fast_json::validate_json;
use crate::format::write_escaped;
use crate::scan::Scanner;

// serde_json 的 RawValue 以同名的单字段结构传递原文。
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

// 仅供已校验的原文使用。外部 Serde 写入器收到此标记后会直接输出原文。
pub(super) fn serialize_validated_raw<S: Serializer>(
    raw: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let mut fields = serializer.serialize_struct(RAW_VALUE_TOKEN, 1)?;
    fields.serialize_field(RAW_VALUE_TOKEN, raw)?;
    fields.end()
}

/// 将一个可序列化的值写入新缓冲区。
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    value.serialize(&mut FastJsonSerializer::new(&mut out))?;
    Ok(out)
}

/// 直接写入外部流。写入失败时保留原始 I/O 错误，已经写出的字节由流的所有者管理。
pub fn to_writer<W: io::Write, T: Serialize + ?Sized>(writer: W, value: &T) -> Result<(), Error> {
    value.serialize(&mut FastJsonSerializer {
        out: &mut Stream(writer),
        scan: Scanner::detect(),
        position: Position::Value,
    })
}

struct Append<'a> {
    out: &'a mut Vec<u8>,
    keep: usize,
}

impl Drop for Append<'_> {
    fn drop(&mut self) {
        self.out.truncate(self.keep);
    }
}

/// 追加一个 JSON 值。仅在完整写入后提交新长度，返回错误或栈展开时保留原有前缀。
pub fn serialize_into<T: Serialize + ?Sized>(value: &T, out: &mut Vec<u8>) -> Result<(), Error> {
    let mut append = Append {
        keep: out.len(),
        out,
    };
    value.serialize(&mut FastJsonSerializer::new(append.out))?;
    append.keep = append.out.len();
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Value,
    MapKey,
    RawValue,
}

/// 底层 Serde 写入器。直接调用 Serialize::serialize 会即时写入，整值回滚使用 serialize_into。
pub struct FastJsonSerializer<'a, W = Vec<u8>> {
    out: &'a mut W,
    scan: Scanner,
    position: Position,
}

impl<'a> FastJsonSerializer<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            scan: Scanner::detect(),
            position: Position::Value,
        }
    }
}

impl<W> FastJsonSerializer<'_, W> {
    #[inline]
    fn at(&mut self, position: Position) -> FastJsonSerializer<'_, W> {
        FastJsonSerializer {
            out: self.out,
            scan: self.scan,
            position,
        }
    }

    fn require_value(&self) -> Result<(), Error> {
        match self.position {
            Position::Value => Ok(()),
            Position::MapKey => Err(Error::custom("JSON 对象键必须能表示为字符串")),
            Position::RawValue => Err(raw_type_error()),
        }
    }

    #[inline]
    fn scalar(&mut self, text: &str) -> Result<(), Error>
    where
        W: Output,
    {
        match self.position {
            Position::Value => self.out.bytes(text.as_bytes())?,
            Position::MapKey => {
                self.out.byte(b'"')?;
                self.out.bytes(text.as_bytes())?;
                self.out.byte(b'"')?;
            }
            Position::RawValue => return Err(raw_type_error()),
        }
        Ok(())
    }

    #[inline]
    fn quoted(&mut self, text: &str) -> Result<(), Error>
    where
        W: Output,
    {
        self.out.open_string(text.len())?;
        self.out.escaped(text, self.scan)?;
        self.out.byte(b'"')
    }

    #[inline]
    fn field_key(&mut self, key: &'static str) -> Result<(), Error>
    where
        W: Output,
    {
        self.quoted(key)?;
        self.out.byte(b':')
    }

    fn begin_variant(&mut self, variant: &'static str) -> Result<(), Error>
    where
        W: Output,
    {
        self.require_value()?;
        self.out.byte(b'{')?;
        self.field_key(variant)
    }
}

fn raw_type_error() -> Error {
    Error::custom("RawValue 必须提供 JSON 原文字符串")
}

// 结构和数值共用一套序列化逻辑。缓冲区可以批量改写空闲空间，外部流逐段写出。
trait Output {
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error>;
    fn byte(&mut self, byte: u8) -> Result<(), Error>;
    fn open_string(&mut self, len: usize) -> Result<(), Error>;
    fn escaped(&mut self, text: &str, scan: Scanner) -> Result<(), Error>;
}

impl Output for Vec<u8> {
    #[inline]
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.extend_from_slice(bytes);
        Ok(())
    }

    #[inline]
    fn byte(&mut self, byte: u8) -> Result<(), Error> {
        self.push(byte);
        Ok(())
    }

    #[inline]
    fn open_string(&mut self, len: usize) -> Result<(), Error> {
        self.reserve(len + 2);
        self.byte(b'"')
    }

    #[inline]
    fn escaped(&mut self, text: &str, scan: Scanner) -> Result<(), Error> {
        #[cfg(target_arch = "x86_64")]
        let text = scan.write_escaped_prefix(self, text);
        write_escaped(&mut VecText(self), text, scan).map_err(Error::custom)
    }
}

struct VecText<'a>(&'a mut Vec<u8>);

impl Write for VecText<'_> {
    #[inline]
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

/// 外部流无法回退或原地扩展，直接写入普通片段和相邻转义序列。
struct Stream<W>(W);

impl<W: io::Write> Output for Stream<W> {
    #[inline]
    fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.0.write_all(bytes).map_err(Error::io)
    }

    #[inline]
    fn byte(&mut self, byte: u8) -> Result<(), Error> {
        self.bytes(&[byte])
    }

    #[inline]
    fn open_string(&mut self, _: usize) -> Result<(), Error> {
        self.byte(b'"')
    }

    fn escaped(&mut self, text: &str, scan: Scanner) -> Result<(), Error> {
        #[cfg(target_arch = "x86_64")]
        let text = scan
            .write_stream_prefix(&mut self.0, text)
            .map_err(Error::io)?;
        if text.is_empty() {
            return Ok(());
        }
        let escaped = fmt::from_fn(|out| write_escaped(out, text, scan));
        self.0
            .write_fmt(format_args!("{escaped}"))
            .map_err(Error::io)
    }
}

/// Display 只返回 fmt::Error，保留底层写入失败的具体原因。
struct EscapeDisplay<'a, W> {
    out: &'a mut W,
    scan: Scanner,
    error: Option<Error>,
}

impl<W: Output> Write for EscapeDisplay<'_, W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.out.escaped(text, self.scan).map_err(|error| {
            self.error = Some(error);
            fmt::Error
        })
    }
}

macro_rules! integers {
    ($($method:ident: $ty:ty),+ $(,)?) => {
        $(
            #[inline]
            fn $method(self, value: $ty) -> Result<(), Error> {
                self.scalar(Integer::new().format(value))
            }
        )+
    };
}

macro_rules! floats {
    ($($method:ident: $ty:ty),+ $(,)?) => {
        $(
            #[inline]
            fn $method(self, value: $ty) -> Result<(), Error> {
                if value.is_finite() {
                    return self.scalar(Float::new().format_finite(value));
                }
                match self.position {
                    Position::Value => self.serialize_unit(),
                    Position::MapKey => Err(Error::custom("JSON 浮点键必须是有限数")),
                    Position::RawValue => Err(raw_type_error()),
                }
            }
        )+
    };
}

impl<'a, W: Output> Serializer for &'a mut FastJsonSerializer<'_, W> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a, W>;
    type SerializeTuple = Compound<'a, W>;
    type SerializeTupleStruct = Compound<'a, W>;
    type SerializeTupleVariant = Compound<'a, W>;
    type SerializeMap = Compound<'a, W>;
    type SerializeStruct = Compound<'a, W>;
    type SerializeStructVariant = Compound<'a, W>;

    integers!(
        serialize_i8: i8, serialize_i16: i16, serialize_i32: i32,
        serialize_i64: i64, serialize_i128: i128,
        serialize_u8: u8, serialize_u16: u16, serialize_u32: u32,
        serialize_u64: u64, serialize_u128: u128,
    );
    floats!(serialize_f32: f32, serialize_f64: f64);

    fn serialize_bool(self, value: bool) -> Result<(), Error> {
        self.scalar(if value { "true" } else { "false" })
    }

    fn serialize_char(self, ch: char) -> Result<(), Error> {
        if self.position == Position::RawValue {
            return Err(raw_type_error());
        }
        self.quoted(ch.encode_utf8(&mut [0; 4]))
    }

    fn serialize_str(self, value: &str) -> Result<(), Error> {
        if self.position == Position::RawValue {
            // 公开的 Serialize 实现也能发出同名标记，校验通过后原样写入。
            validate_json(value).map_err(Error::custom)?;
            return self.out.bytes(value.as_bytes());
        }
        self.quoted(value)
    }

    fn serialize_bytes(self, bytes: &[u8]) -> Result<(), Error> {
        self.require_value()?;
        self.out.byte(b'[')?;
        let mut number = Integer::new();
        for (index, byte) in bytes.iter().enumerate() {
            if index != 0 {
                self.out.byte(b',')?;
            }
            self.out.bytes(number.format(*byte).as_bytes())?;
        }
        self.out.byte(b']')
    }

    fn serialize_none(self) -> Result<(), Error> {
        self.serialize_unit()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Error> {
        if self.position == Position::RawValue {
            return Err(raw_type_error());
        }
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Error> {
        self.require_value()?;
        self.out.bytes(b"null")
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Error> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        if self.position == Position::RawValue {
            return Err(raw_type_error());
        }
        self.quoted(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.begin_variant(variant)?;
        value.serialize(&mut *self)?;
        self.out.byte(b'}')
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        self.require_value()?;
        self.out.byte(b'[')?;
        Ok(Compound::new(self.at(Position::Value)))
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        self.serialize_seq(Some(len))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.begin_variant(variant)?;
        self.serialize_seq(Some(len))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
        self.require_value()?;
        self.out.byte(b'{')?;
        Ok(Compound::new(self.at(Position::Value)))
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        if name == RAW_VALUE_TOKEN {
            self.require_value()?;
            return Ok(Compound::new(self.at(Position::RawValue)));
        }
        self.serialize_map(Some(len))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.begin_variant(variant)?;
        self.serialize_map(Some(len))
    }

    fn collect_str<T: Display + ?Sized>(self, value: &T) -> Result<(), Error> {
        if self.position == Position::RawValue {
            return Err(raw_type_error());
        }
        self.out.byte(b'"')?;
        let mut escaped = EscapeDisplay {
            out: self.out,
            scan: self.scan,
            error: None,
        };
        let result = write!(escaped, "{value}");
        match escaped.error {
            Some(error) => return Err(error),
            None => result.map_err(Error::custom)?,
        }
        self.out.byte(b'"')
    }
}

/// 每层容器独立记录是否需要逗号，子值只借用底层输出。
pub struct Compound<'a, W> {
    ser: FastJsonSerializer<'a, W>,
    first: bool,
}

impl<'a, W> Compound<'a, W> {
    fn new(ser: FastJsonSerializer<'a, W>) -> Self {
        Self { ser, first: true }
    }

    #[inline]
    fn separator(&mut self) -> Result<(), Error>
    where
        W: Output,
    {
        if !self.first {
            self.ser.out.byte(b',')?;
        }
        self.first = false;
        Ok(())
    }

    #[inline]
    fn field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<(), Error>
    where
        W: Output,
    {
        self.separator()?;
        self.ser.field_key(key)?;
        value.serialize(&mut self.ser)
    }
}

macro_rules! sequence {
    ($trait:ident, $method:ident, $end:literal) => {
        impl<W: Output> $trait for Compound<'_, W> {
            type Ok = ();
            type Error = Error;

            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
                self.separator()?;
                value.serialize(&mut self.ser)
            }

            fn end(self) -> Result<(), Error> {
                self.ser.out.bytes($end)
            }
        }
    };
}

sequence!(SerializeSeq, serialize_element, b"]");
sequence!(SerializeTuple, serialize_element, b"]");
sequence!(SerializeTupleStruct, serialize_field, b"]");
sequence!(SerializeTupleVariant, serialize_field, b"]}");

impl<W: Output> SerializeMap for Compound<'_, W> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
        self.separator()?;
        key.serialize(&mut self.ser.at(Position::MapKey))
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.ser.out.byte(b':')?;
        value.serialize(&mut self.ser)
    }

    fn end(self) -> Result<(), Error> {
        self.ser.out.byte(b'}')
    }
}

impl<W: Output> SerializeStruct for Compound<'_, W> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        if self.ser.position == Position::RawValue {
            if key != RAW_VALUE_TOKEN || !self.first {
                return Err(Error::custom("RawValue 只能包含一个原文字段"));
            }
            self.first = false;
            return value.serialize(&mut self.ser);
        }
        self.field(key, value)
    }

    fn end(self) -> Result<(), Error> {
        if self.ser.position == Position::RawValue {
            if self.first {
                return Err(Error::custom("RawValue 缺少原文字段"));
            }
            return Ok(());
        }
        self.ser.out.byte(b'}')
    }
}

impl<W: Output> SerializeStructVariant for Compound<'_, W> {
    type Ok = ();
    type Error = Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.field(key, value)
    }

    fn end(self) -> Result<(), Error> {
        self.ser.out.bytes(b"}}")
    }
}
