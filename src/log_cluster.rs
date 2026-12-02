//! Pure-Rust Drain-lite log template mining & error-burst clustering kernels for `code-context`.
//!
//! Extracts structural log templates by replacing volatile tokens (ISO timestamps, IPv4s, UUIDs,
//! hex addresses, numbers) with `<*>`, clusters massive logs in O(N) time with bounded template
//! cardinality, ranks FATAL/ERROR clusters first, detects error bursts, and formats within `<8 KiB`.
#![deny(clippy::all)]

use std::collections::HashMap;

const MAX_TRACKED_TEMPLATES: usize = 512;

#[inline]
#[must_use]
pub fn log_template_hash64(template: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in template.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[inline]
#[must_use]
pub fn clamp_cluster_count(k: u64, min_k: u64, max_k: u64) -> u64 {
    if min_k <= max_k {
        k.clamp(min_k, max_k)
    } else {
        k.clamp(max_k, min_k)
    }
}

#[inline]
#[must_use]
pub fn remaining_cluster_bytes(max_bytes: u64, used_bytes: u64) -> u64 {
    max_bytes.saturating_sub(used_bytes)
}

fn is_volatile_log_token(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\''));
    if t.is_empty() {
        return false;
    }
    // Pure integer / float / duration (e.g. 500, 12.34, 42ms, 10s)
    let stripped_unit = t.trim_end_matches("ms").trim_end_matches('s');
    if !stripped_unit.is_empty()
        && stripped_unit.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
        && stripped_unit.bytes().any(|b| b.is_ascii_digit())
    {
        return true;
    }
    // Hex pointer `0x...`
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }
    // IPv4 `a.b.c.d` (optional `:port`)
    let ip_part = t.split(':').next().unwrap_or(t);
    if ip_part.split('.').count() == 4
        && ip_part.split('.').all(|seg| !seg.is_empty() && seg.len() <= 3 && seg.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    // ISO timestamp or UUID
    let b = t.as_bytes();
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' && b[0..4].iter().all(u8::is_ascii_digit) {
        return true;
    }
    if b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter().enumerate().all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
    {
        return true;
    }
    false
}

/// Normalizes a single log line into a structural Drain-lite template with `<*>` wildcards.
#[must_use]
pub fn extract_log_template(line: &str) -> String {
    let bounded = if line.len() > 256 {
        let mut end = 256;
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    } else {
        line
    };
    let mut parts: Vec<&str> = Vec::new();
    for tok in bounded.split_whitespace() {
        if is_volatile_log_token(tok) {
            if parts.last() != Some(&"<*>") {
                parts.push("<*>");
            }
        } else {
            parts.push(tok);
        }
    }
    parts.join(" ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogCluster {
    pub severity: u8, // 3=FATAL, 2=ERROR, 1=WARN, 0=INFO
    pub count: usize,
    pub first_line: usize,
    pub last_line: usize,
    pub template: String,
}

fn classify_line_severity(line_lower: &str) -> u8 {
    if line_lower.contains("fatal") || line_lower.contains("panic") || line_lower.contains("oom") {
        3
    } else if line_lower.contains("error") || line_lower.contains("exception") || line_lower.contains("failed") {
        2
    } else if line_lower.contains("warn") || line_lower.contains("deprecated") {
        1
    } else {
        0
    }
}

/// Clusters multi-line logs into at most `max_k` representative structural templates ranked by
/// severity (`FATAL > ERROR > WARN > INFO`) then frequency.
#[must_use]
pub fn cluster_log_lines(log_text: &str, max_k: usize) -> Vec<LogCluster> {
    let cap = clamp_cluster_count(max_k as u64, 1, 64) as usize;
    let mut index: HashMap<u64, usize> = HashMap::new();
    let mut clusters: Vec<LogCluster> = Vec::new();
    for (idx, raw) in log_text.lines().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().all(|b| matches!(b, b'-' | b'=' | b'_' | b'*')) {
            continue;
        }
        let template = extract_log_template(trimmed);
        if template.is_empty() {
            continue;
        }
        let hash = log_template_hash64(&template);
        let line_no = idx + 1;
        if let Some(&slot) = index.get(&hash) {
            let c = &mut clusters[slot];
            c.count = c.count.saturating_add(1);
            c.last_line = line_no;
        } else if clusters.len() < MAX_TRACKED_TEMPLATES {
            let sev = classify_line_severity(&trimmed.to_ascii_lowercase());
            let slot = clusters.len();
            index.insert(hash, slot);
            clusters.push(LogCluster {
                severity: sev,
                count: 1,
                first_line: line_no,
                last_line: line_no,
                template,
            });
        }
    }
    clusters.sort_unstable_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.first_line.cmp(&b.first_line))
    });
    clusters.truncate(cap);
    clusters
}

/// Detects the earliest contiguous sliding window of `window_lines` containing `>= min_errors` error lines.
#[must_use]
pub fn detect_error_burst_window(
    log_text: &str,
    window_lines: usize,
    min_errors: usize,
) -> Option<(usize, usize)> {
    let win = window_lines.max(1);
    let need = min_errors.max(1);
    let mut err_lines: Vec<usize> = Vec::new();
    for (idx, line) in log_text.lines().enumerate() {
        if classify_line_severity(&line.to_ascii_lowercase()) >= 2 {
            err_lines.push(idx + 1);
        }
    }
    let mut left = 0usize;
    for right in 0..err_lines.len() {
        while err_lines[right].saturating_sub(err_lines[left]) >= win {
            left += 1;
        }
        if right - left + 1 >= need {
            return Some((err_lines[left], err_lines[right]));
        }
    }
    None
}

/// Formats ranked log clusters strictly within `max_bytes`.
#[must_use]
pub fn format_log_clusters(clusters: &[LogCluster], max_bytes: usize) -> String {
    if clusters.is_empty() || max_bytes < 16 {
        return String::new();
    }
    let budget = max_bytes as u64;
    let mut out = String::new();
    for c in clusters {
        let tag = match c.severity {
            3 => "FATAL",
            2 => "ERROR",
            1 => "WARN",
            _ => "INFO",
        };
        let line = format!(
            "[{} x{} L{}..{}] {}\n",
            tag, c.count, c.first_line, c.last_line, c.template
        );
        if remaining_cluster_bytes(budget, out.len() as u64) < line.len() as u64 {
            break;
        }
        out.push_str(&line);
    }
    out
}

/// Computes compression ratio (`1.0 - unique_clusters / raw_lines`) in `0.0..=1.0`.
#[inline]
#[must_use]
pub fn cluster_compression_ratio(raw_lines: usize, cluster_count: usize) -> f64 {
    if raw_lines == 0 {
        return 0.0;
    }
    let kept = cluster_count.min(raw_lines) as f64;
    (1.0 - kept / raw_lines as f64).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_ne!(log_template_hash64("err <*>"), log_template_hash64("ok <*>"));
        assert_eq!(clamp_cluster_count(999, 1, 32), 32);
        assert_eq!(remaining_cluster_bytes(2048, 0), 2048);

        let t1 = extract_log_template("2026-12-02T00:10:01Z ERROR timeout connecting 10.0.0.1:8080 after 500ms");
        let t2 = extract_log_template("2026-12-02T00:10:02Z ERROR timeout connecting 10.0.0.2:8080 after 950ms");
        assert_eq!(t1, t2);
        assert!(t1.contains("<*>"));

        let mut log = String::from("INFO boot ok\n");
        for i in 1..=20 {
            log.push_str(&format!("2026-12-02T00:10:{i:02}Z ERROR timeout connecting 10.0.0.{i}:8080 after {i}ms\n"));
        }
        log.push_str("FATAL panic at 0xdeadbeef\n");
        let clusters = cluster_log_lines(&log, 4);
        assert_eq!(clusters[0].severity, 3);
        assert_eq!(clusters[1].count, 20);
        assert_eq!(detect_error_burst_window(&log, 5, 3), Some((2, 4)));
        let formatted = format_log_clusters(&clusters, 256);
        assert!(formatted.len() <= 256);
        assert!(formatted.contains("[FATAL x1"));
        assert!(cluster_compression_ratio(100, 3) >= 0.96);
    }
}
