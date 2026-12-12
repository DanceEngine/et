//! 定位引号、反斜杠和控制字符，批量写入可用短转义表示的字符串。

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m256i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_max_epu8, _mm_movemask_epi8, _mm_or_si128,
    _mm_set1_epi8, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_max_epu8, _mm256_movemask_epi8,
    _mm256_or_si256, _mm256_set1_epi8,
};

#[cfg(target_arch = "x86_64")]
use std::{io, mem::MaybeUninit, slice};

#[cfg(target_arch = "x86_64")]
const BLOCK: usize = 32;

/// 在读写入口选择指令集，调用方不能自行声明 CPU 能力。
#[derive(Clone, Copy)]
pub(crate) struct Scanner {
    #[cfg(target_arch = "x86_64")]
    avx2: bool,
}

impl Scanner {
    pub(crate) fn detect() -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            avx2: is_x86_feature_detected!("avx2"),
        }
    }

    /// 直接写入 Vec 的空闲空间，仅在一批完整块结束后更新长度。
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(super) fn write_escaped_prefix<'a>(self, out: &mut Vec<u8>, text: &'a str) -> &'a str {
        if !self.avx2 || text.len() < BLOCK {
            return text;
        }
        let mut used = 0;
        while text.len() - used >= BLOCK {
            let remaining = &text.as_bytes()[used..];
            out.reserve(remaining.len());
            // SAFETY: detect 已确认 AVX2，目标为 Vec 提供的全部空闲空间。
            let (read, block) = unsafe { escape_blocks(remaining, out.spare_capacity_mut()) };
            if read == 0 {
                break;
            }
            let written = block.len();
            // SAFETY: escape_blocks 只返回从空闲空间起点连续初始化的有效输出。
            unsafe { out.set_len(out.len() + written) };
            used += read;
        }
        let (continuation, tail) = split_tail(text, used);
        out.extend_from_slice(continuation);
        tail
    }

    /// 外部流每次接收一批转义后的字节，栈上暂存空间与输入长度无关。
    #[cfg(target_arch = "x86_64")]
    pub(super) fn write_stream_prefix<'a>(
        self,
        out: &mut impl io::Write,
        text: &'a str,
    ) -> io::Result<&'a str> {
        if !self.avx2 || text.len() < BLOCK {
            return Ok(text);
        }
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut used = 0;
        while text.len() - used >= BLOCK {
            // SAFETY: detect 已确认 AVX2，块写入受栈缓冲区的实际长度限制。
            let (read, block) = unsafe { escape_blocks(&text.as_bytes()[used..], &mut buffer) };
            if read == 0 {
                break;
            }
            out.write_all(block)?;
            used += read;
        }
        let (continuation, tail) = split_tail(text, used);
        out.write_all(continuation)?;
        Ok(tail)
    }

    #[inline]
    pub(crate) fn special(self, bytes: &[u8]) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            if self.avx2 && bytes.len() >= 32 {
                // SAFETY: avx2 只能由 detect 在运行时探测后设置。
                return unsafe { scan_avx2(bytes) };
            }
            if bytes.len() >= 16 {
                return scan_sse2(bytes);
            }
        }
        scalar(bytes)
    }
}

// 按字节分块时，最后一个 UTF-8 字符可能尚未写完。其余延续字节无需转义。
#[cfg(target_arch = "x86_64")]
fn split_tail(text: &str, used: usize) -> (&[u8], &str) {
    let end = text.ceil_char_boundary(used);
    (&text.as_bytes()[used..end], text.split_at(end).1)
}

#[inline]
fn scalar(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| b < 0x20 || b == b'"' || b == b'\\')
        .unwrap_or(bytes.len())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn escape_mask(v: __m256i) -> (__m256i, u32) {
    let limit = _mm256_set1_epi8(0x1f);
    let controls = _mm256_cmpeq_epi8(_mm256_max_epu8(v, limit), limit);
    let quotes = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'"' as i8));
    let slashes = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b'\\' as i8));
    let escapes = _mm256_or_si256(controls, _mm256_or_si256(quotes, slashes));
    (controls, _mm256_movemask_epi8(escapes).cast_unsigned())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_avx2(bytes: &[u8]) -> usize {
    let (chunks, tail) = bytes.as_chunks::<32>();
    for (index, chunk) in chunks.iter().enumerate() {
        // SAFETY: 每块恰有 32 个可读字节，loadu 不要求地址对齐。
        let v = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
        let (_, mask) = escape_mask(v);
        if mask != 0 {
            return index * 32 + mask.trailing_zeros() as usize;
        }
    }
    chunks.len() * 32 + scan_sse2(tail)
}

// x86_64 基线包含 SSE2，尾部不足一块时逐字节读取。
#[cfg(target_arch = "x86_64")]
#[inline]
fn scan_sse2(bytes: &[u8]) -> usize {
    let (chunks, tail) = bytes.as_chunks::<16>();
    // SAFETY: x86_64 保证 SSE2，每次非对齐加载只读取完整的 16 字节块。
    unsafe {
        let control = _mm_set1_epi8(0x1f);
        let quote = _mm_set1_epi8(b'"' as i8);
        let slash = _mm_set1_epi8(b'\\' as i8);
        for (index, chunk) in chunks.iter().enumerate() {
            let v = _mm_loadu_si128(chunk.as_ptr().cast());
            let punctuation = _mm_or_si128(_mm_cmpeq_epi8(v, quote), _mm_cmpeq_epi8(v, slash));
            let controls = _mm_cmpeq_epi8(_mm_max_epu8(v, control), control);
            let mask = _mm_movemask_epi8(_mm_or_si128(controls, punctuation));
            if mask != 0 {
                return index * 16 + mask.trailing_zeros() as usize;
            }
        }
    }
    chunks.len() * 16 + scalar(tail)
}

/// 同时用于单个字符和批量转义表，六字节转义由调用方填写十六进制数字。
pub(super) const fn short_escape(byte: u8) -> Option<&'static str> {
    match byte {
        b'"' => Some("\\\""),
        b'\\' => Some("\\\\"),
        b'\n' => Some("\\n"),
        b'\r' => Some("\\r"),
        b'\t' => Some("\\t"),
        8 => Some("\\b"),
        12 => Some("\\f"),
        _ => None,
    }
}

// 批量转义只需查控制字符。0x0f 至 0x1f 共用最后一项，均需写成 \u00xx。
#[cfg(target_arch = "x86_64")]
const CONTROL_CODES: [u8; 16] = {
    let mut codes = [b'u'; 16];
    let mut index = 0;
    while index < codes.len() {
        codes[index] = match short_escape(index as u8) {
            Some(escape) => escape.as_bytes()[1],
            None => b'u',
        };
        index += 1;
    }
    codes
};

// 每组 8 字节有 256 种转义分布。索引指向交错排放的反斜线和正文。
#[cfg(target_arch = "x86_64")]
static ESCAPE_SHUFFLES: [[u8; 16]; 256] = {
    let mut rows = [[0x80; 16]; 256];
    let mut mask = 0;
    while mask < rows.len() {
        let mut byte = 0;
        let mut next = 0;
        while byte < 8 {
            if mask & (1 << byte) != 0 {
                rows[mask][next] = byte * 2;
                next += 1;
            }
            rows[mask][next] = byte * 2 + 1;
            next += 1;
            byte += 1;
        }
        mask += 1;
    }
    rows
};

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn escape_blocks<'a>(bytes: &[u8], spare: &'a mut [MaybeUninit<u8>]) -> (usize, &'a [u8]) {
    use std::arch::x86_64::{
        _mm_shuffle_epi8, _mm_storeu_si128, _mm256_blendv_epi8, _mm256_broadcastsi128_si256,
        _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_min_epu8, _mm256_shuffle_epi8,
        _mm256_storeu_si256, _mm256_testz_si256, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };

    let dst = spare.as_mut_ptr();
    let mut written = 0;
    let mut rest = bytes;
    let slash = _mm256_set1_epi8(b'\\' as i8);
    // SAFETY: CONTROL_CODES 恰好包含 16 个字节。
    let table =
        unsafe { _mm256_broadcastsi128_si256(_mm_loadu_si128(CONTROL_CODES.as_ptr().cast())) };
    // 每块消费 32 字节，最坏情况下全部需要短转义，输出不超过 64 字节。
    while rest.len() >= BLOCK && spare.len() - written >= 2 * BLOCK {
        // SAFETY: 只读取当前块的前 32 字节。
        let input = unsafe { _mm256_loadu_si256(rest.as_ptr().cast()) };
        let (controls, mask) = escape_mask(input);
        if mask == 0 {
            // SAFETY: 循环保证当前输出空间至少有 64 字节。
            unsafe { _mm256_storeu_si256(dst.add(written).cast(), input) };
            written += BLOCK;
        } else {
            let codes = _mm256_shuffle_epi8(table, _mm256_min_epu8(input, _mm256_set1_epi8(15)));
            if _mm256_testz_si256(
                controls,
                _mm256_cmpeq_epi8(codes, _mm256_set1_epi8(b'u' as i8)),
            ) == 0
            {
                // 六字节转义由通用路径从当前块开始处理。
                break;
            }
            let text = _mm256_blendv_epi8(input, codes, controls);
            let lo = _mm256_unpacklo_epi8(slash, text);
            let hi = _mm256_unpackhi_epi8(slash, text);
            // unpack 在两个 128 位通道内各自交错，按原文字节顺序取出四组。
            let groups = [
                _mm256_castsi256_si128(lo),
                _mm256_castsi256_si128(hi),
                _mm256_extracti128_si256::<1>(lo),
                _mm256_extracti128_si256::<1>(hi),
            ];
            for (group, bits) in groups.into_iter().zip(mask.to_le_bytes()) {
                let indexes = &ESCAPE_SHUFFLES[usize::from(bits)];
                // SAFETY: 每行 16 字节。四组各写 16 字节，按有效的 8 至 16 字节推进。
                // 最后一组的起点最大为 48，整次写入都在预留的 64 字节内。
                unsafe {
                    let order = _mm_loadu_si128(indexes.as_ptr().cast());
                    _mm_storeu_si128(dst.add(written).cast(), _mm_shuffle_epi8(group, order));
                }
                written += 8 + bits.count_ones() as usize;
            }
        }
        rest = &rest[BLOCK..];
    }
    // SAFETY: 所有写入连续覆盖前 written 字节，最后一组的填充不包含在返回值内。
    let output = unsafe { slice::from_raw_parts(dst.cast::<u8>(), written) };
    (bytes.len() - rest.len(), output)
}
