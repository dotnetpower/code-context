//! Pure-Rust Git worktree isolation & cross-platform WSL/Windows path guard kernels for `code-context`.
//!
//! Provides cross-platform WSL/Windows drive path normalization, UNC/NUL/traversal rejection,
//! strict parent-root containment verification, isolated worktree quota allocation,
//! orphan worktree expiry detection, branch slug validation, and system-dir protection.
#![deny(clippy::all)]

#[inline]
#[must_use]
pub fn normalize_worktree_label(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == '_' || c == ' ' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
        .collect()
}

#[inline]
#[must_use]
pub fn clamp_worktree_count(count: u64, min_wt: u64, max_wt: u64) -> u64 {
    if min_wt <= max_wt {
        count.clamp(min_wt, max_wt)
    } else {
        count.clamp(max_wt, min_wt)
    }
}

#[inline]
#[must_use]
pub fn remaining_worktree_slots(max_slots: u64, used_slots: u64) -> u64 {
    max_slots.saturating_sub(used_slots)
}

/// Normalizes Windows `C:\foo\bar` paths to canonical WSL `/mnt/c/foo/bar` form; leaves POSIX paths clean.
#[must_use]
pub fn normalize_cross_platform_root(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = trimmed[3..].replace('\\', "/");
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            return format!("/mnt/{drive}");
        }
        return format!("/mnt/{drive}/{rest}");
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.len() > 1 {
        normalized.trim_end_matches('/').to_owned()
    } else {
        normalized
    }
}

/// Returns `true` iff a candidate worktree root path is free of NUL/control chars, UNC prefixes,
/// `..` traversal, and forbidden kernel/system directories.
#[must_use]
pub fn is_safe_worktree_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
    {
        return false;
    }
    let norm = normalize_cross_platform_root(trimmed);
    if !norm.starts_with('/') {
        return false;
    }
    if norm == "/"
        || norm == "/proc"
        || norm.starts_with("/proc/")
        || norm == "/sys"
        || norm.starts_with("/sys/")
        || norm == "/dev"
        || norm.starts_with("/dev/")
        || norm.contains("/.git/")
        || norm.ends_with("/.git")
    {
        return false;
    }
    !norm.split('/').any(|seg| seg == "..")
}

/// Verifies that `child_worktree` resides strictly beneath `parent_root` (no equality/cycle, no prefix collision).
#[must_use]
pub fn is_strict_child_worktree(parent_root: &str, child_worktree: &str) -> bool {
    if !is_safe_worktree_path(parent_root) || !is_safe_worktree_path(child_worktree) {
        return false;
    }
    let p = normalize_cross_platform_root(parent_root);
    let c = normalize_cross_platform_root(child_worktree);
    if p == c {
        return false;
    }
    c.strip_prefix(&p)
        .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
}

/// Computes an isolated per-worktree memory quota bounded by `[min_bytes, parent_budget / 2]`.
#[inline]
#[must_use]
pub fn isolated_worktree_quota_bytes(
    parent_budget: u64,
    active_worktrees: usize,
    min_bytes: u64,
) -> u64 {
    let denom = clamp_worktree_count(active_worktrees as u64, 1, 32);
    let max_each = (parent_budget / 2).max(min_bytes);
    let share = parent_budget / denom;
    crate::cache_governance::clamp_root_quota_bytes(share, min_bytes, max_each)
}

/// Returns `true` when an inactive worktree has exceeded its orphan expiry TTL.
#[inline]
#[must_use]
pub fn is_orphan_worktree_expired(last_used_secs: u64, now_secs: u64, ttl_secs: u64) -> bool {
    now_secs.saturating_sub(last_used_secs) >= ttl_secs
}

/// Validates a Git branch or worktree slug identifier against injection and traversal.
#[must_use]
pub fn is_safe_worktree_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= 128
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("@{")
        && !branch.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'\\' | b':' | b'?' | b'*' | b'[' | b'~' | b'^'))
}

/// Strips verbose parent prefix for compact worktree labels in status/UI output.
#[must_use]
pub fn compact_worktree_display(parent_root: &str, worktree_path: &str) -> String {
    let p = normalize_cross_platform_root(parent_root);
    let c = normalize_cross_platform_root(worktree_path);
    if let Some(rel) = c.strip_prefix(&p).and_then(|r| r.strip_prefix('/'))
        && !rel.is_empty()
    {
        return rel.to_owned();
    }
    worktree_path.to_owned()
}

/// Counts relative nesting depth of `child_worktree` beneath `parent_root` (`None` if not a strict child).
#[must_use]
pub fn worktree_relative_depth(parent_root: &str, child_worktree: &str) -> Option<usize> {
    if !is_strict_child_worktree(parent_root, child_worktree) {
        return None;
    }
    let p = normalize_cross_platform_root(parent_root);
    let c = normalize_cross_platform_root(child_worktree);
    let rel = c.strip_prefix(&p)?.strip_prefix('/')?;
    Some(rel.split('/').filter(|s| !s.is_empty()).count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(normalize_worktree_label("  Feature_A  "), "feature-a");
        assert_eq!(clamp_worktree_count(0, 1, 32), 1);
        assert_eq!(clamp_worktree_count(99, 1, 32), 32);
        assert_eq!(remaining_worktree_slots(16, 0), 16);
        assert_eq!(remaining_worktree_slots(16, 4), 12);

        assert_eq!(normalize_cross_platform_root("C:\\Users\\dev\\repo\\"), "/mnt/c/Users/dev/repo");
        assert!(is_safe_worktree_path("/home/dev/repo.worktrees/feat-1"));
        assert!(!is_safe_worktree_path("\\\\wsl.localhost\\Ubuntu\\etc"));
        assert!(!is_safe_worktree_path("/home/dev/../etc"));
        assert!(!is_safe_worktree_path("/proc/self"));
        assert!(!is_safe_worktree_path("/repo/.git/worktrees/a"));
        assert!(is_strict_child_worktree("/home/dev/repo", "/home/dev/repo/wt/a"));
        assert!(!is_strict_child_worktree("/home/dev/repo", "/home/dev/repo"));
        assert!(!is_strict_child_worktree("/home/dev/repo", "/home/dev/repo2/a"));
        assert_eq!(worktree_relative_depth("/home/dev/repo", "/home/dev/repo/wt/a"), Some(2));
        assert!(is_safe_worktree_branch("feat/worktree-guard"));
        assert!(!is_safe_worktree_branch("--delete"));
        assert!(!is_safe_worktree_branch("a..b"));
        assert_eq!(compact_worktree_display("/home/dev/repo", "/home/dev/repo/wt/a"), "wt/a");
        assert!(is_orphan_worktree_expired(100, 1000, 600));
    }
}
