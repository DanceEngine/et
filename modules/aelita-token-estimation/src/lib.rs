//! 纯计算、零副作用的 token 估算原语库。
//!
//! 为自动压缩门禁、上下文溢出预检与外层用量展示提供统一的 `bytes / 4` 估算与窗口占比算术口径。

#![deny(clippy::indexing_slicing)]

/// 粗略字符启发式下每个 token 折合的字节数（4 字节 = 1 token）。
pub const BYTES_PER_TOKEN: u64 = 4;

/// 低分辨率图片分片累加时的单张图片近似 token 估值。
pub const IMAGE_TOKEN_ESTIMATE: u64 = 765;

/// 按 `bytes / 4` 估算字符串的 token 数量。
#[inline]
#[must_use]
pub fn estimate_tokens(s: &str) -> u64 {
    (s.len() as u64) / BYTES_PER_TOKEN
}

/// [`estimate_tokens`] 的逆运算：将 token 预算换算为字节/字符预算。
#[inline]
#[must_use]
pub fn estimate_chars(tokens: u64) -> u64 {
    tokens.saturating_mul(BYTES_PER_TOKEN)
}

/// 按每张 [`IMAGE_TOKEN_ESTIMATE`] 估算 `image_count` 张图片的 token 总量。
#[inline]
#[must_use]
pub fn estimate_image_tokens(image_count: u64) -> u64 {
    image_count.saturating_mul(IMAGE_TOKEN_ESTIMATE)
}

/// 返回钳制在 `100.0` 以内的浮点占用百分比；`total == 0` 时返回 `0.0`。
#[inline]
#[must_use]
pub fn usage_percentage(used: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        ((used as f64) / (total as f64) * 100.0).min(100.0)
    }
}

/// 四舍五入并钳制在 `100` 以内的整数占用百分比。
#[inline]
#[must_use]
pub fn usage_percentage_u8(used: u64, total: u64) -> u8 {
    usage_percentage(used, total).round() as u8
}

/// 纯整数截断（不经浮点往返、不四舍五入）并钳制在 `100` 以内的占用百分比。
#[inline]
#[must_use]
pub fn usage_percentage_truncated_u8(used: u64, total: u64) -> u8 {
    used.saturating_mul(100)
        .checked_div(total)
        .map_or(0, |pct| pct.min(100) as u8)
}

/// 返回上下文窗口剩余可用 token 数（饱和减法，下限为 `0`）。
#[inline]
#[must_use]
pub fn free_tokens(total: u64, used: u64) -> u64 {
    total.saturating_sub(used)
}

/// 判断是否满足 `used >= context_window * threshold_percent / 100`（整数精确比较）；`context_window == 0` 时返回 `false`。
#[inline]
#[must_use]
pub fn exceeds_threshold(used: u64, context_window: u64, threshold_percent: u8) -> bool {
    if context_window == 0 {
        return false;
    }
    used.saturating_mul(100) >= context_window.saturating_mul(u64::from(threshold_percent))
}

/// 判断是否满足扣除余量后的阈值 `used * 100 >= context_window * threshold_percent - headroom * 100`；`context_window == 0` 时返回 `false`。
#[inline]
#[must_use]
pub fn exceeds_threshold_with_headroom(
    used: u64,
    context_window: u64,
    threshold_percent: u8,
    headroom: u64,
) -> bool {
    if context_window == 0 {
        return false;
    }
    used.saturating_mul(100)
        >= context_window
            .saturating_mul(u64::from(threshold_percent))
            .saturating_sub(headroom.saturating_mul(100))
}
