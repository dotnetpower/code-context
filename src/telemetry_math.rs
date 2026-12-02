//! Pure-Rust statistical telemetry, cache TTL ROI & anomaly math kernels for `code-context`.
//!
//! Provides Wilson 95% lower-bound confidence intervals, Winsorized outlier clamping,
//! FNV-1a telemetry digests, cache TTL write-vs-read breakeven turn math, NaN-safe EMA,
//! net AIC ROI, 5m-vs-1h cache cliff risk scoring, and weighted multi-model hit-rate aggregation.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn wilson_lb95(successes: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let (k, n, z2) = (
        successes.min(total) as f64,
        total as f64,
        3.841_458_820_694_124_f64,
    );
    let p = k / n;
    ((p + z2 / (2.0 * n)
        - 1.959_963_984_540_054 * ((p * (1.0 - p) + z2 / (4.0 * n)) / n).max(0.0).sqrt())
        / (1.0 + z2 / n))
        .clamp(0.0, 1.0)
}

#[inline]
#[must_use]
pub fn winsorize_f64(value: f64, lo: f64, hi: f64) -> f64 {
    let (a, b) = (
        if lo.is_finite() { lo } else { 0.0 },
        if hi.is_finite() { hi } else { 1.0 },
    );
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    if value.is_finite() {
        value.clamp(lo, hi)
    } else {
        lo
    }
}

#[inline]
#[must_use]
pub fn telemetry_digest_fnv1a64(summary: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in summary.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Computes minimum subsequent cache-hit turns needed to amortize a cache-write premium
/// over cold uncached input (`write_mult > 1.0`, `read_mult < 1.0`).
#[inline]
#[must_use]
pub fn cache_ttl_breakeven_turns(write_mult: f64, read_mult: f64) -> f64 {
    if !write_mult.is_finite() || !read_mult.is_finite() {
        return 0.0;
    }
    let premium = (write_mult - 1.0).max(0.0);
    let savings_per_hit = (1.0 - read_mult).max(0.0);
    if savings_per_hit <= 1e-9 {
        return f64::INFINITY;
    }
    if premium == 0.0 {
        return 0.0;
    }
    winsorize_f64(premium / savings_per_hit, 0.0, 1_000.0)
}

/// NaN-safe Exponential Moving Average update (`alpha` clamped to `0.0..=1.0`).
#[inline]
#[must_use]
pub fn ema_update(prev: f64, sample: f64, alpha: f64) -> f64 {
    let a = winsorize_f64(alpha, 0.0, 1.0);
    let p = if prev.is_finite() { prev } else { 0.0 };
    if !sample.is_finite() {
        return p;
    }
    a * sample + (1.0 - a) * p
}

/// Computes net AIC savings ratio (`saved / (used + saved)`) clamped to `0.0..=1.0`.
#[inline]
#[must_use]
pub fn net_savings_roi_ratio(used_aic: f64, saved_aic: f64) -> f64 {
    let u = if used_aic.is_finite() { used_aic.max(0.0) } else { 0.0 };
    let s = if saved_aic.is_finite() { saved_aic.max(0.0) } else { 0.0 };
    let baseline = u + s;
    if baseline <= 1e-12 {
        return 0.0;
    }
    winsorize_f64(s / baseline, 0.0, 1.0)
}

/// Scores 5-minute main-session cache-write cliff risk in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn cache_write_cliff_risk(write_5m_aic: f64, total_used_aic: f64) -> f64 {
    if !write_5m_aic.is_finite() || !total_used_aic.is_finite() || total_used_aic <= 1e-9 {
        return 0.0;
    }
    winsorize_f64(write_5m_aic.max(0.0) / total_used_aic, 0.0, 1.0)
}

/// Aggregates weighted multi-model cache hit rate across `(cache_read, total_input)` pairs.
#[must_use]
pub fn weighted_cache_hit_rate(samples: &[(u64, u64)]) -> f64 {
    let mut sum_read = 0u128;
    let mut sum_input = 0u128;
    for &(cr, ti) in samples {
        sum_read += u128::from(cr.min(ti));
        sum_input += u128::from(ti);
    }
    if sum_input == 0 {
        return 0.0;
    }
    winsorize_f64(sum_read as f64 / sum_input as f64, 0.0, 1.0)
}

/// Computes bounded percentage `0.0..=100.0` rounded to 0.1%.
#[inline]
#[must_use]
pub fn bounded_pct_1dp(numerator: f64, denominator: f64) -> f64 {
    if !numerator.is_finite() || !denominator.is_finite() || denominator <= 1e-12 {
        return 0.0;
    }
    let pct = winsorize_f64((numerator / denominator) * 100.0, 0.0, 100.0);
    (pct * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(wilson_lb95(0, 0), 0.0);
        assert!(wilson_lb95(8, 10) > wilson_lb95(2, 10));
        assert!(wilson_lb95(90, 100) > 0.80 && wilson_lb95(90, 100) < 0.90);
        assert!(wilson_lb95(9, 10) < wilson_lb95(90, 100));
        assert_eq!(winsorize_f64(f64::NAN, 0.0, 100.0), 0.0);
        assert_eq!(winsorize_f64(999.0, 0.0, 100.0), 100.0);
        assert_ne!(telemetry_digest_fnv1a64("m1"), telemetry_digest_fnv1a64("m2"));

        let be_5m = cache_ttl_breakeven_turns(1.25, 0.10);
        let be_1h = cache_ttl_breakeven_turns(2.0, 0.10);
        assert!(be_5m > 0.25 && be_5m < 0.30);
        assert!(be_1h > 1.0 && be_1h < 1.2);
        assert!((ema_update(10.0, 20.0, 0.25) - 12.5).abs() < 1e-9);
        assert_eq!(ema_update(10.0, f64::NAN, 0.25), 10.0);
        assert!((net_savings_roi_ratio(75.0, 25.0) - 0.25).abs() < 1e-9);
        assert!((cache_write_cliff_risk(30.0, 100.0) - 0.3).abs() < 1e-9);
        assert!((weighted_cache_hit_rate(&[(90, 100), (50, 100)]) - 0.7).abs() < 1e-9);
        assert_eq!(bounded_pct_1dp(1.0, 3.0), 33.3);
    }
}
