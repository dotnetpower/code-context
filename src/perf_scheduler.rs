//! Pure-Rust adaptive performance, concurrency & backpressure kernels for `code-context`.
//!
//! Provides FNV-1a sharding/fingerprints, adaptive worker sizing, byte-weighted balanced
//! file partitioning, exponential backoff with deterministic jitter, adaptive watcher debounce,
//! O(1) fixed-ring p50/p95/p99 latency tracking, hybrid LRU+Cost eviction scoring,
//! per-root circuit breaker state machine, and memory watermark backpressure gating.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn fnv1a_payload_fingerprint(payload: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in payload.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_u64_bounds(value: u64, min_val: u64, max_val: u64) -> u64 {
    if min_val <= max_val {
        value.clamp(min_val, max_val)
    } else {
        value.clamp(max_val, min_val)
    }
}

#[inline]
#[must_use]
pub fn remaining_byte_budget(limit_bytes: u64, used_bytes: u64) -> u64 {
    limit_bytes.saturating_sub(used_bytes)
}

/// Computes optimal parallel worker count from corpus bytes, chunk threshold, CPU cap, and pressure level (0..=3).
#[inline]
#[must_use]
pub fn adaptive_worker_count(
    corpus_bytes: usize,
    chunk_bytes: usize,
    max_workers: usize,
    pressure_level: u8,
) -> usize {
    if max_workers <= 1 || corpus_bytes == 0 || chunk_bytes == 0 {
        return 1;
    }
    let by_size = (corpus_bytes / chunk_bytes).max(1);
    let pressure_cap = match pressure_level {
        0 => max_workers,
        1 => (max_workers * 3 / 4).max(1),
        2 => (max_workers / 2).max(1),
        _ => 1,
    };
    clamp_u64_bounds(by_size as u64, 1, pressure_cap.min(max_workers) as u64) as usize
}

/// Partitions `(file_id, byte_len)` items into `workers` byte-balanced buckets using LPT greedy scheduling,
/// eliminating single-large-file tail latency while preserving deterministic per-bucket ID order.
#[must_use]
pub fn partition_by_byte_weight(items: &[(usize, usize)], workers: usize) -> Vec<Vec<usize>> {
    let bucket_count = workers.max(1).min(items.len().max(1));
    if bucket_count <= 1 {
        return vec![items.iter().map(|&(id, _)| id).collect()];
    }
    let mut ranked: Vec<(usize, usize)> = items.to_vec();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut loads = vec![0u64; bucket_count];
    let mut buckets: Vec<Vec<usize>> = (0..bucket_count)
        .map(|_| Vec::with_capacity(items.len() / bucket_count + 2))
        .collect();
    for (id, weight) in ranked {
        let mut best_idx = 0usize;
        let mut best_load = loads[0];
        for (idx, &load) in loads.iter().enumerate().skip(1) {
            if load < best_load {
                best_load = load;
                best_idx = idx;
            }
        }
        loads[best_idx] = loads[best_idx].saturating_add(weight as u64);
        buckets[best_idx].push(id);
    }
    for bucket in &mut buckets {
        bucket.sort_unstable();
    }
    buckets.retain(|b| !b.is_empty());
    buckets
}

/// Exponential backoff with deterministic FNV jitter bounded by `[base_ms, max_ms]`.
#[inline]
#[must_use]
pub fn exponential_backoff_ms(base_ms: u64, attempt: u32, max_ms: u64, seed: &str) -> u64 {
    let shift = attempt.min(20);
    let raw = base_ms.saturating_mul(1u64 << shift);
    let capped = clamp_u64_bounds(raw, base_ms.min(max_ms), max_ms);
    let jitter_span = (capped / 5).max(1);
    let jitter = fnv1a_payload_fingerprint(seed) % jitter_span;
    clamp_u64_bounds(capped.saturating_add(jitter), base_ms.min(max_ms), max_ms)
}

/// Computes adaptive watcher debounce delay (`min_ms..=max_ms`) scaling smoothly with burst event density.
#[inline]
#[must_use]
pub fn adaptive_debounce_ms(burst_events: usize, min_ms: u64, max_ms: u64) -> u64 {
    let extra = match burst_events {
        0..=4 => 0,
        5..=32 => 50,
        33..=128 => 150,
        129..=512 => 350,
        _ => max_ms,
    };
    clamp_u64_bounds(min_ms.saturating_add(extra), min_ms, max_ms)
}

/// Classifies memory watermark backpressure level: `0` (normal), `1` (elevated >= target),
/// `2` (high >= high), `3` (critical >= max).
#[inline]
#[must_use]
pub fn backpressure_level(used: usize, target: usize, high: usize, max: usize) -> u8 {
    if max > 0 && used >= max {
        3
    } else if high > 0 && used >= high {
        2
    } else if target > 0 && used >= target {
        1
    } else {
        0
    }
}

/// Returns `true` if background prewarming is safe to admit under current backpressure and pending count.
#[inline]
#[must_use]
pub fn allow_background_prewarm(pressure_level: u8, active_bg_jobs: usize, max_bg_jobs: usize) -> bool {
    pressure_level == 0 && active_bg_jobs < max_bg_jobs
}

/// Hybrid LRU + Cost eviction priority score (higher = better candidate to evict first).
#[inline]
#[must_use]
pub fn eviction_priority_score(idle_secs: u64, owned_bytes: usize, recent_lookups: u64) -> u64 {
    let mib = (owned_bytes as u64 / (1024 * 1024)).max(1);
    let activity_divisor = recent_lookups.min(64).saturating_add(1);
    idle_secs.saturating_add(1).saturating_mul(mib) / activity_divisor
}

/// Computes bounded incremental batch size based on dirty paths and pressure level.
#[inline]
#[must_use]
pub fn planned_reconcile_batch(dirty_count: usize, max_batch: usize, pressure_level: u8) -> usize {
    let cap = match pressure_level {
        0 => max_batch,
        1 => (max_batch / 2).max(64),
        _ => (max_batch / 4).max(32),
    };
    dirty_count.min(cap).max(usize::from(dirty_count > 0))
}

/// Deterministic shard index for lock striping.
#[inline]
#[must_use]
pub fn shard_index(key: &str, shard_count: usize) -> usize {
    if shard_count <= 1 {
        return 0;
    }
    (fnv1a_payload_fingerprint(key) as usize) % shard_count
}

/// Zero-division-safe throughput estimator in MB/s.
#[inline]
#[must_use]
pub fn throughput_mb_per_sec(bytes: usize, elapsed_us: u64) -> f64 {
    if elapsed_us == 0 {
        return 0.0;
    }
    let val = (bytes as f64 / (1024.0 * 1024.0)) / (elapsed_us as f64 / 1_000_000.0);
    if val.is_finite() { val.max(0.0) } else { 0.0 }
}

/// Fixed-capacity O(1)-memory sliding-window latency tracker computing p50/p95/p99 in microseconds.
#[derive(Clone, Debug)]
pub struct LatencyRing<const N: usize> {
    samples_us: [u64; N],
    len: usize,
    cursor: usize,
}

impl<const N: usize> Default for LatencyRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> LatencyRing<N> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples_us: [0; N],
            len: 0,
            cursor: 0,
        }
    }

    pub fn record_us(&mut self, us: u64) {
        if N == 0 {
            return;
        }
        self.samples_us[self.cursor] = us;
        self.cursor = (self.cursor + 1) % N;
        if self.len < N {
            self.len += 1;
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn percentiles_us(&self) -> (u64, u64, u64) {
        if self.len == 0 {
            return (0, 0, 0);
        }
        let mut sorted = Vec::with_capacity(self.len);
        sorted.extend_from_slice(&self.samples_us[..self.len]);
        sorted.sort_unstable();
        let pick = |pct: usize| -> u64 {
            let idx = (sorted.len().saturating_mul(pct))
                .div_ceil(100)
                .saturating_sub(1)
                .min(sorted.len() - 1);
            sorted[idx]
        };
        (pick(50), pick(95), pick(99))
    }
}

/// Deterministic per-root circuit breaker (`Closed` -> `Open` -> `HalfOpen`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Clone, Debug)]
pub struct RootCircuitBreaker {
    failures: u32,
    threshold: u32,
    cooldown_secs: u64,
    opened_at_unix: u64,
}

impl RootCircuitBreaker {
    #[must_use]
    pub const fn new(threshold: u32, cooldown_secs: u64) -> Self {
        Self {
            failures: 0,
            threshold: if threshold == 0 { 1 } else { threshold },
            cooldown_secs: if cooldown_secs == 0 { 1 } else { cooldown_secs },
            opened_at_unix: 0,
        }
    }

    #[must_use]
    pub fn state(&self, now_unix: u64) -> BreakerState {
        if self.failures < self.threshold {
            return BreakerState::Closed;
        }
        if now_unix.saturating_sub(self.opened_at_unix) >= self.cooldown_secs {
            BreakerState::HalfOpen
        } else {
            BreakerState::Open
        }
    }

    pub fn record_failure(&mut self, now_unix: u64) {
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.threshold {
            self.opened_at_unix = now_unix;
        }
    }

    pub fn record_success(&mut self) {
        self.failures = 0;
        self.opened_at_unix = 0;
    }

    #[must_use]
    pub fn failure_count(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(fnv1a_payload_fingerprint("a"), fnv1a_payload_fingerprint("b"));
        assert_eq!(clamp_u64_bounds(10, 50, 800), 50);
        assert_eq!(clamp_u64_bounds(9999, 50, 800), 800);
        assert_eq!(remaining_byte_budget(1000, 250), 750);
        assert_eq!(remaining_byte_budget(1000, 1500), 0);

        assert_eq!(adaptive_worker_count(1024, 65_536, 8, 0), 1);
        assert_eq!(adaptive_worker_count(10_000_000, 65_536, 8, 0), 8);
        assert_eq!(adaptive_worker_count(10_000_000, 65_536, 8, 3), 1);

        let parts = partition_by_byte_weight(&[(0, 1000), (1, 500), (2, 400), (3, 300), (4, 200)], 2);
        assert_eq!(parts.len(), 2);
        let mut flat: Vec<usize> = parts.into_iter().flatten().collect();
        flat.sort_unstable();
        assert_eq!(flat, vec![0, 1, 2, 3, 4]);

        let d0 = exponential_backoff_ms(100, 0, 5000, "r1");
        let d8 = exponential_backoff_ms(100, 8, 5000, "r1");
        assert!((100..=120).contains(&d0));
        assert_eq!(d8, 5000);
        assert_eq!(adaptive_debounce_ms(2, 50, 800), 50);
        assert_eq!(adaptive_debounce_ms(1000, 50, 800), 800);
        assert_eq!(backpressure_level(900, 750, 875, 1000), 2);
        assert!(allow_background_prewarm(0, 1, 2));
        assert!(!allow_background_prewarm(1, 0, 2));
        assert!(eviction_priority_score(600, 100 * 1024 * 1024, 0) > eviction_priority_score(10, 10 * 1024 * 1024, 20));

        let mut ring = LatencyRing::<8>::new();
        for v in [10, 20, 30, 40, 50, 60, 70, 1000] {
            ring.record_us(v);
        }
        let (p50, p95, p99) = ring.percentiles_us();
        assert!(p50 <= p95 && p95 <= p99);

        let mut cb = RootCircuitBreaker::new(3, 30);
        assert_eq!(cb.state(100), BreakerState::Closed);
        cb.record_failure(100);
        cb.record_failure(101);
        cb.record_failure(102);
        assert_eq!(cb.state(110), BreakerState::Open);
        assert_eq!(cb.state(135), BreakerState::HalfOpen);
        cb.record_success();
        assert_eq!(cb.state(136), BreakerState::Closed);
    }
}
