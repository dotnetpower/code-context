//! Deterministic Markdown instruction optimizer driven by the active BPE profile.

use crate::bpe_builder::{BpeProfile, LearnedReplacement};
use crate::prompt_formula::estimate_bpe_tokens;
use std::collections::HashSet;

#[derive(Clone, Debug, serde::Serialize)]
pub struct OptimizeInstructionsReport {
    pub original_bytes: usize,
    pub optimized_bytes: usize,
    pub original_tokens: usize,
    pub optimized_tokens: usize,
    pub duplicate_lines_removed: usize,
    pub bpe_replacements_applied: usize,
    pub saved_pct: f64,
    pub optimized: String,
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn replace_with_word_boundary(input: &str, from: &str, to: &str) -> (String, usize) {
    if from.is_empty() || !input.contains(from) {
        return (input.to_owned(), 0);
    }
    let from_starts_ident = from.chars().next().is_some_and(is_ident_char);
    let from_ends_ident = from.chars().last().is_some_and(is_ident_char);
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(rel) = input[pos..].find(from) {
        let start = pos + rel;
        let end = start + from.len();
        let left_ok = !from_starts_ident
            || input[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_ident_char(c));
        let right_ok = !from_ends_ident
            || input[end..]
                .chars()
                .next()
                .is_none_or(|c| !is_ident_char(c));
        out.push_str(&input[pos..start]);
        if left_ok && right_ok {
            out.push_str(to);
            count += 1;
        } else {
            out.push_str(from);
        }
        pos = end;
    }
    out.push_str(&input[pos..]);
    (out, count)
}

fn apply_bpe_replacements_outside_backticks(
    line: &str,
    replacements: &[LearnedReplacement],
) -> (String, usize) {
    if replacements.is_empty() || line.contains("http://") || line.contains("https://") {
        return (line.to_owned(), 0);
    }
    let mut out = String::with_capacity(line.len());
    let mut applied = 0usize;
    for (idx, seg) in line.split('`').enumerate() {
        if idx > 0 {
            out.push('`');
        }
        if idx % 2 == 1 {
            out.push_str(seg);
            continue;
        }
        let mut s = seg.to_owned();
        for rep in replacements {
            if rep.from.len() >= 4 && rep.to.len() < rep.from.len() && s.contains(&rep.from) {
                let (next, count) = replace_with_word_boundary(&s, &rep.from, &rep.to);
                s = next;
                applied += count;
            }
        }
        out.push_str(&s);
    }
    (out, applied)
}

/// Losslessly compacts a Markdown instruction file by removing trailing whitespace,
/// collapsing redundant blank lines, deduplicating repeated bullet rules across sections,
/// and applying active `bpe-profile.json` shortening replacements outside frontmatter/code.
#[must_use]
pub fn optimize_instructions_markdown(
    input: &str,
    profile: Option<&BpeProfile>,
) -> OptimizeInstructionsReport {
    let original_bytes = input.len();
    let original_tokens = estimate_bpe_tokens(input);
    let reps: &[LearnedReplacement] = profile
        .map(|p| p.learned_replacements.as_slice())
        .unwrap_or(&[]);

    let lines: Vec<&str> = input.lines().collect();
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut seen_bullets: HashSet<String> = HashSet::new();
    let mut in_frontmatter = false;
    let mut in_fence = false;
    let mut prev_blank = false;
    let mut duplicate_lines_removed = 0usize;
    let mut bpe_replacements_applied = 0usize;

    for (idx, raw) in lines.iter().enumerate() {
        if idx == 0 && raw.trim() == "---" {
            in_frontmatter = true;
            out_lines.push((*raw).to_owned());
            prev_blank = false;
            continue;
        }
        if in_frontmatter {
            out_lines.push((*raw).to_owned());
            if matches!(raw.trim(), "---" | "...") {
                in_frontmatter = false;
            }
            prev_blank = false;
            continue;
        }
        let trimmed_start = raw.trim_start();
        if trimmed_start.starts_with("```") || trimmed_start.starts_with("~~~") {
            in_fence = !in_fence;
            out_lines.push((*raw).to_owned());
            prev_blank = false;
            continue;
        }
        if in_fence {
            out_lines.push((*raw).to_owned());
            continue;
        }
        let cleaned = raw.trim_end();
        if cleaned.is_empty() {
            if !prev_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        let (compacted, rep_hits) = apply_bpe_replacements_outside_backticks(cleaned, reps);
        bpe_replacements_applied += rep_hits;

        let trimmed = compacted.trim_start();
        let is_bullet =
            (trimmed.starts_with("- ") || trimmed.starts_with("* ")) && trimmed.len() >= 24;
        if is_bullet {
            let key: String = trimmed
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            if !seen_bullets.insert(key) {
                duplicate_lines_removed += 1;
                continue;
            }
        }
        out_lines.push(compacted);
    }

    while out_lines.last().is_some_and(String::is_empty) {
        out_lines.pop();
    }
    let mut optimized = out_lines.join("\n");
    if input.ends_with('\n') && !optimized.is_empty() {
        optimized.push('\n');
    }

    let optimized_bytes = optimized.len();
    let optimized_tokens = estimate_bpe_tokens(&optimized);
    let saved_pct = if original_tokens > 0 {
        ((original_tokens.saturating_sub(optimized_tokens)) as f64 * 100.0
            / original_tokens as f64)
            .clamp(0.0, 100.0)
    } else {
        0.0
    };

    OptimizeInstructionsReport {
        original_bytes,
        optimized_bytes,
        original_tokens,
        optimized_tokens,
        duplicate_lines_removed,
        bpe_replacements_applied,
        saved_pct: (saved_pct * 100.0).round() / 100.0,
        optimized,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optimize_instructions_markdown_dedups_and_preserves_frontmatter_and_code() {
        let sample = "---\ndescription: \"Rule\"\napplyTo: \"**\"\n---\n\n\n# Guide\n\n- Always pass explicit root=R on registered workspaces.   \n- Always pass explicit root=R on registered workspaces.\n\n\n```sh\n- Always pass explicit root=R on registered workspaces.\n```\n";
        let report = optimize_instructions_markdown(sample, None);
        assert_eq!(report.duplicate_lines_removed, 1);
        assert!(report
            .optimized
            .starts_with("---\ndescription: \"Rule\"\napplyTo: \"**\"\n---"));
        assert!(report
            .optimized
            .contains("```sh\n- Always pass explicit root=R on registered workspaces.\n```"));
        assert!(report.optimized_bytes < report.original_bytes);
        assert!(!report.optimized.contains("\n\n\n"));
    }

    #[test]
    fn bpe_replacements_apply_only_outside_backticks() {
        let reps = vec![LearnedReplacement {
            from: "please carefully verify".into(),
            to: "verify".into(),
            frequency: 5,
            session_count: 3,
            tokens_saved: 2,
        }];
        let (out, hits) = apply_bpe_replacements_outside_backticks(
            "Rule: please carefully verify `please carefully verify` now.",
            &reps,
        );
        assert_eq!(hits, 1);
        assert_eq!(out, "Rule: verify `please carefully verify` now.");
    }
}
