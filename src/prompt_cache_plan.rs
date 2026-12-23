//! Pure-Rust LLM prefix prompt-cache stability & TTL cost optimization kernels for `code-context`.
//!
//! Detects mid-session prefix cache breaks, catches volatile fields (ISO timestamps/UUIDs/request IDs)
//! polluting static prefixes, recommends optimal cache TTL tiers (`none`/`5m`/`1h`), computes
//! canonical sorted tool-declaration hashes, and simulates multi-turn cached vs uncached costs.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn prefix_fingerprint64(prefix_text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in prefix_text.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_cache_hit_ratio(ratio: f64, lo: f64, hi: f64) -> f64 {
    let (a, b) = (
        if lo.is_finite() { lo } else { 0.0 },
        if hi.is_finite() { hi } else { 1.0 },
    );
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    if ratio.is_finite() {
        ratio.clamp(lo, hi)
    } else {
        lo
    }
}

#[inline]
#[must_use]
pub fn remaining_prefix_tokens(max_tokens: u64, used_tokens: u64) -> u64 {
    max_tokens.saturating_sub(used_tokens)
}

/// Returns `true` if the static system/tool prefix mutated between turns, causing a cache break.
#[inline]
#[must_use]
pub fn detect_prefix_cache_break(prev_fp: u64, cur_fp: u64) -> bool {
    prev_fp != 0 && prev_fp != cur_fp
}

/// Scans static prompt prefix text for volatile tokens (ISO timestamps, UUIDv4s, ephemeral request IDs)
/// that silently invalidate LLM prompt caches across turns.
#[must_use]
pub fn detect_volatile_prefix_pollution(prefix_text: &str) -> bool {
    let bytes = prefix_text.as_bytes();
    // ISO-8601 date-time pattern `YYYY-MM-DD[T ]HH:MM` (avoids false positives on static `YYYY-MM-DD ` changelog dates)
    for win in bytes.windows(16) {
        if win[0..4].iter().all(u8::is_ascii_digit)
            && win[4] == b'-'
            && win[5..7].iter().all(u8::is_ascii_digit)
            && win[7] == b'-'
            && win[8..10].iter().all(u8::is_ascii_digit)
            && (win[10] == b'T' || win[10] == b' ')
            && win[11..13].iter().all(u8::is_ascii_digit)
            && win[13] == b':'
            && win[14..16].iter().all(u8::is_ascii_digit)
        {
            return true;
        }
    }
    // Canonical 36-char UUID `8-4-4-4-12`
    for win in bytes.windows(36) {
        if win[8] == b'-'
            && win[13] == b'-'
            && win[18] == b'-'
            && win[23] == b'-'
            && win.iter().enumerate().all(|(i, b)| {
                matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit()
            })
        {
            return true;
        }
    }
    false
}

/// Recommended prompt-cache TTL tier based on prefix size, expected turns, and inter-turn pause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheTtlTier {
    None,
    Short5m,
    Long1h,
}

#[inline]
#[must_use]
pub fn recommend_cache_ttl_tier(
    prefix_tokens: u64,
    expected_turns: u32,
    avg_idle_secs: u64,
) -> CacheTtlTier {
    if prefix_tokens < 1_024 || expected_turns < 2 {
        return CacheTtlTier::None;
    }
    if avg_idle_secs >= 240 && expected_turns >= 4 {
        CacheTtlTier::Long1h
    } else {
        CacheTtlTier::Short5m
    }
}

/// Computes order-independent canonical hash over declared tool names to detect schema drift.
#[must_use]
pub fn canonical_tool_order_hash64(tool_names: &[&str]) -> u64 {
    let mut sorted: Vec<&str> = tool_names.to_vec();
    sorted.sort_unstable();
    let joined = sorted.join("\n");
    prefix_fingerprint64(&joined)
}

/// Simulates multi-turn cached-vs-uncached input cost ratio (`0.0..=1.0`, lower = greater savings).
#[inline]
#[must_use]
pub fn multi_turn_cached_cost_ratio(
    turns: u32,
    write_mult: f64,
    read_mult: f64,
) -> f64 {
    if turns == 0 || !write_mult.is_finite() || !read_mult.is_finite() {
        return 1.0;
    }
    let t = f64::from(turns);
    let cached_total = write_mult.max(0.0) + (t - 1.0).max(0.0) * read_mult.max(0.0);
    clamp_cache_hit_ratio(cached_total / t, 0.0, 2.0)
}

/// Estimates wasted write-premium tokens incurred by `breaks` mid-session prefix mutations.
#[inline]
#[must_use]
pub fn wasted_write_cliff_tokens(prefix_tokens: u64, breaks: u32, write_premium_pct: u64) -> u64 {
    prefix_tokens
        .saturating_mul(u64::from(breaks))
        .saturating_mul(write_premium_pct)
        / 100
}

/// Computes prefix stability score across a sequence of per-turn prefix fingerprints (`0.0..=1.0`).
#[must_use]
pub fn prefix_stability_score(turn_fingerprints: &[u64]) -> f64 {
    if turn_fingerprints.len() <= 1 {
        return 1.0;
    }
    let transitions = turn_fingerprints.len() - 1;
    let stable = turn_fingerprints
        .windows(2)
        .filter(|w| w[0] == w[1])
        .count();
    clamp_cache_hit_ratio(stable as f64 / transitions as f64, 0.0, 1.0)
}

/// Detects Gemini 4 (~2m implicit-cache TTL) cold-cache cliff risk when blocking waits >= 60s
/// occur under large context (>= 100K tokens).
#[inline]
#[must_use]
pub fn gemini_implicit_ttl_cliff_risk(wait_secs: u64, context_tokens: u64) -> bool {
    wait_secs >= 60 && context_tokens >= 100_000
}

/// Recommends compaction or a fresh-session handoff via `cctx journal` to avoid long-session spend bloat.
#[inline]
#[must_use]
pub fn should_handoff_long_session(turns: u32, context_tokens: u64) -> bool {
    turns >= 120 || context_tokens >= 250_000
}

/// Formats a concise 1-line prefix cache health notice.
#[must_use]
pub fn format_prefix_cache_health(stability: f64, tier: CacheTtlTier, polluted: bool) -> String {
    let pct = (clamp_cache_hit_ratio(stability, 0.0, 1.0) * 1000.0).round() / 10.0;
    let tier_s = match tier {
        CacheTtlTier::None => "none",
        CacheTtlTier::Short5m => "5m",
        CacheTtlTier::Long1h => "1h",
    };
    format!("prefix_cache stability={pct:.1}% tier={tier_s} volatile_polluted={polluted}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(prefix_fingerprint64("sys_v1"), prefix_fingerprint64("sys_v2"));
        assert_eq!(clamp_cache_hit_ratio(f64::NAN, 0.0, 1.0), 0.0);
        assert_eq!(remaining_prefix_tokens(8000, 0), 8000);

        assert!(detect_prefix_cache_break(111, 222));
        assert!(!detect_prefix_cache_break(111, 111));
        assert!(detect_volatile_prefix_pollution("now=2026-12-02T00:15:00Z"));
        assert!(detect_volatile_prefix_pollution("id=550e8400-e29b-41d4-a716-446655440000"));
        assert!(!detect_volatile_prefix_pollution("static system instructions only"));
        assert!(!detect_volatile_prefix_pollution("2026-12-15 release changelog note"));
        assert!(detect_volatile_prefix_pollution("rendered 2026-12-15 09:30 UTC"));
        assert_eq!(recommend_cache_ttl_tier(500, 10, 10), CacheTtlTier::None);
        assert_eq!(recommend_cache_ttl_tier(8_000, 10, 60), CacheTtlTier::Short5m);
        assert_eq!(recommend_cache_ttl_tier(8_000, 10, 400), CacheTtlTier::Long1h);
        assert_eq!(canonical_tool_order_hash64(&["b", "a"]), canonical_tool_order_hash64(&["a", "b"]));
        assert!(multi_turn_cached_cost_ratio(10, 1.25, 0.10) < 0.25);
        assert_eq!(wasted_write_cliff_tokens(10_000, 2, 25), 5_000);
        assert!((prefix_stability_score(&[1, 1, 1, 2, 2]) - 0.75).abs() < 1e-9);
        assert!(format_prefix_cache_health(0.95, CacheTtlTier::Long1h, false).contains("tier=1h"));
    }
}
