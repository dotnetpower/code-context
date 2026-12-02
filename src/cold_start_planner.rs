//! Pure-Rust cold-start warmup, 3-tier squeeze & monorepo admission planner kernels for `code-context`.
//!
//! Estimates cold-load duration, ranks priority warmup directories, simulates 3-tier memory
//! squeeze preserving Tier-0 core code, verifies cold-load memory headroom, decides cold-miss
//! direct read vs background warm fallback, and detects oversized monorepos.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn remaining_cold_headroom_bytes(available: u64, required: u64) -> u64 {
    available.saturating_sub(required)
}

#[inline]
#[must_use]
pub fn clamp_io_loader_workers(workers: u64, min_io: u64, max_io: u64) -> u64 {
    if min_io <= max_io {
        workers.clamp(min_io, max_io)
    } else {
        workers.clamp(max_io, min_io)
    }
}

#[inline]
#[must_use]
pub fn clamp_squeeze_ratio(ratio: f64, lo: f64, hi: f64) -> f64 {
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

/// Estimates cold-load wall time in milliseconds from file count and source bytes.
#[inline]
#[must_use]
pub fn estimate_cold_load_ms(file_count: usize, source_bytes: u64, io_workers: usize) -> u64 {
    let w = clamp_io_loader_workers(io_workers as u64, 1, 16);
    let open_cost_ms = (file_count as u64) / (w.saturating_mul(12)).max(1);
    let read_cost_ms = (source_bytes / (1024 * 1024)).saturating_mul(4) / w.min(4);
    open_cost_ms.saturating_add(read_cost_ms).max(1)
}

/// Ranks top-level directories for priority cold-start warming (`src`/`crates`/`packages`/`apps` first).
#[must_use]
pub fn rank_warmup_directories(dirs: &[&str]) -> Vec<String> {
    let score = |d: &str| -> u8 {
        match d.to_ascii_lowercase().as_str() {
            "src" | "crates" | "packages" | "apps" | "services" | "lib" | "pkg" | "cmd" => 0,
            "docs" | "config" | "scripts" => 1,
            "tests" | "test" | "spec" => 2,
            _ => 3,
        }
    };
    let mut items: Vec<String> = dirs.iter().map(|s| (*s).to_owned()).collect();
    items.sort_unstable_by(|a, b| score(a).cmp(&score(b)).then_with(|| a.cmp(b)));
    items.dedup();
    items
}

/// Simulates 3-tier staged squeeze (`tier0`, `tier1`, `tier2` bytes vs `budget`) returning kept bytes per tier.
#[must_use]
pub fn simulate_three_tier_squeeze(
    tier0_bytes: u64,
    tier1_bytes: u64,
    tier2_bytes: u64,
    budget_bytes: u64,
) -> (u64, u64, u64) {
    let kept0 = tier0_bytes.min(budget_bytes);
    let rem1 = remaining_cold_headroom_bytes(budget_bytes, kept0);
    let kept1 = tier1_bytes.min(rem1);
    let rem2 = remaining_cold_headroom_bytes(rem1, kept1);
    let kept2 = tier2_bytes.min(rem2);
    (kept0, kept1, kept2)
}

/// Estimates resident memory footprint (source + trigram postings multiplier ~2.4x).
#[inline]
#[must_use]
pub fn estimate_resident_peak_bytes(source_bytes: u64, indexed: bool) -> u64 {
    if indexed {
        source_bytes.saturating_mul(24) / 10
    } else {
        source_bytes.saturating_mul(12) / 10
    }
}

/// Pre-load admission check: returns `true` if estimated resident peak fits inside available headroom.
#[inline]
#[must_use]
pub fn admit_cold_load(source_bytes: u64, available_headroom: u64, indexed: bool) -> bool {
    let peak = estimate_resident_peak_bytes(source_bytes, indexed);
    peak <= available_headroom
}

/// Returns `true` when a cold-miss `code_read` should serve directly from disk without waiting for index build.
#[inline]
#[must_use]
pub fn should_serve_cold_direct_read(file_bytes: u64, max_file_bytes: u64) -> bool {
    file_bytes <= max_file_bytes
}

/// Detects oversized monorepos (> 50k files or > 512 MiB source) that benefit from explicit scope registration.
#[inline]
#[must_use]
pub fn needs_monorepo_scoping(file_count: usize, source_bytes: u64) -> bool {
    file_count > 50_000 || source_bytes > 512 * 1024 * 1024
}

/// Formats a concise 1-line cold-load guidance message.
#[must_use]
pub fn format_cold_load_notice(file_count: usize, source_mib: u64, eta_ms: u64) -> String {
    format!("COLD_LOAD queued: files={file_count} source={source_mib}MiB eta~{eta_ms}ms; continue with 1 host read")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_cold_headroom_bytes(1024, 0), 1024);
        assert_eq!(clamp_io_loader_workers(64, 1, 16), 16);
        assert_eq!(clamp_squeeze_ratio(f64::NAN, 0.0, 1.0), 0.0);

        assert!(estimate_cold_load_ms(5000, 100 * 1024 * 1024, 4) >= 1);
        assert_eq!(
            rank_warmup_directories(&["tests", "docs", "src", "misc", "src"]),
            vec!["src", "docs", "tests", "misc"]
        );
        assert_eq!(simulate_three_tier_squeeze(400, 300, 300, 550), (400, 150, 0));
        assert!(admit_cold_load(100, 300, true));
        assert!(!admit_cold_load(200, 300, true));
        assert!(should_serve_cold_direct_read(8192, 1_048_576));
        assert!(needs_monorepo_scoping(60_000, 100));
        assert!(format_cold_load_notice(120, 12, 45).contains("COLD_LOAD queued"));
    }
}
