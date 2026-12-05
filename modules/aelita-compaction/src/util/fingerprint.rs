//! 基于 `blake3` 的零堆分配、8 KiB 栈缓冲流式上下文前缀确定性指纹。

use std::fmt::Display;

use aelita_types::basic_types::{ContentBlock, Text, ToolExecOutput, ToolUse};
use aelita_types::context::{
    AssistantItem, ConversationItem, SystemItem, ToolResultItem, UserItem,
};
use aelita_types::prompt::{Prompt, PromptContent};
use blake3::Hasher;
use serde::ser::{
    Error as SerError, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// 32 字节确定性上下文前缀指纹。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PrefixFingerprint(pub [u8; 32]);

const HASH_BUF_SIZE: usize = 8 * 1024;

struct BufferedBlake3 {
    hasher: Hasher,
    buf: [u8; HASH_BUF_SIZE],
    pos: usize,
}

impl BufferedBlake3 {
    #[inline]
    fn new() -> Self {
        Self {
            hasher: Hasher::new(),
            buf: [0_u8; HASH_BUF_SIZE],
            pos: 0,
        }
    }

    #[inline]
    fn flush(&mut self) {
        if self.pos > 0 {
            if let Some(filled) = self.buf.get(..self.pos) {
                self.hasher.update(filled);
            }
            self.pos = 0;
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        if bytes.len() <= self.buf.len().saturating_sub(self.pos) {
            let end = self.pos.saturating_add(bytes.len());
            if let Some(dst) = self.buf.get_mut(self.pos..end) {
                dst.copy_from_slice(bytes);
            }
            self.pos = end;
            return;
        }
        self.flush();
        if bytes.len() >= self.buf.len() {
            self.hasher.update(bytes);
        } else if let Some(dst) = self.buf.get_mut(..bytes.len()) {
            dst.copy_from_slice(bytes);
            self.pos = bytes.len();
        }
    }

    #[inline]
    fn write_u8(&mut self, b: u8) {
        self.write_bytes(&[b]);
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }
    #[inline]
    fn write_i64(&mut self, v: i64) {
        self.write_bytes(&v.to_le_bytes());
    }
    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn write_opt_str(&mut self, opt: Option<&str>) {
        match opt {
            Some(s) => {
                self.write_u8(1);
                self.write_str(s);
            }
            None => self.write_u8(0),
        }
    }

    #[inline]
    fn write_ser(&mut self, v: &impl Serialize) {
        if let Err(err) = v.serialize(Blake3Ser(self)) {
            tracing::warn!(error = %err, "failed to serialize value for prefix fingerprint");
            self.write_u8(0xFE);
        }
    }

    #[inline]
    fn write_opt_ser<T: Serialize>(&mut self, opt: Option<&T>) {
        match opt {
            Some(v) => {
                self.write_u8(1);
                self.write_ser(v);
            }
            None => self.write_u8(0),
        }
    }

    #[inline]
    fn write_text(
        &mut self,
        Text {
            text,
            cache_control,
        }: &Text,
    ) {
        self.write_str(text);
        self.write_opt_ser(cache_control.as_ref());
    }

    fn write_json(&mut self, value: &Value) {
        match value {
            Value::Null => self.write_u8(0x00),
            Value::Bool(b) => self.write_bytes(&[0x01, u8::from(*b)]),
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    self.write_u8(0x02);
                    self.write_u64(u);
                } else if let Some(i) = n.as_i64() {
                    self.write_u8(0x03);
                    self.write_i64(i);
                } else if let Some(f) = n.as_f64() {
                    self.write_u8(0x04);
                    self.write_u64(f.to_bits());
                }
            }
            Value::String(s) => {
                self.write_u8(0x05);
                self.write_str(s);
            }
            Value::Array(arr) => {
                self.write_u8(0x06);
                self.write_u64(arr.len() as u64);
                for v in arr {
                    self.write_json(v);
                }
            }
            Value::Object(map) => {
                self.write_u8(0x07);
                self.write_u64(map.len() as u64);
                for (k, v) in map {
                    self.write_str(k);
                    self.write_json(v);
                }
            }
        }
    }

    #[inline]
    fn finish(mut self) -> PrefixFingerprint {
        self.flush();
        PrefixFingerprint(*self.hasher.finalize().as_bytes())
    }
}

/// 零堆分配计算上下文条目前缀的确定性 `blake3` 指纹。
#[must_use]
pub fn fingerprint_items(items: &[ConversationItem]) -> PrefixFingerprint {
    let mut h = BufferedBlake3::new();
    h.write_bytes(b"aelita-compaction-prefix-v2");
    h.write_u64(items.len() as u64);
    for item in items {
        hash_conversation_item(&mut h, item);
    }
    h.finish()
}

fn hash_conversation_item(h: &mut BufferedBlake3, item: &ConversationItem) {
    match item {
        ConversationItem::System(SystemItem {
            content,
            synthetic_reason,
            cache_control,
        }) => {
            h.write_u8(0);
            h.write_str(content);
            h.write_ser(synthetic_reason);
            h.write_opt_ser(cache_control.as_ref());
        }
        ConversationItem::User(UserItem {
            prompt:
                Prompt {
                    id,
                    source,
                    delivery,
                    created_at,
                    trust,
                    content,
                },
            synthetic_reason,
            input_source,
            cwd_generation,
            prior_turn_interrupt,
            prompt_index,
        }) => {
            h.write_u8(1);
            h.write_bytes(id.into_inner().as_bytes());
            h.write_ser(source);
            h.write_ser(delivery);
            h.write_i64(created_at.into_inner());
            h.write_ser(trust);
            h.write_u64(content.len() as u64);
            for part in content {
                match part {
                    PromptContent::Text(t) => {
                        h.write_u8(0);
                        h.write_text(t);
                    }
                    other => {
                        h.write_u8(1);
                        h.write_ser(other);
                    }
                }
            }
            h.write_ser(synthetic_reason);
            h.write_ser(input_source);
            h.write_opt_ser(cwd_generation.as_ref());
            h.write_opt_ser(prior_turn_interrupt.as_ref());
            h.write_opt_ser(prompt_index.as_ref());
        }
        ConversationItem::Assistant(AssistantItem {
            response_id,
            received_at,
            id,
            model_id,
            reasoning_effort,
            reply_reasoning_effort,
            model_fingerprint,
            phase,
            final_output,
            content,
            messages_content,
            audio,
        }) => {
            h.write_u8(2);
            h.write_bytes(response_id.into_inner().as_bytes());
            h.write_i64(received_at.into_inner());
            h.write_opt_str(id.as_ref().map(|v| v.as_str()));
            h.write_str(model_id.as_str());
            h.write_ser(reasoning_effort);
            h.write_ser(reply_reasoning_effort);
            h.write_opt_str(model_fingerprint.as_ref().map(|v| v.as_str()));
            h.write_opt_ser(phase.as_ref());
            h.write_u8(u8::from(*final_output));
            h.write_u64(content.len() as u64);
            for block in content {
                match block {
                    ContentBlock::Text(t) => {
                        h.write_u8(0);
                        h.write_text(t);
                    }
                    ContentBlock::ToolUse(ToolUse {
                        id,
                        name,
                        input,
                        raw_arguments,
                        cache_control,
                    }) => {
                        h.write_u8(1);
                        h.write_str(id.as_str());
                        h.write_str(name.as_str());
                        h.write_json(&input.0);
                        h.write_opt_str(raw_arguments.as_deref());
                        h.write_opt_ser(cache_control.as_ref());
                    }
                    other => {
                        h.write_u8(2);
                        h.write_ser(other);
                    }
                }
            }
            h.write_opt_ser(messages_content.as_ref());
            h.write_opt_ser(audio.as_ref());
        }
        ConversationItem::ToolResult(ToolResultItem {
            tool_call_id,
            content,
            is_error,
            cache_control,
        }) => {
            h.write_u8(3);
            h.write_str(tool_call_id.as_str());
            h.write_u8(u8::from(*is_error));
            h.write_opt_ser(cache_control.as_ref());
            h.write_u64(content.len() as u64);
            for part in content {
                match part {
                    ToolExecOutput::Text(t) => {
                        h.write_u8(0);
                        h.write_text(t);
                    }
                    other => {
                        h.write_u8(1);
                        h.write_ser(other);
                    }
                }
            }
        }
        other => {
            h.write_u8(4);
            h.write_ser(other);
        }
    }
    h.write_u8(0xFF);
}

#[derive(Debug, Error)]
#[error("{0}")]
struct HashSerError(String);
impl SerError for HashSerError {
    fn custom<T: Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

struct Blake3Ser<'a>(&'a mut BufferedBlake3);

macro_rules! ser_prim {
    ($( $f:ident ($ty:ty) => $t:literal ),+ $(,)?) => {$(
        #[inline] fn $f(self, v: $ty) -> Result<(), HashSerError> { self.0.write_u8($t); self.0.write_bytes(&v.to_le_bytes()); Ok(()) }
    )+};
}

impl Serializer for Blake3Ser<'_> {
    type Ok = ();
    type Error = HashSerError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;
    #[inline]
    fn is_human_readable(&self) -> bool {
        false
    }
    #[inline]
    fn serialize_bool(self, v: bool) -> Result<(), HashSerError> {
        self.0.write_bytes(&[0x10, u8::from(v)]);
        Ok(())
    }
    ser_prim! {
        serialize_i8(i8) => 0x11, serialize_i16(i16) => 0x12, serialize_i32(i32) => 0x13, serialize_i64(i64) => 0x14, serialize_i128(i128) => 0x15,
        serialize_u8(u8) => 0x16, serialize_u16(u16) => 0x17, serialize_u32(u32) => 0x18, serialize_u64(u64) => 0x19, serialize_u128(u128) => 0x1A,
    }
    #[inline]
    fn serialize_f32(self, v: f32) -> Result<(), HashSerError> {
        self.0.write_u8(0x1B);
        self.0.write_u32(v.to_bits());
        Ok(())
    }
    #[inline]
    fn serialize_f64(self, v: f64) -> Result<(), HashSerError> {
        self.0.write_u8(0x1C);
        self.0.write_u64(v.to_bits());
        Ok(())
    }
    #[inline]
    fn serialize_char(self, v: char) -> Result<(), HashSerError> {
        self.0.write_u8(0x1D);
        self.0.write_u32(u32::from(v));
        Ok(())
    }
    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), HashSerError> {
        self.0.write_u8(0x1E);
        self.0.write_str(v);
        Ok(())
    }
    #[inline]
    fn serialize_bytes(self, v: &[u8]) -> Result<(), HashSerError> {
        self.0.write_u8(0x1F);
        self.0.write_u64(v.len() as u64);
        self.0.write_bytes(v);
        Ok(())
    }
    #[inline]
    fn serialize_none(self) -> Result<(), HashSerError> {
        self.0.write_u8(0x20);
        Ok(())
    }
    #[inline]
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), HashSerError> {
        self.0.write_u8(0x21);
        v.serialize(self)
    }
    #[inline]
    fn serialize_unit(self) -> Result<(), HashSerError> {
        self.0.write_u8(0x22);
        Ok(())
    }
    #[inline]
    fn serialize_unit_struct(self, n: &'static str) -> Result<(), HashSerError> {
        self.0.write_u8(0x23);
        self.0.write_str(n);
        Ok(())
    }
    #[inline]
    fn serialize_unit_variant(
        self,
        _n: &'static str,
        i: u32,
        v: &'static str,
    ) -> Result<(), HashSerError> {
        self.0.write_u8(0x24);
        self.0.write_u32(i);
        self.0.write_str(v);
        Ok(())
    }
    #[inline]
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _n: &'static str,
        v: &T,
    ) -> Result<(), HashSerError> {
        v.serialize(self)
    }
    #[inline]
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _n: &'static str,
        i: u32,
        vr: &'static str,
        v: &T,
    ) -> Result<(), HashSerError> {
        self.0.write_u8(0x25);
        self.0.write_u32(i);
        self.0.write_str(vr);
        v.serialize(self)
    }
    #[inline]
    fn serialize_seq(self, _l: Option<usize>) -> Result<Self, HashSerError> {
        self.0.write_u8(0x30);
        Ok(self)
    }
    #[inline]
    fn serialize_tuple(self, _l: usize) -> Result<Self, HashSerError> {
        self.0.write_u8(0x31);
        Ok(self)
    }
    #[inline]
    fn serialize_tuple_struct(self, _n: &'static str, _l: usize) -> Result<Self, HashSerError> {
        self.0.write_u8(0x32);
        Ok(self)
    }
    #[inline]
    fn serialize_tuple_variant(
        self,
        _n: &'static str,
        i: u32,
        v: &'static str,
        _l: usize,
    ) -> Result<Self, HashSerError> {
        self.0.write_u8(0x33);
        self.0.write_u32(i);
        self.0.write_str(v);
        Ok(self)
    }
    #[inline]
    fn serialize_map(self, _l: Option<usize>) -> Result<Self, HashSerError> {
        self.0.write_u8(0x34);
        Ok(self)
    }
    #[inline]
    fn serialize_struct(self, _n: &'static str, _l: usize) -> Result<Self, HashSerError> {
        self.0.write_u8(0x35);
        Ok(self)
    }
    #[inline]
    fn serialize_struct_variant(
        self,
        _n: &'static str,
        i: u32,
        v: &'static str,
        _l: usize,
    ) -> Result<Self, HashSerError> {
        self.0.write_u8(0x36);
        self.0.write_u32(i);
        self.0.write_str(v);
        Ok(self)
    }
}

macro_rules! impl_seq_like {
    ($( $tr:ident :: $m:ident => $end:literal ),+ $(,)?) => {$(
        impl $tr for Blake3Ser<'_> {
            type Ok = (); type Error = HashSerError;
            #[inline] fn $m<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), HashSerError> { v.serialize(Blake3Ser(self.0)) }
            #[inline] fn end(self) -> Result<(), HashSerError> { self.0.write_u8($end); Ok(()) }
        }
    )+};
}
impl_seq_like! { SerializeSeq::serialize_element => 0xF0, SerializeTuple::serialize_element => 0xF1, SerializeTupleStruct::serialize_field => 0xF2, SerializeTupleVariant::serialize_field => 0xF3 }

impl SerializeMap for Blake3Ser<'_> {
    type Ok = ();
    type Error = HashSerError;
    #[inline]
    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), HashSerError> {
        k.serialize(Blake3Ser(self.0))
    }
    #[inline]
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), HashSerError> {
        v.serialize(Blake3Ser(self.0))
    }
    #[inline]
    fn end(self) -> Result<(), HashSerError> {
        self.0.write_u8(0xF4);
        Ok(())
    }
}
macro_rules! impl_struct_like {
    ($( $tr:ident => $end:literal ),+ $(,)?) => {$(
        impl $tr for Blake3Ser<'_> {
            type Ok = (); type Error = HashSerError;
            #[inline] fn serialize_field<T: ?Sized + Serialize>(&mut self, k: &'static str, v: &T) -> Result<(), HashSerError> { self.0.write_str(k); v.serialize(Blake3Ser(self.0)) }
            #[inline] fn end(self) -> Result<(), HashSerError> { self.0.write_u8($end); Ok(()) }
        }
    )+};
}
impl_struct_like! { SerializeStruct => 0xF5, SerializeStructVariant => 0xF6 }
