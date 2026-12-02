//! Pure-Rust agent session turn, token & compaction governance kernels for `code-context`.
//!
//! Provides dynamic tool inline budget scaling under context-window pressure,
//! compaction trigger predicates, consecutive reread-loop detection, subagent delegation
//! cost-benefit evaluation, token burn-rate & remaining-turn estimation, and session grading.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn remaining_window_tokens(window_limit: u64, used_tokens: u64) -> u64 {
    window_limit.saturating_sub(used_tokens)
}

#[inline]
#[must_use]
pub fn clamp_inline_tool_bytes(bytes: u64, min_bytes: u64, max_bytes: u64) -> u64 {
    if min_bytes <= max_bytes {
        bytes.clamp(min_bytes, max_bytes)
    } else {
        bytes.clamp(max_bytes, min_bytes)
    }
}

#[inline]
#[must_use]
pub fn clamp_window_fill_ratio(ratio: f64, lo: f64, hi: f64) -> f64 {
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

/// Computes context-window fill ratio in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn context_window_fill_ratio(used_tokens: u64, window_limit: u64) -> f64 {
    if window_limit == 0 {
        return 1.0;
    }
    clamp_window_fill_ratio(used_tokens as f64 / window_limit as f64, 0.0, 1.0)
}

/// Dynamically tightens tool inline byte budget (`7400 -> 5400 -> 3600`) as context window fills up.
#[inline]
#[must_use]
pub fn dynamic_tool_inline_budget(fill_ratio: f64) -> u64 {
    let f = clamp_window_fill_ratio(fill_ratio, 0.0, 1.0);
    let target = if f >= 0.85 {
        3_600
    } else if f >= 0.65 {
        5_400
    } else {
        7_400
    };
    clamp_inline_tool_bytes(target, 2_400, 7_400)
}

/// Returns `true` when session compaction should trigger (`fill >= 0.78` or `turns >= 45`).
#[inline]
#[must_use]
pub fn should_trigger_compaction(used_tokens: u64, window_limit: u64, turn_count: u32) -> bool {
    context_window_fill_ratio(used_tokens, window_limit) >= 0.78 || turn_count >= 45
}

/// Detects repetitive consecutive rereads of the same file exceeding `threshold`.
#[inline]
#[must_use]
pub fn is_reread_loop(consecutive_same_file_reads: u32, threshold: u32) -> bool {
    consecutive_same_file_reads >= threshold.max(2)
}

/// Evaluates whether delegating to a subagent saves net context tokens vs handling directly.
#[inline]
#[must_use]
pub fn should_delegate_subagent(
    estimated_direct_tokens: u64,
    subagent_overhead_tokens: u64,
    estimated_summary_tokens: u64,
) -> bool {
    let delegated = subagent_overhead_tokens.saturating_add(estimated_summary_tokens);
    estimated_direct_tokens > delegated.saturating_add(2_000)
}

/// Estimates average tokens burned per turn safely.
#[inline]
#[must_use]
pub fn tokens_per_turn_burn_rate(used_tokens: u64, turns: u32) -> u64 {
    if turns == 0 {
        return 0;
    }
    used_tokens / u64::from(turns)
}

/// Predicts remaining turns before hitting compaction threshold (`78%` of `window_limit`).
#[inline]
#[must_use]
pub fn estimated_remaining_turns(used_tokens: u64, window_limit: u64, burn_per_turn: u64) -> u64 {
    if burn_per_turn == 0 {
        return 0;
    }
    let trigger = (window_limit.saturating_mul(78)) / 100;
    remaining_window_tokens(trigger, used_tokens) / burn_per_turn
}

/// Adapts `max_matches_per_file` cap (`8 -> 4 -> 2`) as context pressure rises.
#[inline]
#[must_use]
pub fn adaptive_max_matches_per_file(fill_ratio: f64) -> usize {
    let f = clamp_window_fill_ratio(fill_ratio, 0.0, 1.0);
    if f >= 0.80 {
        2
    } else if f >= 0.55 {
        4
    } else {
        8
    }
}

/// Selects journal continuity state byte budget (`1024..=2048 B`) scaled by active blockers/decisions.
#[inline]
#[must_use]
pub fn journal_state_budget_bytes(active_entries: usize) -> usize {
    let desired = 1_024_u64.saturating_add((active_entries as u64).saturating_mul(128));
    clamp_inline_tool_bytes(desired, 1_024, 2_048) as usize
}

/// Grades session tool efficiency (`'A'`, `'B'`, `'C'`, `'D'`) from warm hit, adoption, and waste ratios.
#[must_use]
pub fn session_efficiency_grade(warm_hit_ratio: f64, adoption_ratio: f64, waste_ratio: f64) -> char {
    let w = clamp_window_fill_ratio(warm_hit_ratio, 0.0, 1.0);
    let a = clamp_window_fill_ratio(adoption_ratio, 0.0, 1.0);
    let waste = clamp_window_fill_ratio(waste_ratio, 0.0, 1.0);
    let score = (w * 0.45 + a * 0.45 - waste * 0.35).clamp(0.0, 1.0);
    if score >= 0.78 {
        'A'
    } else if score >= 0.58 {
        'B'
    } else if score >= 0.38 {
        'C'
    } else {
        'D'
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_window_tokens(200_000, 0), 200_000);
        assert_eq!(remaining_window_tokens(200_000, 136_000), 64_000);
        assert_eq!(remaining_window_tokens(200_000, 250_000), 0);
        assert_eq!(clamp_inline_tool_bytes(1000, 3200, 7400), 3200);
        assert_eq!(clamp_inline_tool_bytes(20000, 3200, 7400), 7400);
        assert_eq!(clamp_window_fill_ratio(f64::NAN, 0.0, 1.0), 0.0);

        assert_eq!(dynamic_tool_inline_budget(0.20), 7_400);
        assert_eq!(dynamic_tool_inline_budget(0.70), 5_400);
        assert_eq!(dynamic_tool_inline_budget(0.90), 3_600);
        assert!(should_trigger_compaction(160_000, 200_000, 10));
        assert!(should_trigger_compaction(10_000, 200_000, 50));
        assert!(!should_trigger_compaction(50_000, 200_000, 10));
        assert!(is_reread_loop(3, 3));
        assert!(should_delegate_subagent(40_000, 6_000, 4_000));
        assert!(!should_delegate_subagent(8_000, 6_000, 4_000));
        assert_eq!(tokens_per_turn_burn_rate(100_000, 10), 10_000);
        assert_eq!(estimated_remaining_turns(56_000, 200_000, 10_000), 10);
        assert_eq!(adaptive_max_matches_per_file(0.85), 2);
        assert_eq!(journal_state_budget_bytes(20), 2_048);
        assert_eq!(session_efficiency_grade(0.95, 0.90, 0.02), 'A');
        assert_eq!(session_efficiency_grade(0.20, 0.10, 0.50), 'D');
    }
}
