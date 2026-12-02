//! Pure-Rust multi-language symbol & Markdown outline extraction kernels for `code-context`.
//!
//! Generates GitHub-compatible Markdown heading slugs (with duplicate `-1`/`-2` disambiguation),
//! extracts concise single-pass symbol/heading outlines while skipping fenced code blocks,
//! filters unread entries outside already-read spans, and formats `<= 512 B` compact outlines.
#![deny(clippy::all)]

use std::collections::HashMap;

#[inline]
#[must_use]
pub fn normalize_heading_label(raw: &str) -> String {
    raw.trim().to_lowercase()
}

#[inline]
#[must_use]
pub fn remaining_outline_bytes(max_bytes: u64, used_bytes: u64) -> u64 {
    max_bytes.saturating_sub(used_bytes)
}

#[inline]
#[must_use]
pub fn clamp_outline_entries(count: u64, min_entries: u64, max_entries: u64) -> u64 {
    if min_entries <= max_entries {
        count.clamp(min_entries, max_entries)
    } else {
        count.clamp(max_entries, min_entries)
    }
}

/// Converts a Markdown heading title into a GitHub-style anchor slug.
#[must_use]
pub fn markdown_heading_slug(title: &str) -> String {
    let cleaned = strip_markdown_heading_decor(title);
    let lower = normalize_heading_label(cleaned);
    let mut slug = String::with_capacity(lower.len());
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            slug.push(ch);
            prev_dash = false;
        } else if (ch == ' ' || ch == '-') && !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// Strips trailing `#` markers and surrounding backticks from a Markdown heading title.
#[must_use]
pub fn strip_markdown_heading_decor(raw: &str) -> &str {
    let t = raw.trim().trim_end_matches('#').trim();
    t.trim_matches('`')
}

/// Disambiguates duplicate Markdown slugs by appending `-1`, `-2`, ...
#[must_use]
pub fn disambiguate_slugs(raw_headings: &[&str]) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::with_capacity(raw_headings.len());
    let mut out = Vec::with_capacity(raw_headings.len());
    for &h in raw_headings {
        let base = markdown_heading_slug(h);
        let entry = counts.entry(base.clone()).or_insert(0);
        if *entry == 0 {
            out.push(base);
        } else {
            out.push(format!("{base}-{}", *entry));
        }
        *entry += 1;
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineEntry {
    pub line: usize,
    pub label: String,
}

/// Single-pass extractor for Markdown headings (skipping fenced code blocks) and top-level
/// Rust/TS/JS/Python/Go symbol declarations.
#[must_use]
pub fn extract_compact_outline(source: &str, is_markdown: bool, max_entries: usize) -> Vec<OutlineEntry> {
    let cap = clamp_outline_entries(max_entries as u64, 1, 128) as usize;
    let mut entries = Vec::with_capacity(cap.min(32));
    let mut in_fence = false;
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() {
            continue;
        }
        let extracted = if is_markdown {
            extract_md_heading(trimmed)
        } else {
            extract_code_symbol(trimmed)
        };
        if let Some(label) = extracted {
            entries.push(OutlineEntry {
                line: idx + 1,
                label: truncate_label_utf8(&label, 48),
            });
            if entries.len() >= cap {
                break;
            }
        }
    }
    entries
}

fn extract_md_heading(trimmed: &str) -> Option<String> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?.trim();
    let clean = strip_markdown_heading_decor(rest);
    if clean.is_empty() {
        None
    } else {
        Some(format!("{} {}", "#".repeat(hashes), clean))
    }
}

fn extract_code_symbol(trimmed: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "pub async fn ",
        "pub(crate) fn ",
        "pub fn ",
        "async fn ",
        "fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub trait ",
        "trait ",
        "impl ",
        "export async function ",
        "export function ",
        "export class ",
        "export interface ",
        "function ",
        "class ",
        "async def ",
        "def ",
        "func ",
    ];
    for &pfx in PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(pfx) {
            let ident_end = rest
                .find(['(', '{', '<', ':', ';', '='])
                .unwrap_or(rest.len());
            let head = format!("{}{}", pfx, rest[..ident_end].trim());
            return Some(head);
        }
    }
    None
}

fn truncate_label_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Filters outline entries strictly outside an already-read 1-based `[read_start, read_end]` span.
#[must_use]
pub fn filter_unread_outline(
    entries: &[OutlineEntry],
    read_start: usize,
    read_end: usize,
) -> Vec<OutlineEntry> {
    entries
        .iter()
        .filter(|e| e.line < read_start || e.line > read_end)
        .cloned()
        .collect()
}

/// Formats outline entries strictly within `max_bytes` (e.g. `512 B`), appending `(+N more)` if capped.
#[must_use]
pub fn format_compact_outline(entries: &[OutlineEntry], max_bytes: usize) -> String {
    if entries.is_empty() || max_bytes < 16 {
        return String::new();
    }
    let budget = max_bytes as u64;
    let mut parts: Vec<String> = Vec::new();
    let mut used = 2u64; // enclosing []
    for (idx, e) in entries.iter().enumerate() {
        let item = format!("L{}:{}", e.line, e.label);
        let sep = if parts.is_empty() { 0 } else { 2 }; // ", "
        let reserve_tail = if idx + 1 < entries.len() { 14 } else { 0 };
        let cost = (item.len() + sep) as u64;
        if remaining_outline_bytes(budget, used + reserve_tail) < cost {
            let rem = entries.len() - idx;
            parts.push(format!("+{rem} more"));
            break;
        }
        used = used.saturating_add(cost);
        parts.push(item);
    }
    format!("[{}]", parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_invariants() {
        assert_eq!(normalize_heading_label("  Native Tools  "), "native tools");
        assert_eq!(remaining_outline_bytes(512, 200), 312);
        assert_eq!(clamp_outline_entries(0, 1, 24), 1);

        assert_eq!(markdown_heading_slug("Native Tools (VS Code)"), "native-tools-vs-code");
        assert_eq!(
            disambiguate_slugs(&["Setup", "Setup", "API", "Setup"]),
            vec!["setup", "setup-1", "api", "setup-2"]
        );
        let md = "# Intro\n```md\n# Fake Heading\n```\n## Usage\n";
        let md_out = extract_compact_outline(md, true, 16);
        assert_eq!(md_out.len(), 2);
        assert_eq!(md_out[0].line, 1);
        assert_eq!(md_out[1].line, 5);

        let rs = "pub fn alpha(x: i32) {}\nfn beta() {}\npub struct Gamma {}\n";
        let rs_out = extract_compact_outline(rs, false, 16);
        assert_eq!(rs_out.len(), 3);
        let unread = filter_unread_outline(&rs_out, 1, 1);
        assert_eq!(unread.len(), 2);
        let formatted = format_compact_outline(&unread, 64);
        assert!(formatted.len() <= 64);
        assert!(formatted.contains("L2:fn beta"));
    }
}
