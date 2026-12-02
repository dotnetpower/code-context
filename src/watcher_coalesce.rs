//! Pure-Rust filesystem watcher event coalescing, noise filtering & storm recovery kernels for `code-context`.
//!
//! Cancels transient `Create -> Modify -> Delete` sequences, filters editor swap/temp files,
//! detects directory-level event storms (`git checkout` / `npm install`), tracks inotify watch
//! descriptor headroom, and detects atomic-save temp-to-target renames.
#![deny(clippy::all)]

use std::collections::BTreeMap;

#[inline]
#[must_use]
pub fn remaining_watch_descriptors(max_watches: u64, used_watches: u64) -> u64 {
    max_watches.saturating_sub(used_watches)
}

#[inline]
#[must_use]
pub fn clamp_coalesce_window_ms(ms: u64, min_ms: u64, max_ms: u64) -> u64 {
    if min_ms <= max_ms {
        ms.clamp(min_ms, max_ms)
    } else {
        ms.clamp(max_ms, min_ms)
    }
}

#[inline]
#[must_use]
pub fn normalize_watcher_key(raw: &str) -> String {
    raw.trim().to_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEventKind {
    Create,
    Modify,
    Delete,
}

/// Coalesces a sequence of `(path, WatchEventKind)` events per path, canceling ephemeral
/// `Create -> ... -> Delete` lifetimes and skipping editor temp/swap noise.
#[must_use]
pub fn coalesce_path_events(events: &[(&str, WatchEventKind)]) -> BTreeMap<String, WatchEventKind> {
    let mut state: BTreeMap<String, (bool, WatchEventKind)> = BTreeMap::new();
    for &(path, kind) in events {
        if is_editor_temp_noise(path) {
            continue;
        }
        let key = path.trim().to_owned();
        if key.is_empty() {
            continue;
        }
        match state.get(&key).copied() {
            None => {
                state.insert(key, (kind == WatchEventKind::Create, kind));
            }
            Some((created_in_batch, prev)) => match (created_in_batch, prev, kind) {
                (true, _, WatchEventKind::Delete) => {
                    // Created and deleted within the same coalesce window -> net no-op.
                    state.remove(&key);
                }
                (true, _, WatchEventKind::Modify | WatchEventKind::Create) => {
                    state.insert(key, (true, WatchEventKind::Create));
                }
                (false, WatchEventKind::Delete, WatchEventKind::Create) => {
                    // Deleted then recreated (atomic save) -> net Modify.
                    state.insert(key, (false, WatchEventKind::Modify));
                }
                (false, _, next) => {
                    state.insert(key, (false, next));
                }
            },
        }
    }
    state.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// Returns `true` for editor swap, backup, or atomic-write temporary filenames.
#[must_use]
pub fn is_editor_temp_noise(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = normalize_watcher_key(name);
    lower.is_empty()
        || lower == "4913"
        || lower.ends_with(".swp")
        || lower.ends_with(".swo")
        || lower.ends_with(".swx")
        || lower.ends_with(".tmp")
        || lower.ends_with(".part")
        || lower.ends_with(".crdownload")
        || lower.ends_with('~')
        || lower.starts_with(".#")
        || (lower.starts_with('#') && lower.ends_with('#'))
}

/// Detects directory-level event storms where a single directory receives `>= threshold` events.
#[must_use]
pub fn detect_directory_storm(paths: &[&str], threshold: usize) -> Vec<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for &p in paths {
        let dir = p.rsplit_once('/').map_or(".", |(d, _)| d);
        *counts.entry(dir).or_insert(0) += 1;
    }
    let lim = threshold.max(1);
    counts
        .into_iter()
        .filter(|(_, c)| *c >= lim)
        .map(|(d, _)| d.to_owned())
        .collect()
}

/// Computes remaining inotify watch headroom ratio (`0.0..=1.0`) and warns when below 15%.
#[inline]
#[must_use]
pub fn inotify_headroom_low(used_watches: u64, max_watches: u64) -> bool {
    if max_watches == 0 {
        return true;
    }
    let rem = remaining_watch_descriptors(max_watches, used_watches);
    rem.saturating_mul(100) < max_watches.saturating_mul(15)
}

/// Detects an atomic-save rename pair (temp/swap filename renamed onto a real target path).
#[inline]
#[must_use]
pub fn is_atomic_save_rename(from_path: &str, to_path: &str) -> bool {
    is_editor_temp_noise(from_path) && !is_editor_temp_noise(to_path)
}

/// Computes event reduction ratio (`1.0 - coalesced / raw`) in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn coalesce_reduction_ratio(raw_events: usize, coalesced_events: usize) -> f64 {
    if raw_events == 0 {
        return 0.0;
    }
    let kept = coalesced_events.min(raw_events) as f64;
    (1.0 - kept / raw_events as f64).clamp(0.0, 1.0)
}

/// Decides whether an overflow or massive dirty set should escalate to a full inventory scan.
#[inline]
#[must_use]
pub fn should_escalate_full_rescan(overflowed: bool, dirty_paths: usize, max_targeted: usize) -> bool {
    overflowed || dirty_paths > max_targeted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(remaining_watch_descriptors(50_000, 0), 50_000);
        assert_eq!(clamp_coalesce_window_ms(10, 50, 800), 50);
        assert_eq!(normalize_watcher_key("  SRC/Main.RS  "), "src/main.rs");

        let coalesced = coalesce_path_events(&[
            ("src/tmp_file.rs", WatchEventKind::Create),
            ("src/tmp_file.rs", WatchEventKind::Modify),
            ("src/tmp_file.rs", WatchEventKind::Delete),
            ("src/live.rs", WatchEventKind::Delete),
            ("src/live.rs", WatchEventKind::Create),
            ("src/.main.rs.swp", WatchEventKind::Modify),
        ]);
        assert!(!coalesced.contains_key("src/tmp_file.rs"));
        assert!(!coalesced.contains_key("src/.main.rs.swp"));
        assert_eq!(coalesced.get("src/live.rs"), Some(&WatchEventKind::Modify));

        let storms = detect_directory_storm(&["src/a.rs", "src/b.rs", "src/c.rs", "docs/x.md"], 3);
        assert_eq!(storms, vec!["src"]);
        assert!(inotify_headroom_low(45_000, 50_000));
        assert!(!inotify_headroom_low(10_000, 50_000));
        assert!(is_atomic_save_rename("src/main.rs.tmp", "src/main.rs"));
        assert!((coalesce_reduction_ratio(10, 2) - 0.8).abs() < 1e-9);
        assert!(should_escalate_full_rescan(false, 2000, 1000));
    }
}
