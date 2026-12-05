#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use aelita_token_estimation::{
    IMAGE_TOKEN_ESTIMATE, estimate_chars, estimate_image_tokens, estimate_tokens,
    exceeds_threshold, exceeds_threshold_with_headroom, free_tokens, usage_percentage,
    usage_percentage_truncated_u8, usage_percentage_u8,
};

#[test]
fn estimate_tokens_is_bytes_over_four() {
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(estimate_tokens("abc"), 0);
    assert_eq!(estimate_tokens("abcd"), 1);
    assert_eq!(estimate_tokens(&"x".repeat(4000)), 1000);
}

#[test]
fn estimate_chars_is_inverse() {
    assert_eq!(estimate_chars(0), 0);
    assert_eq!(estimate_chars(1), 4);
    assert_eq!(estimate_chars(1000), 4000);
}

#[test]
fn estimate_image_tokens_uses_constant() {
    assert_eq!(estimate_image_tokens(0), 0);
    assert_eq!(estimate_image_tokens(1), IMAGE_TOKEN_ESTIMATE);
    assert_eq!(estimate_image_tokens(3), 3 * IMAGE_TOKEN_ESTIMATE);
}

#[test]
fn usage_percentage_clamps_and_handles_zero_total() {
    assert_eq!(usage_percentage(0, 0), 0.0);
    assert_eq!(usage_percentage(50, 100), 50.0);
    assert_eq!(usage_percentage(150, 100), 100.0);
    assert_eq!(usage_percentage(100, 0), 0.0);
}

#[test]
fn usage_percentage_u8_rounds() {
    assert_eq!(usage_percentage_u8(0, 100), 0);
    assert_eq!(usage_percentage_u8(50, 100), 50);
    assert_eq!(usage_percentage_u8(99, 100), 99);
    assert_eq!(usage_percentage_u8(12_700, 256_000), 5);
    assert_eq!(usage_percentage_u8(150, 100), 100);
}

#[test]
fn usage_percentage_u8_rounds_half_up() {
    assert_eq!(usage_percentage_u8(85, 200), 43);
    assert_eq!(usage_percentage_u8(7, 8), 88);
}

#[test]
fn usage_percentage_truncated_u8_clamps_and_handles_zero_total() {
    assert_eq!(usage_percentage_truncated_u8(0, 0), 0);
    assert_eq!(usage_percentage_truncated_u8(50, 100), 50);
    assert_eq!(usage_percentage_truncated_u8(150, 100), 100);
    assert_eq!(usage_percentage_truncated_u8(u64::MAX, 1), 100);
}

#[test]
fn usage_percentage_truncated_u8_truncates_does_not_round() {
    assert_eq!(usage_percentage_truncated_u8(85, 200), 42);
    assert_eq!(usage_percentage_truncated_u8(7, 8), 87);
}

#[test]
fn free_tokens_saturates() {
    assert_eq!(free_tokens(100, 30), 70);
    assert_eq!(free_tokens(100, 100), 0);
    assert_eq!(free_tokens(100, 200), 0);
}

#[test]
fn exceeds_threshold_matches_integer_pct() {
    assert!(!exceeds_threshold(50, 100, 85));
    assert!(exceeds_threshold(85, 100, 85));
    assert!(exceeds_threshold(99, 100, 85));
    assert!(!exceeds_threshold(50, 0, 85));
}

#[test]
fn exceeds_threshold_fires_on_strict_boundary() {
    assert!(exceeds_threshold(850, 1000, 85));
    assert!(!exceeds_threshold(849, 1000, 85));
    assert!(exceeds_threshold(950, 1000, 95));
    assert!(!exceeds_threshold(949, 1000, 95));
}

#[test]
fn exceeds_threshold_with_headroom_zero_headroom_matches_exceeds_threshold() {
    for cw in [0_u64, 1, 50, 100, 101, 1024, 100_000, 128_001, 1_000_001] {
        for pct in [0_u8, 1, 50, 85, 99, 100] {
            for used in [
                0_u64,
                1,
                cw / 2,
                cw.saturating_sub(1),
                cw,
                cw + 1,
                cw + 1000,
            ] {
                assert_eq!(
                    exceeds_threshold_with_headroom(used, cw, pct, 0),
                    exceeds_threshold(used, cw, pct),
                    "mismatch at used={used} cw={cw} pct={pct}",
                );
            }
        }
    }
}

#[test]
fn exceeds_threshold_with_headroom_subtracts_headroom() {
    assert!(!exceeds_threshold_with_headroom(80_999, 100_000, 85, 4_000));
    assert!(exceeds_threshold_with_headroom(81_000, 100_000, 85, 4_000));
}

#[test]
fn exceeds_threshold_with_headroom_zero_window() {
    assert!(!exceeds_threshold_with_headroom(0, 0, 85, 0));
    assert!(!exceeds_threshold_with_headroom(100, 0, 85, 4_000));
}

#[test]
fn exceeds_threshold_with_headroom_headroom_larger_than_threshold_saturates() {
    assert!(exceeds_threshold_with_headroom(0, 100_000, 85, 1_000_000));
}

#[test]
fn u64_overflow_regression_counterexamples() {
    // TE-1: u64::MAX / u64::MAX must be 100, not saturated to 1
    assert_eq!(usage_percentage_truncated_u8(u64::MAX, u64::MAX), 100);
    assert_eq!(usage_percentage_truncated_u8(u64::MAX / 2, u64::MAX), 49);

    // TE-2: ~1% of u64::MAX must not falsely exceed 80% threshold
    let one_percent_plus = u64::MAX / 100 + 1;
    assert!(!exceeds_threshold(one_percent_plus, u64::MAX, 80));
    assert!(exceeds_threshold(u64::MAX, u64::MAX, 100));

    // TE-3: ~1% headroom on u64::MAX window at 80% leaves ~79% threshold, so used = 0 must be false
    assert!(!exceeds_threshold_with_headroom(
        0,
        u64::MAX,
        80,
        one_percent_plus,
    ));
}
