//! 面向 `Vec<u8>` 的零分配、SIMD 加速 JSON 序列化器与 RFC 8259 快速校验器。

#[cfg(target_arch = "x86_64")]
use std::arch::is_x86_feature_detected;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, __m256i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_max_epu8, _mm_movemask_epi8,
    _mm_or_si128, _mm_set1_epi8, _mm_storeu_si128, _mm256_cmpeq_epi8, _mm256_loadu_si256,
    _mm256_max_epu8, _mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi8, _mm256_storeu_si256,
};
use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter, Write as FmtWrite};
use std::ptr::copy_nonoverlapping;
use std::str::from_utf8_unchecked;
#[cfg(target_arch = "x86_64")]
use std::sync::atomic::{AtomicU8, Ordering};

use itoa::Buffer as ItoaBuf;
use serde::ser::{
    Error as SerError, Impossible, Serialize, SerializeMap, SerializeSeq, SerializeStruct,
    SerializeStructVariant, SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
    Serializer,
};
use serde_json::{Error, Value};
use zmij::Buffer as ZmijBuf;

use crate::common::is_json_ws;
use crate::config::RAW_VALUE_TOKEN;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

const ESCAPE_TABLE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 0x20 {
        t[i] = b'u';
        i += 1;
    }
    t[0x08] = b'b';
    t[0x09] = b't';
    t[0x0A] = b'n';
    t[0x0C] = b'f';
    t[0x0D] = b'r';
    t[b'"' as usize] = b'"';
    t[b'\\' as usize] = b'\\';
    t
};

#[inline]
pub(crate) fn detect_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static STATE: AtomicU8 = AtomicU8::new(0);
        match STATE.load(Ordering::Relaxed) {
            2 => true,
            1 => false,
            _ => detect_avx2_init(&STATE),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[cfg(target_arch = "x86_64")]
#[cold]
fn detect_avx2_init(state: &AtomicU8) -> bool {
    let has = is_x86_feature_detected!("avx2");
    state.store(if has { 2 } else { 1 }, Ordering::Relaxed);
    has
}

pub(crate) struct FastJsonSerializer<'a> {
    buf: &'a mut Vec<u8>,
    avx2: bool,
}

impl<'a> FastJsonSerializer<'a> {
    #[inline]
    pub(crate) fn new(buf: &'a mut Vec<u8>) -> Self {
        Self {
            buf,
            avx2: detect_avx2(),
        }
    }
    #[inline]
    fn with_avx2(buf: &'a mut Vec<u8>, avx2: bool) -> Self {
        Self { buf, avx2 }
    }
}

#[cold]
fn reserve_exact_spare(buf: &mut Vec<u8>, dst_len: usize, need: usize) -> (*mut u8, usize) {
    // SAFETY: 调用方保证 `0..dst_len` 已初始化且 `dst_len <= buf.capacity()`。
    unsafe { buf.set_len(dst_len) };
    buf.reserve(need);
    (buf.as_mut_ptr(), buf.capacity())
}

struct RawDst<'a> {
    buf: &'a mut Vec<u8>,
    ptr: *mut u8,
    len: usize,
    cap: usize,
}

impl<'a> RawDst<'a> {
    #[inline]
    fn new(buf: &'a mut Vec<u8>, reserve: usize) -> Self {
        buf.reserve(reserve);
        let (len, cap, ptr) = (buf.len(), buf.capacity(), buf.as_mut_ptr());
        Self { buf, ptr, len, cap }
    }
    #[inline]
    fn ensure(&mut self, need: usize) {
        if self.cap - self.len < need {
            (self.ptr, self.cap) = reserve_exact_spare(self.buf, self.len, need);
        }
    }
    #[inline]
    fn commit(self) {
        // SAFETY: 全程维护 `0..self.len` 已初始化且 `self.len <= self.cap`。
        unsafe { self.buf.set_len(self.len) };
    }
}

#[inline]
unsafe fn write_escape_unchecked(dst: *mut u8, byte: u8) -> usize {
    let code = ESCAPE_TABLE[usize::from(byte)];
    if code == b'u' {
        let seq = [
            b'\\',
            b'u',
            b'0',
            b'0',
            HEX_DIGITS[usize::from(byte >> 4)],
            HEX_DIGITS[usize::from(byte & 0x0F)],
        ];
        // SAFETY: 调用方保证 `dst` 至少有 6 字节可写空间。
        unsafe { copy_nonoverlapping(seq.as_ptr(), dst, 6) };
        6
    } else {
        // SAFETY: 调用方保证 `dst` 至少有 2 字节可写空间。
        unsafe {
            *dst = b'\\';
            *dst.add(1) = code;
        }
        2
    }
}

#[inline]
fn write_json_str(buf: &mut Vec<u8>, s: &str, avx2: bool) {
    let bytes = s.as_bytes();
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 16 {
        buf.reserve(bytes.len() + 2);
        buf.push(b'"');
        write_escaped_bytes_simd(buf, bytes, avx2);
        buf.push(b'"');
        return;
    }
    let _ = avx2;
    write_escaped_scalar_into(buf, bytes, true);
}

#[inline]
fn write_escaped_bytes(buf: &mut Vec<u8>, bytes: &[u8], avx2: bool) {
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 16 {
        write_escaped_bytes_simd(buf, bytes, avx2);
        return;
    }
    let _ = avx2;
    write_escaped_scalar_into(buf, bytes, false);
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn write_escaped_bytes_simd(buf: &mut Vec<u8>, bytes: &[u8], avx2: bool) {
    if bytes.len() >= 32 && avx2 {
        // SAFETY: `avx2` 由 `detect_avx2` 确认。
        unsafe { write_escaped_avx2(buf, bytes) };
    } else {
        // SAFETY: `x86_64` 强制支持 SSE2。
        unsafe { write_escaped_sse2(buf, bytes) };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_escape_vec(c: __m256i, v_1f: __m256i, v_q: __m256i, v_s: __m256i) -> __m256i {
    _mm256_or_si256(
        _mm256_cmpeq_epi8(_mm256_max_epu8(c, v_1f), v_1f),
        _mm256_or_si256(_mm256_cmpeq_epi8(c, v_q), _mm256_cmpeq_epi8(c, v_s)),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn sse2_escape_mask(c: __m128i, v_1f: __m128i, v_q: __m128i, v_s: __m128i) -> u32 {
    let m = _mm_or_si128(
        _mm_cmpeq_epi8(_mm_max_epu8(c, v_1f), v_1f),
        _mm_or_si128(_mm_cmpeq_epi8(c, v_q), _mm_cmpeq_epi8(c, v_s)),
    );
    _mm_movemask_epi8(m).cast_unsigned()
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn drain_chunk_escapes(
    dst: &mut RawDst<'_>,
    bytes: &[u8],
    chunk_start: usize,
    chunk_len: usize,
    mut mask: u32,
    pre_stored: bool,
) {
    let (total_len, src_ptr, mut pos, mut first) =
        (bytes.len(), bytes.as_ptr(), 0usize, pre_stored);
    while mask != 0 {
        let bit = mask.trailing_zeros() as usize;
        let clean = bit - pos;
        if clean > 0 {
            if !first {
                // SAFETY: `chunk_start + pos + clean <= total_len`，且剩余容量足够。
                unsafe {
                    copy_nonoverlapping(src_ptr.add(chunk_start + pos), dst.ptr.add(dst.len), clean)
                };
            }
            dst.len += clean;
        }
        first = false;
        let byte = bytes[chunk_start + bit];
        let esc_len = if ESCAPE_TABLE[usize::from(byte)] == b'u' {
            6
        } else {
            2
        };
        dst.ensure((total_len - (chunk_start + bit)) + esc_len);
        // SAFETY: `dst.ensure` 已保证至少 `esc_len` 字节空闲容量。
        dst.len += unsafe { write_escape_unchecked(dst.ptr.add(dst.len), byte) };
        pos = bit + 1;
        mask &= mask - 1;
    }
    let tail = chunk_len - pos;
    if tail > 0 {
        // SAFETY: `chunk_start + pos + tail <= total_len`，且剩余容量足够。
        unsafe { copy_nonoverlapping(src_ptr.add(chunk_start + pos), dst.ptr.add(dst.len), tail) };
        dst.len += tail;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn write_escaped_avx2(buf: &mut Vec<u8>, bytes: &[u8]) {
    let (len, src, mut i) = (bytes.len(), bytes.as_ptr(), 0usize);
    let mut dst = RawDst::new(buf, len + 1);
    let (v_1f, v_q, v_s) = (
        _mm256_set1_epi8(0x1F),
        _mm256_set1_epi8(0x22),
        _mm256_set1_epi8(0x5C),
    );
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len` 且不变量保证至少剩余 65 字节空闲容量。
        let (m0, m1) = unsafe {
            let (c0, c1) = (
                _mm256_loadu_si256(src.add(i).cast::<__m256i>()),
                _mm256_loadu_si256(src.add(i + 32).cast::<__m256i>()),
            );
            _mm256_storeu_si256(dst.ptr.add(dst.len).cast::<__m256i>(), c0);
            _mm256_storeu_si256(dst.ptr.add(dst.len + 32).cast::<__m256i>(), c1);
            (
                avx2_escape_vec(c0, v_1f, v_q, v_s),
                avx2_escape_vec(c1, v_1f, v_q, v_s),
            )
        };
        if _mm256_movemask_epi8(_mm256_or_si256(m0, m1)) == 0 {
            i += 64;
            dst.len += 64;
            continue;
        }
        let (mask0, mask1) = (
            _mm256_movemask_epi8(m0).cast_unsigned(),
            _mm256_movemask_epi8(m1).cast_unsigned(),
        );
        let c1_in_place = mask0 == 0;
        if c1_in_place {
            dst.len += 32;
        } else {
            // SAFETY: `i + 32 <= len`，前 32 字节已写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 32, mask0, true) };
        }
        if mask1 == 0 {
            if !c1_in_place {
                // SAFETY: `i + 64 <= len` 且剩余容量 >= 33。
                unsafe { copy_nonoverlapping(src.add(i + 32), dst.ptr.add(dst.len), 32) };
            }
            dst.len += 32;
        } else {
            // SAFETY: `i + 64 <= len`；仅当 `c1_in_place` 为真时后 32 字节仍在原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i + 32, 32, mask1, c1_in_place) };
        }
        i += 64;
    }
    if i + 32 <= len {
        // SAFETY: `i + 32 <= len` 且剩余容量 >= 33。
        let mv = unsafe {
            let c = _mm256_loadu_si256(src.add(i).cast::<__m256i>());
            _mm256_storeu_si256(dst.ptr.add(dst.len).cast::<__m256i>(), c);
            avx2_escape_vec(c, v_1f, v_q, v_s)
        };
        let mask = _mm256_movemask_epi8(mv).cast_unsigned();
        if mask == 0 {
            dst.len += 32;
        } else {
            // SAFETY: `i + 32 <= len`，32 字节已写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 32, mask, true) };
        }
        i += 32;
    }
    dst.commit();
    match bytes.get(i..) {
        Some(tail) if !tail.is_empty() => {
            if tail.len() >= 16 {
                // SAFETY: `x86_64` 强制支持 SSE2。
                unsafe { write_escaped_sse2(buf, tail) };
            } else {
                write_escaped_scalar_into(buf, tail, false);
            }
        }
        Some(_) | None => {
            // 无剩余尾部字节需要转义写入。
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn write_escaped_sse2(buf: &mut Vec<u8>, bytes: &[u8]) {
    let (len, src, mut i) = (bytes.len(), bytes.as_ptr(), 0usize);
    let mut dst = RawDst::new(buf, len + 1);
    let (v_1f, v_q, v_s) = (
        _mm_set1_epi8(0x1F),
        _mm_set1_epi8(0x22),
        _mm_set1_epi8(0x5C),
    );
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len` 且剩余容量 >= 17。
        let mask = unsafe {
            let c = _mm_loadu_si128(src.add(i).cast::<__m128i>());
            _mm_storeu_si128(dst.ptr.add(dst.len).cast::<__m128i>(), c);
            sse2_escape_mask(c, v_1f, v_q, v_s)
        };
        if mask == 0 {
            dst.len += 16;
        } else {
            // SAFETY: `i + 16 <= len`，16 字节已写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 16, mask, true) };
        }
        i += 16;
    }
    dst.commit();
    match bytes.get(i..) {
        Some(tail) if !tail.is_empty() => {
            write_escaped_scalar_into(buf, tail, false);
        }
        Some(_) | None => {
            // 无剩余尾部字节需要转义写入。
        }
    }
}

#[inline]
fn write_escaped_scalar_into(buf: &mut Vec<u8>, bytes: &[u8], quoted: bool) {
    let len = bytes.len();
    let mut dst = RawDst::new(buf, len + if quoted { 2 } else { 1 });
    if quoted {
        // SAFETY: `RawDst::new` 保证至少 2 字节空闲容量。
        unsafe { *dst.ptr.add(dst.len) = b'"' };
        dst.len += 1;
    }
    for (idx, &byte) in bytes.iter().enumerate() {
        let code = ESCAPE_TABLE[usize::from(byte)];
        if code == 0 {
            // SAFETY: 不变量保证 `dst.cap - dst.len >= (len - idx) + 1`。
            unsafe { *dst.ptr.add(dst.len) = byte };
            dst.len += 1;
        } else {
            let esc_len = if code == b'u' { 6usize } else { 2usize };
            dst.ensure((len - idx) + esc_len);
            // SAFETY: `dst.ensure` 已保证至少 `esc_len` 字节空闲容量。
            dst.len += unsafe { write_escape_unchecked(dst.ptr.add(dst.len), byte) };
        }
    }
    if quoted {
        // SAFETY: 不变量保证至少 1 字节空闲容量。
        unsafe { *dst.ptr.add(dst.len) = b'"' };
        dst.len += 1;
    }
    dst.commit();
}

#[inline]
fn write_static_field_key(buf: &mut Vec<u8>, first: bool, key: &'static str, avx2: bool) {
    let bytes = key.as_bytes();
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        let extra = usize::from(!first) + bytes.len() + 3;
        buf.reserve(extra);
        let old = buf.len();
        // SAFETY: `buf.reserve(extra)` 保证至少 `extra` 字节空闲容量。
        unsafe {
            let mut p = buf.as_mut_ptr().add(old);
            if !first {
                *p = b',';
                p = p.add(1);
            }
            *p = b'"';
            copy_nonoverlapping(bytes.as_ptr(), p.add(1), bytes.len());
            p = p.add(1 + bytes.len());
            *p = b'"';
            *p.add(1) = b':';
            buf.set_len(old + extra);
        }
    } else {
        write_escaped_field_key(buf, first, key, avx2);
    }
}

#[cold]
fn write_escaped_field_key(buf: &mut Vec<u8>, first: bool, key: &str, avx2: bool) {
    if !first {
        buf.push(b',');
    }
    write_json_str(buf, key, avx2);
    buf.push(b':');
}

struct EscapeFmtWriter<'a> {
    buf: &'a mut Vec<u8>,
    avx2: bool,
}

impl FmtWrite for EscapeFmtWriter<'_> {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_escaped_bytes(self.buf, s.as_bytes(), self.avx2);
        Ok(())
    }
}

#[inline]
fn write_display_str<T: ?Sized + Display>(
    buf: &mut Vec<u8>,
    avx2: bool,
    value: &T,
) -> Result<(), Error> {
    buf.push(b'"');
    let mut w = EscapeFmtWriter { buf, avx2 };
    if fmt::write(&mut w, format_args!("{value}")).is_err() {
        return Err(Error::custom("Display formatting failed"));
    }
    w.buf.push(b'"');
    Ok(())
}

// ── serde::Serializer 实现 ────────────────────────────────────────────────

macro_rules! impl_num_serializers {
    (plain_int: $($m:ident($t:ty)),*) => { $(#[inline] fn $m(self, v: $t) -> Result<(), Error> { self.buf.extend_from_slice(ItoaBuf::new().format(v).as_bytes()); Ok(()) })* };
    (quoted_int: $($m:ident($t:ty)),*) => { $(#[inline] fn $m(self, v: $t) -> Result<(), Error> { self.buf.push(b'"'); self.buf.extend_from_slice(ItoaBuf::new().format(v).as_bytes()); self.buf.push(b'"'); Ok(()) })* };
    (plain_float: $($m:ident($t:ty)),*) => { $(#[inline] fn $m(self, v: $t) -> Result<(), Error> { if v.is_finite() { self.buf.extend_from_slice(ZmijBuf::new().format_finite(v).as_bytes()); } else { self.buf.extend_from_slice(b"null"); } Ok(()) })* };
    (quoted_float: $($m:ident($t:ty)),*) => { $(#[inline] fn $m(self, v: $t) -> Result<(), Error> { if !v.is_finite() { return Err(Error::custom("float key must be finite")); } self.buf.push(b'"'); self.buf.extend_from_slice(ZmijBuf::new().format_finite(v).as_bytes()); self.buf.push(b'"'); Ok(()) })* };
}

macro_rules! impl_reject_compound {
    ($err:expr) => {
        type Ok = ();
        type Error = Error;
        type SerializeSeq = Impossible<(), Error>;
        type SerializeTuple = Impossible<(), Error>;
        type SerializeTupleStruct = Impossible<(), Error>;
        type SerializeTupleVariant = Impossible<(), Error>;
        type SerializeMap = Impossible<(), Error>;
        type SerializeStruct = Impossible<(), Error>;
        type SerializeStructVariant = Impossible<(), Error>;
        fn serialize_bytes(self, _: &[u8]) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_none(self) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_unit(self) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_unit_struct(self, _: &'static str) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<(), Error> {
            Err($err)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
            Err($err)
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Error> {
            Err($err)
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, Error> {
            Err($err)
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, Error> {
            Err($err)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
            Err($err)
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, Error> {
            Err($err)
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, Error> {
            Err($err)
        }
        fn serialize_newtype_struct<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<(), Error> {
            v.serialize(self)
        }
    };
}

macro_rules! impl_reject_primitives { ($err:expr; $($m:ident($t:ty)),* $(,)?) => { $(fn $m(self, _: $t) -> Result<(), Error> { Err($err) })* }; }

impl<'a> Serializer for &'a mut FastJsonSerializer<'_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = StructSerializer<'a>;
    type SerializeStructVariant = Compound<'a>;

    #[inline]
    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.buf
            .extend_from_slice(if v { b"true" } else { b"false" });
        Ok(())
    }
    impl_num_serializers!(plain_int: serialize_i8(i8), serialize_i16(i16), serialize_i32(i32), serialize_i64(i64), serialize_i128(i128), serialize_u8(u8), serialize_u16(u16), serialize_u32(u32), serialize_u64(u64), serialize_u128(u128));
    impl_num_serializers!(plain_float: serialize_f32(f32), serialize_f64(f64));
    #[inline]
    fn serialize_char(self, v: char) -> Result<(), Error> {
        let mut t = [0u8; 4];
        write_json_str(self.buf, v.encode_utf8(&mut t), self.avx2);
        Ok(())
    }
    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.buf.push(b'[');
        for (i, &b) in v.iter().enumerate() {
            if i != 0 {
                self.buf.push(b',');
            }
            self.buf
                .extend_from_slice(ItoaBuf::new().format(b).as_bytes());
        }
        self.buf.push(b']');
        Ok(())
    }
    #[inline]
    fn serialize_none(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"null");
        Ok(())
    }
    #[inline]
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), Error> {
        v.serialize(self)
    }
    #[inline]
    fn serialize_unit(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"null");
        Ok(())
    }
    #[inline]
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Error> {
        self.buf.extend_from_slice(b"null");
        Ok(())
    }
    #[inline]
    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }
    #[inline]
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        v.serialize(self)
    }
    #[inline]
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, var, self.avx2);
        v.serialize(&mut *self)?;
        self.buf.push(b'}');
        Ok(())
    }
    #[inline]
    fn serialize_seq(self, _: Option<usize>) -> Result<Compound<'a>, Error> {
        self.buf.push(b'[');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn serialize_tuple(self, _: usize) -> Result<Compound<'a>, Error> {
        self.buf.push(b'[');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Compound<'a>, Error> {
        self.buf.push(b'[');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        _: usize,
    ) -> Result<Compound<'a>, Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, var, self.avx2);
        self.buf.push(b'[');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn serialize_map(self, _: Option<usize>) -> Result<Compound<'a>, Error> {
        self.buf.push(b'{');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn serialize_struct(self, name: &'static str, _: usize) -> Result<StructSerializer<'a>, Error> {
        if name == RAW_VALUE_TOKEN {
            return Ok(StructSerializer::RawJson(RawJsonSerializer {
                buf: self.buf,
                emitted: false,
            }));
        }
        self.buf.push(b'{');
        Ok(StructSerializer::Compound(Compound::new(
            self.buf, self.avx2,
        )))
    }
    #[inline]
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        var: &'static str,
        _: usize,
    ) -> Result<Compound<'a>, Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, var, self.avx2);
        self.buf.push(b'{');
        Ok(Compound::new(self.buf, self.avx2))
    }
    #[inline]
    fn collect_str<T: ?Sized + Display>(self, v: &T) -> Result<(), Error> {
        write_display_str(self.buf, self.avx2, v)
    }
}

pub(crate) struct Compound<'a> {
    buf: &'a mut Vec<u8>,
    first: bool,
    avx2: bool,
}

impl<'a> Compound<'a> {
    #[inline]
    fn new(buf: &'a mut Vec<u8>, avx2: bool) -> Self {
        Self {
            buf,
            first: true,
            avx2,
        }
    }
    #[inline]
    fn write_elem<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        if !self.first {
            self.buf.push(b',');
        }
        self.first = false;
        v.serialize(&mut FastJsonSerializer::with_avx2(self.buf, self.avx2))
    }
    #[inline]
    fn write_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        write_static_field_key(self.buf, self.first, key, self.avx2);
        self.first = false;
        v.serialize(&mut FastJsonSerializer::with_avx2(self.buf, self.avx2))
    }
}

macro_rules! impl_seq_compound {
    ($($tr:ident :: $method:ident => $end:expr),* $(,)?) => {
        $(impl $tr for Compound<'_> {
            type Ok = (); type Error = Error;
            #[inline] fn $method<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> { self.write_elem(v) }
            #[inline] fn end(self) -> Result<(), Error> { self.buf.extend_from_slice($end); Ok(()) }
        })*
    };
}
impl_seq_compound!(SerializeSeq::serialize_element => b"]", SerializeTuple::serialize_element => b"]", SerializeTupleStruct::serialize_field => b"]", SerializeTupleVariant::serialize_field => b"]}");

impl SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;
    #[inline]
    fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), Error> {
        if !self.first {
            self.buf.push(b',');
        }
        self.first = false;
        k.serialize(MapKeySerializer {
            buf: self.buf,
            avx2: self.avx2,
        })
    }
    #[inline]
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        self.buf.push(b':');
        v.serialize(&mut FastJsonSerializer::with_avx2(self.buf, self.avx2))
    }
    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.push(b'}');
        Ok(())
    }
}

impl SerializeStructVariant for Compound<'_> {
    type Ok = ();
    type Error = Error;
    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        k: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.write_field(k, v)
    }
    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"}}");
        Ok(())
    }
}

pub(crate) struct RawJsonSerializer<'a> {
    buf: &'a mut Vec<u8>,
    emitted: bool,
}

pub(crate) enum StructSerializer<'a> {
    Compound(Compound<'a>),
    RawJson(RawJsonSerializer<'a>),
}

impl SerializeStruct for StructSerializer<'_> {
    type Ok = ();
    type Error = Error;
    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        match self {
            Self::Compound(c) => c.write_field(key, value),
            Self::RawJson(raw) => {
                if key != RAW_VALUE_TOKEN || raw.emitted {
                    return Err(Error::custom("invalid raw json field"));
                }
                raw.emitted = true;
                value.serialize(RawJsonBytesSerializer { buf: raw.buf })
            }
        }
    }
    #[inline]
    fn end(self) -> Result<(), Error> {
        match self {
            Self::Compound(c) => {
                c.buf.push(b'}');
                Ok(())
            }
            Self::RawJson(raw) => {
                if raw.emitted {
                    Ok(())
                } else {
                    Err(Error::custom("empty raw json struct"))
                }
            }
        }
    }
}

struct RawJsonBytesSerializer<'a> {
    buf: &'a mut Vec<u8>,
}
fn raw_json_err() -> Error {
    Error::custom("raw json payload must be a string")
}

impl Serializer for RawJsonBytesSerializer<'_> {
    impl_reject_compound!(raw_json_err());
    impl_reject_primitives!(raw_json_err(); serialize_bool(bool), serialize_i8(i8), serialize_i16(i16), serialize_i32(i32), serialize_i64(i64), serialize_i128(i128), serialize_u8(u8), serialize_u16(u16), serialize_u32(u32), serialize_u64(u64), serialize_u128(u128), serialize_f32(f32), serialize_f64(f64), serialize_char(char));
    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.buf.extend_from_slice(v.as_bytes());
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), Error> {
        Err(raw_json_err())
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Error> {
        Err(raw_json_err())
    }
    fn collect_str<T: ?Sized + Display>(self, _: &T) -> Result<(), Error> {
        Err(raw_json_err())
    }
}

struct MapKeySerializer<'a> {
    buf: &'a mut Vec<u8>,
    avx2: bool,
}
fn key_must_be_str() -> Error {
    Error::custom("key must be a string")
}

impl Serializer for MapKeySerializer<'_> {
    impl_reject_compound!(key_must_be_str());
    impl_num_serializers!(quoted_int: serialize_i8(i8), serialize_i16(i16), serialize_i32(i32), serialize_i64(i64), serialize_i128(i128), serialize_u8(u8), serialize_u16(u16), serialize_u32(u32), serialize_u64(u64), serialize_u128(u128));
    impl_num_serializers!(quoted_float: serialize_f32(f32), serialize_f64(f64));
    #[inline]
    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.buf
            .extend_from_slice(if v { b"\"true\"" } else { b"\"false\"" });
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), Error> {
        let mut t = [0u8; 4];
        write_json_str(self.buf, v.encode_utf8(&mut t), self.avx2);
        Ok(())
    }
    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), Error> {
        v.serialize(self)
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, v: &'static str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }
    fn collect_str<T: ?Sized + Display>(self, v: &T) -> Result<(), Error> {
        write_display_str(self.buf, self.avx2, v)
    }
}

// ── 栈批处理 Value 紧凑 JSON 格式化 ────────────────────────────────────────

const STACK_FMT_CAP: usize = 512;

struct StackFmtBuf<'a, 'b> {
    out: &'a mut Formatter<'b>,
    buf: [u8; STACK_FMT_CAP],
    len: usize,
    avx2: bool,
}

impl<'a, 'b> StackFmtBuf<'a, 'b> {
    #[inline]
    fn flush(&mut self) -> fmt::Result {
        if self.len > 0 {
            // SAFETY: `self.buf[..self.len]` 仅写入完整 `&str` 与 ASCII 字节。
            let text = unsafe { from_utf8_unchecked(&self.buf[..self.len]) };
            self.out.write_str(text)?;
            self.len = 0;
        }
        Ok(())
    }
    #[inline]
    fn push_byte(&mut self, byte: u8) -> fmt::Result {
        if self.len == STACK_FMT_CAP {
            self.flush()?;
        }
        self.buf[self.len] = byte;
        self.len += 1;
        Ok(())
    }
    #[inline]
    fn push_str(&mut self, s: &str) -> fmt::Result {
        let b = s.as_bytes();
        if b.len() <= STACK_FMT_CAP - self.len {
            self.buf[self.len..self.len + b.len()].copy_from_slice(b);
            self.len += b.len();
            return Ok(());
        }
        self.flush()?;
        if b.len() <= STACK_FMT_CAP {
            self.buf[..b.len()].copy_from_slice(b);
            self.len = b.len();
            Ok(())
        } else {
            self.out.write_str(s)
        }
    }
    fn push_json_str(&mut self, s: &str) -> fmt::Result {
        self.push_byte(b'"')?;
        let (bytes, mut i) = (s.as_bytes(), 0usize);
        while i < bytes.len() {
            let off = find_next_special(&bytes[i..], self.avx2);
            if off > 0 {
                // SAFETY: `bytes` 来自 `&str`，`find_next_special` 仅停在 ASCII 字节或末尾。
                self.push_str(unsafe { from_utf8_unchecked(&bytes[i..i + off]) })?;
                i += off;
            }
            let Some(&byte) = bytes.get(i) else { break };
            let code = ESCAPE_TABLE[usize::from(byte)];
            if code == b'u' {
                let hex = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX_DIGITS[usize::from(byte >> 4)],
                    HEX_DIGITS[usize::from(byte & 0x0F)],
                ];
                // SAFETY: `hex` 全部为 ASCII 字节。
                self.push_str(unsafe { from_utf8_unchecked(&hex) })?;
            } else {
                let seq = [b'\\', code];
                // SAFETY: `seq` 全部为 ASCII 字节。
                self.push_str(unsafe { from_utf8_unchecked(&seq) })?;
            }
            i += 1;
        }
        self.push_byte(b'"')
    }
    fn push_value(&mut self, value: &Value) -> fmt::Result {
        match value {
            Value::Null => self.push_str("null"),
            Value::Bool(b) => self.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => match n.as_u64() {
                Some(u) => self.push_str(ItoaBuf::new().format(u)),
                None => match n.as_i64() {
                    Some(i) => self.push_str(ItoaBuf::new().format(i)),
                    None => match n.as_f64() {
                        Some(fl) if fl.is_finite() => {
                            let mut zb = ZmijBuf::new();
                            self.push_str(zb.format_finite(fl))
                        }
                        Some(_) => self.push_str("null"),
                        None => {
                            self.flush()?;
                            Display::fmt(n, self.out)
                        }
                    },
                },
            },
            Value::String(s) => self.push_json_str(s),
            Value::Array(arr) => {
                self.push_byte(b'[')?;
                for (i, item) in arr.iter().enumerate() {
                    if i != 0 {
                        self.push_byte(b',')?;
                    }
                    self.push_value(item)?;
                }
                self.push_byte(b']')
            }
            Value::Object(map) => {
                self.push_byte(b'{')?;
                for (i, (k, v)) in map.iter().enumerate() {
                    if i != 0 {
                        self.push_byte(b',')?;
                    }
                    self.push_json_str(k)?;
                    self.push_byte(b':')?;
                    self.push_value(v)?;
                }
                self.push_byte(b'}')
            }
        }
    }
}

pub(crate) fn fmt_json_value(value: &Value, f: &mut Formatter<'_>) -> fmt::Result {
    let mut b = StackFmtBuf {
        out: f,
        buf: [0u8; STACK_FMT_CAP],
        len: 0,
        avx2: detect_avx2(),
    };
    b.push_value(value)?;
    b.flush()
}

pub(crate) fn fmt_json_map(map: &BTreeMap<String, Value>, f: &mut Formatter<'_>) -> fmt::Result {
    let mut b = StackFmtBuf {
        out: f,
        buf: [0u8; STACK_FMT_CAP],
        len: 0,
        avx2: detect_avx2(),
    };
    b.push_byte(b'{')?;
    for (i, (k, v)) in map.iter().enumerate() {
        if i != 0 {
            b.push_byte(b',')?;
        }
        b.push_json_str(k)?;
        b.push_byte(b':')?;
        b.push_value(v)?;
    }
    b.push_byte(b'}')?;
    b.flush()
}

// ── SIMD 加速 RFC 8259 JSON 校验（零堆分配，严格代理对与深度校验）──────────

#[inline]
fn find_next_special(bytes: &[u8], avx2: bool) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && avx2 {
            // SAFETY: `avx2` 由 `detect_avx2` 确认。
            return unsafe { find_next_special_avx2(bytes) };
        }
        if bytes.len() >= 16 {
            // SAFETY: `x86_64` 强制支持 SSE2。
            return unsafe { find_next_special_sse2(bytes) };
        }
    }
    let _ = avx2;
    find_next_special_scalar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_next_special_avx2(bytes: &[u8]) -> usize {
    let (len, ptr, mut i) = (bytes.len(), bytes.as_ptr(), 0usize);
    let (v_1f, v_q, v_s) = (
        _mm256_set1_epi8(0x1F),
        _mm256_set1_epi8(0x22),
        _mm256_set1_epi8(0x5C),
    );
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len` 保证 32 字节读取在边界内。
        let m = unsafe {
            avx2_escape_vec(
                _mm256_loadu_si256(ptr.add(i).cast::<__m256i>()),
                v_1f,
                v_q,
                v_s,
            )
        };
        let mask = _mm256_movemask_epi8(m).cast_unsigned();
        if mask != 0 {
            return i + (mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    match bytes.get(i..) {
        Some(tail) => i + find_next_special_scalar(tail),
        None => bytes.len(),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_next_special_sse2(bytes: &[u8]) -> usize {
    let (len, ptr, mut i) = (bytes.len(), bytes.as_ptr(), 0usize);
    let (v_1f, v_q, v_s) = (
        _mm_set1_epi8(0x1F),
        _mm_set1_epi8(0x22),
        _mm_set1_epi8(0x5C),
    );
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len` 保证 16 字节读取在边界内。
        let mask = unsafe {
            sse2_escape_mask(
                _mm_loadu_si128(ptr.add(i).cast::<__m128i>()),
                v_1f,
                v_q,
                v_s,
            )
        };
        if mask != 0 {
            return i + (mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    match bytes.get(i..) {
        Some(tail) => i + find_next_special_scalar(tail),
        None => bytes.len(),
    }
}

#[inline]
fn find_next_special_scalar(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| ESCAPE_TABLE[usize::from(b)] != 0)
        .unwrap_or(bytes.len())
}

pub(crate) const MAX_JSON_DEPTH: usize = 128;

#[inline]
pub(crate) fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).copied().is_some_and(is_json_ws) {
        i += 1;
    }
    i
}

#[inline]
fn hex_nibble(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'a'..=b'f' => Some(u16::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u16::from(b - b'A' + 10)),
        _ => None,
    }
}

#[inline]
pub(crate) fn parse_hex4(bytes: &[u8], start: usize) -> Option<u16> {
    let &[a, b, c, d] = bytes.get(start..start + 4)? else {
        return None;
    };
    Some((hex_nibble(a)? << 12) | (hex_nibble(b)? << 8) | (hex_nibble(c)? << 4) | hex_nibble(d)?)
}

#[inline]
pub(crate) fn parse_json_string(bytes: &[u8], start: usize, avx2: bool) -> Option<(usize, bool)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let (mut i, mut escaped) = (start + 1, false);
    loop {
        i += find_next_special(bytes.get(i..)?, avx2);
        match *bytes.get(i)? {
            b'"' => return Some((i + 1, escaped)),
            b'\\' => {
                escaped = true;
                i += 1;
                match *bytes.get(i)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 1,
                    b'u' => {
                        let code = parse_hex4(bytes, i + 1)?;
                        i += 5;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if bytes.get(i..i + 2) != Some(b"\\u")
                                || !(0xDC00..=0xDFFF).contains(&parse_hex4(bytes, i + 2)?)
                            {
                                return None;
                            }
                            i += 6;
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
}

#[inline]
fn parse_digits(bytes: &[u8], mut i: usize) -> Option<usize> {
    if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    i += 1;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    Some(i)
}

#[inline]
fn parse_json_number(bytes: &[u8], mut i: usize) -> Option<usize> {
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match *bytes.get(i)? {
        b'0' => i += 1,
        b'1'..=b'9' => i = parse_digits(bytes, i)?,
        _ => return None,
    }
    if bytes.get(i) == Some(&b'.') {
        i = parse_digits(bytes, i + 1)?;
    }
    let exp = bytes.get(i);
    if exp == Some(&b'e') || exp == Some(&b'E') {
        i += 1;
        let sign = bytes.get(i);
        if sign == Some(&b'+') || sign == Some(&b'-') {
            i += 1;
        }
        i = parse_digits(bytes, i)?;
    }
    Some(i)
}

#[inline]
fn parse_obj_key_colon(bytes: &[u8], start: usize, avx2: bool) -> Option<usize> {
    let colon = skip_ws(bytes, parse_json_string(bytes, start, avx2)?.0);
    (bytes.get(colon) == Some(&b':')).then(|| skip_ws(bytes, colon + 1))
}

pub(crate) fn skip_json_value(
    bytes: &[u8],
    mut i: usize,
    base_depth: usize,
    avx2: bool,
) -> Option<usize> {
    let (mut stack, mut depth) = ([0u8; MAX_JSON_DEPTH], base_depth);
    loop {
        match *bytes.get(i)? {
            b'{' => {
                if depth >= MAX_JSON_DEPTH {
                    return None;
                }
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    stack[depth] = 0;
                    depth += 1;
                    i = parse_obj_key_colon(bytes, i, avx2)?;
                    continue;
                }
            }
            b'[' => {
                if depth >= MAX_JSON_DEPTH {
                    return None;
                }
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    stack[depth] = 1;
                    depth += 1;
                    continue;
                }
            }
            b'"' => i = parse_json_string(bytes, i, avx2)?.0,
            b't' => {
                if bytes.get(i..i + 4) != Some(b"true") {
                    return None;
                }
                i += 4;
            }
            b'f' => {
                if bytes.get(i..i + 5) != Some(b"false") {
                    return None;
                }
                i += 5;
            }
            b'n' => {
                if bytes.get(i..i + 4) != Some(b"null") {
                    return None;
                }
                i += 4;
            }
            b'-' | b'0'..=b'9' => i = parse_json_number(bytes, i)?,
            _ => return None,
        }
        loop {
            if depth == base_depth {
                return Some(i);
            }
            i = skip_ws(bytes, i);
            let is_arr = stack[depth - 1] != 0;
            match bytes.get(i) {
                Some(&b',') => {
                    let next = skip_ws(bytes, i + 1);
                    i = if is_arr {
                        next
                    } else {
                        parse_obj_key_colon(bytes, next, avx2)?
                    };
                    break;
                }
                Some(&b'}') if !is_arr => {
                    depth -= 1;
                    i += 1;
                }
                Some(&b']') if is_arr => {
                    depth -= 1;
                    i += 1;
                }
                _ => return None,
            }
        }
    }
}

pub(crate) fn is_valid_json(raw: &str) -> bool {
    let (bytes, avx2) = (raw.as_bytes(), detect_avx2());
    skip_json_value(bytes, skip_ws(bytes, 0), 0, avx2)
        .is_some_and(|end| skip_ws(bytes, end) == bytes.len())
}
