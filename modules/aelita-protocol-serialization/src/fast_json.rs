//! 面向 `Vec<u8>` 的零分配、SIMD 加速 JSON 序列化器与 RFC 8259 快速校验器。
//!
//! - 字符串转义：`x86_64` 走运行时探测的 64 字节展开融合 AVX2（load-scan-store 单遍直写 + 寄存器内 `tzcnt/blsr` 掩码排空）与 16 字节 SSE2，短串走单次容量检查单遍直写。
//! - 静态结构体键：利用 `&'static str` 编译期常量折叠，单次容量检查直接指针写出 `,"key":`。
//! - 整数与浮点：直调 `itoa` 与 `zmij` 栈缓冲格式化，零中间分配、与 `serde_json` 逐字节一致。

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{__m128i, __m256i};
use std::fmt::{self, Display, Formatter, Write as FmtWrite};
#[cfg(target_arch = "x86_64")]
use std::mem::MaybeUninit;
use std::ptr::copy_nonoverlapping;
use std::str::from_utf8;

use serde::ser::{
    self, Error as SerError, Serialize, SerializeMap, SerializeSeq, SerializeStruct,
    SerializeStructVariant, SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
    Serializer,
};
use serde_json::{Error, Value};

use crate::config::RAW_VALUE_TOKEN;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

// 非 0 表示对应字节必须转义：b'"'、b'\\'、控制字符 0x00..=0x1F。
const ESCAPE_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 0x20 {
        table[i] = b'u';
        i += 1;
    }
    table[0x08] = b'b';
    table[0x09] = b't';
    table[0x0A] = b'n';
    table[0x0C] = b'f';
    table[0x0D] = b'r';
    table[b'"' as usize] = b'"';
    table[b'\\' as usize] = b'\\';
    table
};

#[inline]
fn detect_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// 零开销、面向 `&mut Vec<u8>` 的直接 JSON [`Serializer`]（请求级缓存 CPU AVX2 能力标志）。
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
fn reserve_exact_spare(
    buf: &mut Vec<u8>,
    dst_len: usize,
    need: usize,
) -> (*mut u8, usize) {
    // SAFETY: 调用方保证 `0..dst_len` 已初始化且 `dst_len <= buf.capacity()`。
    unsafe {
        buf.set_len(dst_len);
    }
    buf.reserve(need);
    (buf.as_mut_ptr(), buf.capacity())
}

/// 将单个需转义字节直接写入已确保容量的原始输出指针，返回写入字节数（2 或 6）。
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
        unsafe {
            copy_nonoverlapping(seq.as_ptr(), dst, 6);
        }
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

/// 向已确保容量的 `buf` 写出带双引号的 JSON 字符串（短串单遍直写、长串走 SIMD）。
#[inline]
fn write_json_str(buf: &mut Vec<u8>, s: &str, avx2: bool) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    #[cfg(target_arch = "x86_64")]
    if len >= 16 {
        buf.reserve(len + 2);
        buf.push(b'"');
        write_escaped_bytes_simd(buf, bytes, avx2);
        buf.push(b'"');
        return;
    }
    let _ = avx2;
    write_json_str_short(buf, bytes);
}

/// 短串（`< 16` 字节或非 `x86_64`）单遍直写带引号 JSON 字符串：仅做一次初始容量检查。
#[inline]
fn write_json_str_short(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = bytes.len();
    buf.reserve(len + 2);
    let mut dst_len = buf.len();
    let mut dst_base = buf.as_mut_ptr();
    let mut dst_cap = buf.capacity();

    // SAFETY: `buf.reserve(len + 2)` 保证 `dst_cap - dst_len >= len + 2 >= 2`。
    unsafe {
        *dst_base.add(dst_len) = b'"';
    }
    dst_len += 1;

    for (idx, &byte) in bytes.iter().enumerate() {
        let code = ESCAPE_TABLE[usize::from(byte)];
        if code == 0 {
            // SAFETY: 不变量保证 `dst_cap - dst_len >= (len - idx) + 1 >= 2`。
            unsafe {
                *dst_base.add(dst_len) = byte;
            }
            dst_len += 1;
        } else {
            let esc_len = if code == b'u' { 6usize } else { 2usize };
            let need = (len - idx) + esc_len;
            if dst_cap - dst_len < need {
                (dst_base, dst_cap) = reserve_exact_spare(buf, dst_len, need);
            }
            // SAFETY: 已确保 `dst_cap - dst_len >= need >= esc_len`。
            dst_len += unsafe { write_escape_unchecked(dst_base.add(dst_len), byte) };
        }
    }

    // SAFETY: 不变量保证最后仍留有至少 1 字节供闭合引号写入。
    unsafe {
        *dst_base.add(dst_len) = b'"';
        buf.set_len(dst_len + 1);
    }
}

#[inline]
fn write_escaped_bytes(buf: &mut Vec<u8>, bytes: &[u8], avx2: bool) {
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 16 {
        write_escaped_bytes_simd(buf, bytes, avx2);
        return;
    }
    let _ = avx2;
    write_escaped_scalar_into(buf, bytes);
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn write_escaped_bytes_simd(buf: &mut Vec<u8>, bytes: &[u8], avx2: bool) {
    if bytes.len() >= 32 && avx2 {
        // SAFETY: `avx2` 由 `is_x86_feature_detected!("avx2")` 构造期确认。
        unsafe {
            write_escaped_avx2(buf, bytes);
        }
        return;
    }
    // SAFETY: `x86_64` 架构强制支持 SSE2。
    unsafe {
        write_escaped_sse2(buf, bytes);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn load_u256(src: *const u8) -> __m256i {
    let mut reg = MaybeUninit::<__m256i>::uninit();
    // SAFETY: 调用方保证 `src` 至少可读 32 字节；降级转换为 `*mut u8` 避免对齐要求，LLVM 折叠为单条 `vmovdqu`。
    unsafe {
        copy_nonoverlapping(src, reg.as_mut_ptr().cast::<u8>(), 32);
        reg.assume_init()
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn store_u256(dst: *mut u8, val: __m256i) {
    // SAFETY: 调用方保证 `dst` 至少有 32 字节可写空闲容量；LLVM 折叠为单条 `vmovdqu`。
    unsafe {
        copy_nonoverlapping((&raw const val).cast::<u8>(), dst, 32);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn load_u128(src: *const u8) -> __m128i {
    let mut reg = MaybeUninit::<__m128i>::uninit();
    // SAFETY: 调用方保证 `src` 至少可读 16 字节；LLVM 折叠为单条 `movdqu`。
    unsafe {
        copy_nonoverlapping(src, reg.as_mut_ptr().cast::<u8>(), 16);
        reg.assume_init()
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn store_u128(dst: *mut u8, val: __m128i) {
    // SAFETY: 调用方保证 `dst` 至少有 16 字节可写空闲容量；LLVM 折叠为单条 `movdqu`。
    unsafe {
        copy_nonoverlapping((&raw const val).cast::<u8>(), dst, 16);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_escape_vec(
    chunk: __m256i,
    v_1f: __m256i,
    v_quote: __m256i,
    v_slash: __m256i,
) -> __m256i {
    use std::arch::x86_64::{_mm256_cmpeq_epi8, _mm256_max_epu8, _mm256_or_si256};

    _mm256_or_si256(
        _mm256_cmpeq_epi8(_mm256_max_epu8(chunk, v_1f), v_1f),
        _mm256_or_si256(
            _mm256_cmpeq_epi8(chunk, v_quote),
            _mm256_cmpeq_epi8(chunk, v_slash),
        ),
    )
}

#[cfg(target_arch = "x86_64")]
struct RawDst<'a> {
    buf: &'a mut Vec<u8>,
    ptr: *mut u8,
    len: usize,
    cap: usize,
}

#[cfg(target_arch = "x86_64")]
impl<'a> RawDst<'a> {
    #[inline]
    fn new(buf: &'a mut Vec<u8>, reserve: usize) -> Self {
        buf.reserve(reserve);
        let len = buf.len();
        let cap = buf.capacity();
        let ptr = buf.as_mut_ptr();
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
        // SAFETY: 整个写入周期均维护 `0..self.len` 已初始化且 `self.len <= self.cap`。
        unsafe {
            self.buf.set_len(self.len);
        }
    }
}

/// 寄存器内排空单段 `chunk_len`（16 或 32 字节）中全部转义位，避免重新加载源字节。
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
    let total_len = bytes.len();
    let src_ptr = bytes.as_ptr();
    let mut pos = 0usize;
    let mut first = pre_stored;

    while mask != 0 {
        let bit = mask.trailing_zeros() as usize;
        let clean = bit - pos;
        if clean > 0 {
            if !first {
                // SAFETY: `chunk_start + pos + clean <= total_len`，且不变量保证剩余空闲容量足以容纳未转义前缀。
                unsafe {
                    copy_nonoverlapping(src_ptr.add(chunk_start + pos), dst.ptr.add(dst.len), clean);
                }
            }
            dst.len += clean;
        }
        first = false;

        let byte = bytes[chunk_start + bit];
        let esc_len = if ESCAPE_TABLE[usize::from(byte)] == b'u' {
            6usize
        } else {
            2usize
        };
        dst.ensure((total_len - (chunk_start + bit)) + esc_len);
        // SAFETY: `dst.ensure` 已保证至少剩余 `esc_len` 字节可写空间。
        dst.len += unsafe { write_escape_unchecked(dst.ptr.add(dst.len), byte) };
        pos = bit + 1;
        mask &= mask - 1;
    }

    let tail = chunk_len - pos;
    if tail > 0 {
        // SAFETY: `chunk_start + pos + tail == chunk_start + chunk_len <= total_len`，且剩余空间满足不变量。
        unsafe {
            copy_nonoverlapping(src_ptr.add(chunk_start + pos), dst.ptr.add(dst.len), tail);
        }
        dst.len += tail;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn write_escaped_avx2(buf: &mut Vec<u8>, bytes: &[u8]) {
    use std::arch::x86_64::{_mm256_movemask_epi8, _mm256_or_si256, _mm256_set1_epi8};

    let len = bytes.len();
    let src_base = bytes.as_ptr();
    let mut dst = RawDst::new(buf, len + 1);
    let mut i = 0usize;

    let v_1f = _mm256_set1_epi8(0x1F);
    let v_quote = _mm256_set1_epi8(0x22);
    let v_slash = _mm256_set1_epi8(0x5C);

    // 64 字节（整条缓存行）融合 load-scan-store 主循环 + 寄存器内掩码排空。
    while i + 64 <= len {
        // SAFETY: `i + 64 <= len` 且循环不变量保证 `dst.cap - dst.len >= (len - i) + 1 >= 65`。
        let (m0, m1) = unsafe {
            let c0 = load_u256(src_base.add(i));
            let c1 = load_u256(src_base.add(i + 32));
            store_u256(dst.ptr.add(dst.len), c0);
            store_u256(dst.ptr.add(dst.len + 32), c1);
            (
                avx2_escape_vec(c0, v_1f, v_quote, v_slash),
                avx2_escape_vec(c1, v_1f, v_quote, v_slash),
            )
        };

        if _mm256_movemask_epi8(_mm256_or_si256(m0, m1)) == 0 {
            i += 64;
            dst.len += 64;
            continue;
        }

        let mask0 = _mm256_movemask_epi8(m0).cast_unsigned();
        let mask1 = _mm256_movemask_epi8(m1).cast_unsigned();
        let c1_in_place = mask0 == 0;
        if c1_in_place {
            dst.len += 32;
        } else {
            // SAFETY: `i + 32 <= len`，前 32 字节已由 `store_u256` 写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 32, mask0, true) };
        }
        if mask1 == 0 {
            if !c1_in_place {
                // SAFETY: `i + 64 <= len` 且不变量保证至少剩余 33 字节空闲容量。
                unsafe { copy_nonoverlapping(src_base.add(i + 32), dst.ptr.add(dst.len), 32) };
            }
            dst.len += 32;
        } else {
            // SAFETY: `i + 64 <= len`；仅当 `c1_in_place` 为真时后 32 字节仍在原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i + 32, 32, mask1, c1_in_place) };
        }
        i += 64;
    }

    if i + 32 <= len {
        // SAFETY: `i + 32 <= len` 且不变量保证至少剩余 33 字节空闲容量。
        let mask_vec = unsafe {
            let chunk = load_u256(src_base.add(i));
            store_u256(dst.ptr.add(dst.len), chunk);
            avx2_escape_vec(chunk, v_1f, v_quote, v_slash)
        };
        let mask = _mm256_movemask_epi8(mask_vec).cast_unsigned();
        if mask == 0 {
            dst.len += 32;
        } else {
            // SAFETY: `i + 32 <= len`，32 字节已写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 32, mask, true) };
        }
        i += 32;
    }

    dst.commit();

    if i < len
        && let Some(tail) = bytes.get(i..)
    {
        if tail.len() >= 16 {
            // SAFETY: `x86_64` 强制支持 SSE2。
            unsafe { write_escaped_sse2(buf, tail) };
        } else {
            write_escaped_scalar_into(buf, tail);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn write_escaped_sse2(buf: &mut Vec<u8>, bytes: &[u8]) {
    use std::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_max_epu8, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };

    let len = bytes.len();
    let src_base = bytes.as_ptr();
    let mut dst = RawDst::new(buf, len + 1);
    let mut i = 0usize;

    let v_1f = _mm_set1_epi8(0x1F);
    let v_quote = _mm_set1_epi8(0x22);
    let v_slash = _mm_set1_epi8(0x5C);

    while i + 16 <= len {
        // SAFETY: `i + 16 <= len` 且不变量保证至少剩余 17 字节空闲容量。
        let chunk = unsafe {
            let c = load_u128(src_base.add(i));
            store_u128(dst.ptr.add(dst.len), c);
            c
        };
        let mask_vec = _mm_or_si128(
            _mm_cmpeq_epi8(_mm_max_epu8(chunk, v_1f), v_1f),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_quote), _mm_cmpeq_epi8(chunk, v_slash)),
        );
        let mask = _mm_movemask_epi8(mask_vec).cast_unsigned();
        if mask == 0 {
            dst.len += 16;
        } else {
            // SAFETY: `i + 16 <= len`，16 字节已写入原位。
            unsafe { drain_chunk_escapes(&mut dst, bytes, i, 16, mask, true) };
        }
        i += 16;
    }

    dst.commit();

    if let Some(tail) = bytes.get(i..)
        && !tail.is_empty()
    {
        write_escaped_scalar_into(buf, tail);
    }
}

#[inline]
fn write_escaped_scalar_into(buf: &mut Vec<u8>, bytes: &[u8]) {
    let len = bytes.len();
    buf.reserve(len + 1);
    let mut dst_len = buf.len();
    let mut dst_base = buf.as_mut_ptr();
    let mut dst_cap = buf.capacity();

    for (idx, &byte) in bytes.iter().enumerate() {
        let code = ESCAPE_TABLE[usize::from(byte)];
        if code == 0 {
            // SAFETY: 不变量保证 `dst_cap - dst_len >= (len - idx) + 1 >= 2`。
            unsafe {
                *dst_base.add(dst_len) = byte;
            }
            dst_len += 1;
        } else {
            let esc_len = if code == b'u' { 6usize } else { 2usize };
            let need = (len - idx) + esc_len;
            if dst_cap - dst_len < need {
                (dst_base, dst_cap) = reserve_exact_spare(buf, dst_len, need);
            }
            // SAFETY: 已确保 `dst_cap - dst_len >= need >= esc_len`。
            dst_len += unsafe { write_escape_unchecked(dst_base.add(dst_len), byte) };
        }
    }

    // SAFETY: `0..dst_len` 均已初始化且 `dst_len <= dst_cap`。
    unsafe {
        buf.set_len(dst_len);
    }
}

/// 静态结构体字段名快路径：编译期常量折叠检查免转义，单次容量检查直接写出 `,"key":`。
#[inline]
fn write_static_field_key(buf: &mut Vec<u8>, first: bool, key: &'static str, avx2: bool) {
    let bytes = key.as_bytes();
    if bytes
        .iter()
        .all(|&b| b >= 0x20 && b != b'"' && b != b'\\')
    {
        let key_len = bytes.len();
        let extra = usize::from(!first) + key_len + 3;
        buf.reserve(extra);
        let old_len = buf.len();
        // SAFETY: `buf.reserve(extra)` 保证 `buf.capacity() - old_len >= extra`。
        unsafe {
            let mut ptr = buf.as_mut_ptr().add(old_len);
            if !first {
                *ptr = b',';
                ptr = ptr.add(1);
            }
            *ptr = b'"';
            ptr = ptr.add(1);
            copy_nonoverlapping(bytes.as_ptr(), ptr, key_len);
            ptr = ptr.add(key_len);
            *ptr = b'"';
            *ptr.add(1) = b':';
            buf.set_len(old_len + extra);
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

// ── serde::Serializer 实现 ────────────────────────────────────────────────

impl<'a> Serializer for &'a mut FastJsonSerializer<'_> {
    type Ok = ();
    type Error = Error;

    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = VariantCompound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = StructSerializer<'a>;
    type SerializeStructVariant = VariantCompound<'a>;

    #[inline]
    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.buf
            .extend_from_slice(if v { b"true" } else { b"false" });
        Ok(())
    }

    #[inline]
    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_i128(self, v: i128) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u128(self, v: u128) -> Result<(), Error> {
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_f32(self, v: f32) -> Result<(), Error> {
        if v.is_finite() {
            self.buf
                .extend_from_slice(zmij::Buffer::new().format_finite(v).as_bytes());
        } else {
            self.buf.extend_from_slice(b"null");
        }
        Ok(())
    }

    #[inline]
    fn serialize_f64(self, v: f64) -> Result<(), Error> {
        if v.is_finite() {
            self.buf
                .extend_from_slice(zmij::Buffer::new().format_finite(v).as_bytes());
        } else {
            self.buf.extend_from_slice(b"null");
        }
        Ok(())
    }

    #[inline]
    fn serialize_char(self, v: char) -> Result<(), Error> {
        let mut tmp = [0u8; 4];
        write_json_str(self.buf, v.encode_utf8(&mut tmp), self.avx2);
        Ok(())
    }

    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.buf.push(b'[');
        for (idx, &byte) in v.iter().enumerate() {
            if idx != 0 {
                self.buf.push(b',');
            }
            self.buf
                .extend_from_slice(itoa::Buffer::new().format(byte).as_bytes());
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
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }

    #[inline]
    fn serialize_unit(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"null");
        Ok(())
    }

    #[inline]
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        self.buf.extend_from_slice(b"null");
        Ok(())
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        write_json_str(self.buf, variant, self.avx2);
        Ok(())
    }

    #[inline]
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    #[inline]
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, variant, self.avx2);
        value.serialize(&mut *self)?;
        self.buf.push(b'}');
        Ok(())
    }

    #[inline]
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        self.buf.push(b'[');
        Ok(Compound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        self.buf.push(b'[');
        Ok(Compound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        self.buf.push(b'[');
        Ok(Compound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, variant, self.avx2);
        self.buf.push(b'[');
        Ok(VariantCompound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        self.buf.push(b'{');
        Ok(Compound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        if name == RAW_VALUE_TOKEN {
            return Ok(StructSerializer::RawJson(self.buf));
        }
        self.buf.push(b'{');
        Ok(StructSerializer::Compound(Compound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        }))
    }

    #[inline]
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.buf.push(b'{');
        write_static_field_key(self.buf, true, variant, self.avx2);
        self.buf.push(b'{');
        Ok(VariantCompound {
            buf: self.buf,
            first: true,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<(), Error> {
        self.buf.push(b'"');
        let mut writer = EscapeFmtWriter {
            buf: self.buf,
            avx2: self.avx2,
        };
        if fmt::write(&mut writer, format_args!("{value}")).is_err() {
            return Err(Error::custom("Display formatting failed"));
        }
        self.buf.push(b'"');
        Ok(())
    }
}

pub(crate) struct Compound<'a> {
    buf: &'a mut Vec<u8>,
    first: bool,
    avx2: bool,
}

pub(crate) struct VariantCompound<'a> {
    buf: &'a mut Vec<u8>,
    first: bool,
    avx2: bool,
}

impl SerializeSeq for Compound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        if !self.first {
            self.buf.push(b',');
        }
        self.first = false;
        let mut ser = FastJsonSerializer::with_avx2(self.buf, self.avx2);
        value.serialize(&mut ser)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.push(b']');
        Ok(())
    }
}

impl SerializeTuple for Compound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        SerializeSeq::serialize_element(self, value)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.push(b']');
        Ok(())
    }
}

impl SerializeTupleStruct for Compound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        SerializeSeq::serialize_element(self, value)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.push(b']');
        Ok(())
    }
}

impl SerializeTupleVariant for VariantCompound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        if !self.first {
            self.buf.push(b',');
        }
        self.first = false;
        let mut ser = FastJsonSerializer::with_avx2(self.buf, self.avx2);
        value.serialize(&mut ser)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"]}");
        Ok(())
    }
}

impl SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Error> {
        if !self.first {
            self.buf.push(b',');
        }
        self.first = false;
        key.serialize(MapKeySerializer {
            buf: self.buf,
            avx2: self.avx2,
        })
    }

    #[inline]
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        self.buf.push(b':');
        let mut ser = FastJsonSerializer::with_avx2(self.buf, self.avx2);
        value.serialize(&mut ser)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.push(b'}');
        Ok(())
    }
}

pub(crate) enum StructSerializer<'a> {
    Compound(Compound<'a>),
    RawJson(&'a mut Vec<u8>),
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
            Self::Compound(compound) => {
                write_static_field_key(compound.buf, compound.first, key, compound.avx2);
                compound.first = false;
                let mut ser = FastJsonSerializer::with_avx2(compound.buf, compound.avx2);
                value.serialize(&mut ser)
            }
            Self::RawJson(buf) => value.serialize(RawJsonBytesSerializer { buf }),
        }
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        match self {
            Self::Compound(compound) => {
                compound.buf.push(b'}');
                Ok(())
            }
            Self::RawJson(_) => Ok(()),
        }
    }
}

struct RawJsonBytesSerializer<'a> {
    buf: &'a mut Vec<u8>,
}

fn raw_json_must_be_str() -> Error {
    ser::Error::custom("raw json payload must be a string")
}

impl Serializer for RawJsonBytesSerializer<'_> {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = ser::Impossible<(), Error>;
    type SerializeTuple = ser::Impossible<(), Error>;
    type SerializeTupleStruct = ser::Impossible<(), Error>;
    type SerializeTupleVariant = ser::Impossible<(), Error>;
    type SerializeMap = ser::Impossible<(), Error>;
    type SerializeStruct = ser::Impossible<(), Error>;
    type SerializeStructVariant = ser::Impossible<(), Error>;

    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.buf.extend_from_slice(v.as_bytes());
        Ok(())
    }

    fn serialize_bool(self, _: bool) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_i8(self, _: i8) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_i16(self, _: i16) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_i32(self, _: i32) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_i64(self, _: i64) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_u8(self, _: u8) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_u16(self, _: u16) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_u32(self, _: u32) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_u64(self, _: u64) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_f32(self, _: f32) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_f64(self, _: f64) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_char(self, _: char) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.buf.extend_from_slice(v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_unit(self) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        Err(raw_json_must_be_str())
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(raw_json_must_be_str())
    }
}

impl SerializeStructVariant for VariantCompound<'_> {
    type Ok = ();
    type Error = Error;

    #[inline]
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        write_static_field_key(self.buf, self.first, key, self.avx2);
        self.first = false;
        let mut ser = FastJsonSerializer::with_avx2(self.buf, self.avx2);
        value.serialize(&mut ser)
    }

    #[inline]
    fn end(self) -> Result<(), Error> {
        self.buf.extend_from_slice(b"}}");
        Ok(())
    }
}

struct MapKeySerializer<'a> {
    buf: &'a mut Vec<u8>,
    avx2: bool,
}

fn key_must_be_a_string() -> Error {
    Error::custom("key must be a string")
}

impl Serializer for MapKeySerializer<'_> {
    type Ok = ();
    type Error = Error;

    type SerializeSeq = ser::Impossible<(), Error>;
    type SerializeTuple = ser::Impossible<(), Error>;
    type SerializeTupleStruct = ser::Impossible<(), Error>;
    type SerializeTupleVariant = ser::Impossible<(), Error>;
    type SerializeMap = ser::Impossible<(), Error>;
    type SerializeStruct = ser::Impossible<(), Error>;
    type SerializeStructVariant = ser::Impossible<(), Error>;

    fn serialize_bool(self, _v: bool) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_i8(self, v: i8) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_i16(self, v: i16) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_i32(self, v: i32) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_i64(self, v: i64) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_i128(self, v: i128) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_u8(self, v: u8) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_u16(self, v: u16) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_u32(self, v: u32) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_u64(self, v: u64) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_u128(self, v: u128) -> Result<(), Error> {
        self.buf.push(b'"');
        self.buf
            .extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
        self.buf.push(b'"');
        Ok(())
    }

    fn serialize_f32(self, _v: f32) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_f64(self, _v: f64) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_char(self, v: char) -> Result<(), Error> {
        let mut tmp = [0u8; 4];
        write_json_str(self.buf, v.encode_utf8(&mut tmp), self.avx2);
        Ok(())
    }

    #[inline]
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        write_json_str(self.buf, v, self.avx2);
        Ok(())
    }

    fn serialize_bytes(self, _v: &[u8]) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_none(self) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        write_json_str(self.buf, variant, self.avx2);
        Ok(())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<(), Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        Err(key_must_be_a_string())
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(key_must_be_a_string())
    }

    fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<(), Error> {
        self.buf.push(b'"');
        let mut writer = EscapeFmtWriter {
            buf: self.buf,
            avx2: self.avx2,
        };
        if fmt::write(&mut writer, format_args!("{value}")).is_err() {
            return Err(Error::custom("Display formatting failed"));
        }
        self.buf.push(b'"');
        Ok(())
    }
}

// ── 栈批处理 Value 紧凑 JSON 格式化（消除 JsonArgumentsView 逐 token 虚调用）──

const STACK_FMT_CAP: usize = 512;

struct StackFmtBuf<'a, 'b> {
    out: &'a mut Formatter<'b>,
    buf: [u8; STACK_FMT_CAP],
    len: usize,
}

impl<'a, 'b> StackFmtBuf<'a, 'b> {
    #[inline]
    fn new(out: &'a mut Formatter<'b>) -> Self {
        Self {
            out,
            buf: [0u8; STACK_FMT_CAP],
            len: 0,
        }
    }

    #[inline]
    fn flush(&mut self) -> fmt::Result {
        if self.len > 0 {
            let chunk = self.buf.get(..self.len).unwrap_or(&[]);
            if let Ok(text) = from_utf8(chunk) {
                self.out.write_str(text)?;
            }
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
        let bytes = s.as_bytes();
        if bytes.len() <= STACK_FMT_CAP - self.len {
            if let Some(dst) = self.buf.get_mut(self.len..self.len + bytes.len()) {
                dst.copy_from_slice(bytes);
                self.len += bytes.len();
            }
            return Ok(());
        }
        self.flush()?;
        if bytes.len() <= STACK_FMT_CAP {
            if let Some(dst) = self.buf.get_mut(..bytes.len()) {
                dst.copy_from_slice(bytes);
                self.len = bytes.len();
            }
            Ok(())
        } else {
            self.out.write_str(s)
        }
    }

    fn push_json_str(&mut self, s: &str) -> fmt::Result {
        self.push_byte(b'"')?;
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let rem = bytes.get(i..).unwrap_or(&[]);
            let offset = find_next_special(rem);
            if offset > 0
                && let Some(clean) = rem.get(..offset)
                && let Ok(clean_str) = from_utf8(clean)
            {
                self.push_str(clean_str)?;
            }
            i += offset;
            let Some(&byte) = bytes.get(i) else {
                break;
            };
            let esc = match ESCAPE_TABLE[usize::from(byte)] {
                b'"' => "\\\"",
                b'\\' => "\\\\",
                b'b' => "\\b",
                b'f' => "\\f",
                b'n' => "\\n",
                b'r' => "\\r",
                b't' => "\\t",
                _ => {
                    let hex = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX_DIGITS[usize::from(byte >> 4)],
                        HEX_DIGITS[usize::from(byte & 0x0F)],
                    ];
                    if let Ok(h) = from_utf8(&hex) {
                        self.push_str(h)?;
                    }
                    i += 1;
                    continue;
                }
            };
            self.push_str(esc)?;
            i += 1;
        }
        self.push_byte(b'"')
    }

    fn push_value(&mut self, value: &Value) -> fmt::Result {
        match value {
            Value::Null => self.push_str("null"),
            Value::Bool(b) => self.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    self.push_str(itoa::Buffer::new().format(u))
                } else if let Some(i) = n.as_i64() {
                    self.push_str(itoa::Buffer::new().format(i))
                } else if let Some(fl) = n.as_f64() {
                    if fl.is_finite() {
                        self.push_str(zmij::Buffer::new().format_finite(fl))
                    } else {
                        self.push_str("null")
                    }
                } else {
                    self.flush()?;
                    Display::fmt(n, self.out)
                }
            }
            Value::String(s) => self.push_json_str(s),
            Value::Array(arr) => {
                self.push_byte(b'[')?;
                for (idx, item) in arr.iter().enumerate() {
                    if idx != 0 {
                        self.push_byte(b',')?;
                    }
                    self.push_value(item)?;
                }
                self.push_byte(b']')
            }
            Value::Object(map) => {
                self.push_byte(b'{')?;
                for (idx, (k, v)) in map.iter().enumerate() {
                    if idx != 0 {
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

/// 将 `serde_json::Value` 通过 512B 栈批缓冲直写紧凑 JSON，消除逐 token 虚调用并触发 SIMD 转义。
pub(crate) fn fmt_json_value(value: &Value, f: &mut Formatter<'_>) -> fmt::Result {
    let mut batch = StackFmtBuf::new(f);
    batch.push_value(value)?;
    batch.flush()
}

// ── SIMD 加速 RFC 8259 JSON 校验（专用于 raw_arguments 热路径，0 堆分配）──

#[inline]
fn find_next_special(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: 已确认当前 CPU 支持 AVX2。
            return unsafe { find_next_special_avx2(bytes) };
        }
        if bytes.len() >= 16 {
            // SAFETY: `x86_64` 强制支持 SSE2。
            return unsafe { find_next_special_sse2(bytes) };
        }
    }
    find_next_special_scalar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_next_special_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::{_mm256_movemask_epi8, _mm256_set1_epi8};

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    let v_1f = _mm256_set1_epi8(0x1F);
    let v_quote = _mm256_set1_epi8(0x22);
    let v_slash = _mm256_set1_epi8(0x5C);

    while i + 32 <= len {
        // SAFETY: `i + 32 <= len` 保证 32 字节读取在切片边界内。
        let m = unsafe { avx2_escape_vec(load_u256(ptr.add(i)), v_1f, v_quote, v_slash) };
        let mask = _mm256_movemask_epi8(m).cast_unsigned();
        if mask != 0 {
            return i + (mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    i + find_next_special_scalar(bytes.get(i..).unwrap_or(&[]))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_next_special_sse2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::{
        _mm_cmpeq_epi8, _mm_max_epu8, _mm_movemask_epi8, _mm_or_si128, _mm_set1_epi8,
    };

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let mut i = 0usize;
    let v_1f = _mm_set1_epi8(0x1F);
    let v_quote = _mm_set1_epi8(0x22);
    let v_slash = _mm_set1_epi8(0x5C);

    while i + 16 <= len {
        // SAFETY: `i + 16 <= len` 保证 16 字节读取在切片边界内。
        let chunk = unsafe { load_u128(ptr.add(i)) };
        let m = _mm_or_si128(
            _mm_cmpeq_epi8(_mm_max_epu8(chunk, v_1f), v_1f),
            _mm_or_si128(_mm_cmpeq_epi8(chunk, v_quote), _mm_cmpeq_epi8(chunk, v_slash)),
        );
        let mask = _mm_movemask_epi8(m).cast_unsigned();
        if mask != 0 {
            return i + (mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    i + find_next_special_scalar(bytes.get(i..).unwrap_or(&[]))
}

#[inline]
fn find_next_special_scalar(bytes: &[u8]) -> usize {
    for (idx, &byte) in bytes.iter().enumerate() {
        if ESCAPE_TABLE[usize::from(byte)] != 0 {
            return idx;
        }
    }
    bytes.len()
}

const MAX_JSON_DEPTH: usize = 128;
const CTX_OBJ: u8 = 0;
const CTX_ARR: u8 = 1;

enum ContainerAdvance {
    ContinueValue(usize),
    Done(bool),
}

#[inline]
fn parse_object_key_colon(bytes: &[u8], start: usize) -> Option<usize> {
    let after_key = parse_json_string(bytes, start)?;
    let colon = skip_ws(bytes, after_key);
    (bytes.get(colon) == Some(&b':')).then(|| skip_ws(bytes, colon + 1))
}

#[inline]
fn advance_containers(
    bytes: &[u8],
    mut i: usize,
    stack: &[u8; MAX_JSON_DEPTH],
    depth: &mut usize,
) -> ContainerAdvance {
    loop {
        i = skip_ws(bytes, i);
        if *depth == 0 {
            return ContainerAdvance::Done(i == bytes.len());
        }
        let ctx = stack[*depth - 1];
        match bytes.get(i) {
            Some(&b',') => {
                let next = skip_ws(bytes, i + 1);
                if ctx == CTX_OBJ {
                    return match parse_object_key_colon(bytes, next) {
                        Some(val_pos) => ContainerAdvance::ContinueValue(val_pos),
                        None => ContainerAdvance::Done(false),
                    };
                }
                return ContainerAdvance::ContinueValue(next);
            }
            Some(&b'}') if ctx == CTX_OBJ => {
                *depth -= 1;
                i += 1;
            }
            Some(&b']') if ctx == CTX_ARR => {
                *depth -= 1;
                i += 1;
            }
            _ => return ContainerAdvance::Done(false),
        }
    }
}

/// 零堆分配、SIMD 跳字符串体的 RFC 8259 JSON 校验器（最大嵌套深度 128）。
pub(crate) fn is_valid_json(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = skip_ws(bytes, 0);
    let mut stack = [0u8; MAX_JSON_DEPTH];
    let mut depth = 0usize;

    loop {
        let Some(&b) = bytes.get(i) else {
            return false;
        };
        match b {
            b'{' => {
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    if depth >= MAX_JSON_DEPTH {
                        return false;
                    }
                    stack[depth] = CTX_OBJ;
                    depth += 1;
                    let Some(val_pos) = parse_object_key_colon(bytes, i) else {
                        return false;
                    };
                    i = val_pos;
                    continue;
                }
            }
            b'[' => {
                i = skip_ws(bytes, i + 1);
                if bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    if depth >= MAX_JSON_DEPTH {
                        return false;
                    }
                    stack[depth] = CTX_ARR;
                    depth += 1;
                    continue;
                }
            }
            b'"' => {
                let Some(next) = parse_json_string(bytes, i) else {
                    return false;
                };
                i = next;
            }
            b't' => {
                if bytes.get(i..i + 4) != Some(b"true") {
                    return false;
                }
                i += 4;
            }
            b'f' => {
                if bytes.get(i..i + 5) != Some(b"false") {
                    return false;
                }
                i += 5;
            }
            b'n' => {
                if bytes.get(i..i + 4) != Some(b"null") {
                    return false;
                }
                i += 4;
            }
            b'-' | b'0'..=b'9' => {
                let Some(next) = parse_json_number(bytes, i) else {
                    return false;
                };
                i = next;
            }
            _ => return false,
        }

        match advance_containers(bytes, i, &stack, &mut depth) {
            ContainerAdvance::ContinueValue(next) => i = next,
            ContainerAdvance::Done(ok) => return ok,
        }
    }
}

#[inline]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        } else {
            break;
        }
    }
    i
}

#[inline]
fn parse_json_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    loop {
        let rem = bytes.get(i..)?;
        let offset = find_next_special(rem);
        i += offset;
        match *bytes.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => {
                i += 1;
                match *bytes.get(i)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 1,
                    b'u' => {
                        let hex = bytes.get(i + 1..i + 5)?;
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return None;
                        }
                        i += 5;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
}

#[inline]
fn parse_json_number(bytes: &[u8], mut i: usize) -> Option<usize> {
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match *bytes.get(i)? {
        b'0' => i += 1,
        b'1'..=b'9' => {
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return None,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        i += 1;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        i += 1;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::{FastJsonSerializer, is_valid_json};
    use serde::Serialize;

    #[test]
    fn fast_json_matches_serde_json_byte_for_byte_across_escape_and_simd_boundaries() {
        let mut tricky = String::new();
        for ch in '\x00'..='\x7F' {
            tricky.push(ch);
        }
        tricky.push_str("中文🚀emoji\"quotes\"\\slash\\");
        let dense_code = "fn a() { let s = \"hello\\nworld\"; }\n".repeat(16);
        for len in [0usize, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 257] {
            let clean = "A".repeat(len);
            let mut with_tail_esc = clean.clone();
            with_tail_esc.push('\n');
            let mut with_mid_esc = "B".repeat(len / 2);
            with_mid_esc.push('"');
            with_mid_esc.push_str(&"C".repeat(len - len / 2));

            for sample in [&tricky, &dense_code, &clean, &with_tail_esc, &with_mid_esc] {
                let mut fast = Vec::new();
                let mut ser = FastJsonSerializer::new(&mut fast);
                assert!(sample.serialize(&mut ser).is_ok());
                let expected = serde_json::to_vec(sample).ok();
                assert_eq!(Some(fast), expected);
            }
        }
    }

    #[test]
    fn simd_json_validator_matches_rfc8259_cases() {
        let long_valid = format!(
            r#"{{"code":"{}\n\"quoted\"\\path\\u0041","nums":[0,-1,3.14,1e-5,true,false,null]}}"#,
            "x".repeat(200)
        );
        for valid in [
            "{}",
            "[]",
            "true",
            "false",
            "null",
            "0",
            "-42.5e+10",
            r#"{"a":"hello\n\"world\"\u0020"}"#,
            long_valid.as_str(),
        ] {
            assert!(is_valid_json(valid), "expected valid: {valid}");
        }
        for invalid in [
            "",
            "{",
            r#"{"a":1,}"#,
            "[1,2,]",
            "01",
            "-",
            "1.",
            "1e",
            "tru",
            "\"unterminated",
            "\"raw\nnewline\"",
            r#""\x20""#,
            r#""\u123""#,
            "{} trailing",
        ] {
            assert!(!is_valid_json(invalid), "expected invalid: {invalid}");
        }
    }
}
