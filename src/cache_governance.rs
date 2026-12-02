//! Pure-Rust multi-root cache governance, TTL decay & churn control kernels for `code-context`.
//!
//! Provides dynamic per-root memory quota allocation, corpus churn ratio classification,
//! monotonic snapshot generation validation, activity-scaled idle leases, warmup priority
//! scoring, cold-miss coalescing windows, and eviction deficit budgeting.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn remaining_global_cache_bytes(global_target: u64, used_bytes: u64) -> u64 {
    global_target.saturating_sub(used_bytes)
}

#[inline]
#[must_use]
pub fn clamp_root_quota_bytes(quota: u64, min_bytes: u64, max_bytes: u64) -> u64 {
    if min_bytes <= max_bytes {
        quota.clamp(min_bytes, max_bytes)
    } else {
        quota.clamp(max_bytes, min_bytes)
    }
}

#[inline]
#[must_use]
pub fn root_key_fingerprint64(root_path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in root_path.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Allocates a fair dynamic byte quota for one root from `global_target` weighted by active roots.
#[inline]
#[must_use]
pub fn allocate_root_quota_bytes(
    global_target: u64,
    active_roots: usize,
    min_quota: u64,
    max_quota: u64,
) -> u64 {
    let denom = (active_roots.max(1)) as u64;
    let share = global_target / denom;
    clamp_root_quota_bytes(share, min_quota, max_quota)
}

/// Computes corpus churn ratio (`changed_files / total_files`) in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn corpus_churn_ratio(changed_files: usize, total_files: usize) -> f64 {
    if total_files == 0 {
        return 0.0;
    }
    (changed_files.min(total_files) as f64 / total_files as f64).clamp(0.0, 1.0)
}

/// Returns `true` when incremental churn is high enough (`>= 0.35`) that a fresh rebuild is faster/safer.
#[inline]
#[must_use]
pub fn should_prefer_full_rebuild(changed_files: usize, total_files: usize) -> bool {
    total_files >= 64 && corpus_churn_ratio(changed_files, total_files) >= 0.35
}

/// Validates strictly monotonic snapshot generation transitions (`next == prev + 1` or `next > prev`).
#[inline]
#[must_use]
pub fn is_valid_generation_advance(prev_gen: u64, next_gen: u64) -> bool {
    next_gen > prev_gen
}

/// Computes activity-scaled idle lease in seconds (`base_secs..=max_secs`) so busy roots resist eviction.
#[inline]
#[must_use]
pub fn scaled_idle_lease_secs(base_secs: u64, recent_lookups: u64, max_secs: u64) -> u64 {
    let bonus = recent_lookups.min(60).saturating_mul(15);
    clamp_root_quota_bytes(base_secs.saturating_add(bonus), base_secs, max_secs)
}

/// Computes warmup priority score (higher = warmer/smaller root admitted earlier).
#[inline]
#[must_use]
pub fn warmup_priority_score(recent_hits: u64, estimated_mib: u64) -> u64 {
    let denom = estimated_mib.max(1);
    recent_hits.saturating_add(1).saturating_mul(100) / denom
}

/// Returns `true` if a new cold-miss request falls inside an in-flight build coalescing window.
#[inline]
#[must_use]
pub fn within_cold_coalesce_window(started_ms: u64, now_ms: u64, window_ms: u64) -> bool {
    now_ms.saturating_sub(started_ms) < window_ms
}

/// Computes TTL decay weight (`0.0..=1.0`) for aging cached entries.
#[inline]
#[must_use]
pub fn ttl_decay_weight(age_secs: u64, ttl_secs: u64) -> f64 {
    if ttl_secs == 0 || age_secs >= ttl_secs {
        return 0.0;
    }
    (1.0 - (age_secs as f64 / ttl_secs as f64)).clamp(0.0, 1.0)
}

/// Computes bytes that must be evicted so `used_bytes + incoming_bytes <= global_target`.
#[inline]
#[must_use]
pub fn eviction_deficit_bytes(global_target: u64, used_bytes: u64, incoming_bytes: u64) -> u64 {
    used_bytes
        .saturating_add(incoming_bytes)
        .saturating_sub(global_target)
}

/// Overflow-safe staged admission peak estimator (`existing + incoming`).
#[inline]
#[must_use]
pub fn staged_admission_peak_bytes(existing_bytes: u64, incoming_bytes: u64) -> u64 {
    existing_bytes.saturating_add(incoming_bytes)
}

/// Returns `true` if a root is still within its rebuild cooldown window to prevent thrashing.
#[inline]
#[must_use]
pub fn in_rebuild_cooldown(last_rebuild_ms: u64, now_ms: u64, cooldown_ms: u64) -> bool {
    now_ms.saturating_sub(last_rebuild_ms) < cooldown_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_global_cache_bytes(1000, 500), 500);
        assert_eq!(remaining_global_cache_bytes(1000, 1500), 0);
        assert_eq!(clamp_root_quota_bytes(10, 64, 1024), 64);
        assert_eq!(clamp_root_quota_bytes(9999, 64, 1024), 1024);
        assert_ne!(root_key_fingerprint64("/repo/a"), root_key_fingerprint64("/repo/b"));

        assert_eq!(allocate_root_quota_bytes(3000, 3, 256, 2000), 1000);
        assert!(should_prefer_full_rebuild(40, 100));
        assert!(!should_prefer_full_rebuild(5, 100));
        assert!(is_valid_generation_advance(1, 2));
        assert!(!is_valid_generation_advance(2, 2));
        assert!(scaled_idle_lease_secs(900, 20, 3600) > 900);
        assert!(warmup_priority_score(50, 10) > warmup_priority_score(2, 500));
        assert!(within_cold_coalesce_window(1000, 1500, 2000));
        assert!(!within_cold_coalesce_window(1000, 3500, 2000));
        assert!((ttl_decay_weight(50, 100) - 0.5).abs() < 1e-9);
        assert_eq!(eviction_deficit_bytes(1000, 800, 400), 200);
        assert_eq!(eviction_deficit_bytes(1000, 400, 200), 0);
        assert!(in_rebuild_cooldown(5000, 5200, 1000));
    }
}
