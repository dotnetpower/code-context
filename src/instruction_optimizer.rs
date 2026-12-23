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
    pub volatile_prefix_detected: bool,
    pub saved_pct: f64,
    pub optimized: String,
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn is_path_or_flag_boundary(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '-' | '.' | ':')
}

fn replace_with_word_boundary(input: &str, from: &str, to: &str) -> (String, usize) {
    if from.is_empty() || !input.contains(from) {
        return (input.to_owned(), 0);
    }
    let from_starts_ident = from.chars().next().is_some_and(is_ident_char);
    let from_ends_ident = from.chars().last().is_some_and(is_ident_char);
    let is_single_token = !from.chars().any(char::is_whitespace);
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    let mut count = 0usize;
    while let Some(rel) = input[pos..].find(from) {
        let start = pos + rel;
        let end = start + from.len();
        let left_ch = input[..start].chars().next_back();
        let right_ch = input[end..].chars().next();
        let left_ok = (!from_starts_ident || left_ch.is_none_or(|c| !is_ident_char(c)))
            && (!is_single_token || left_ch.is_none_or(|c| !is_path_or_flag_boundary(c)));
        let right_ok = (!from_ends_ident || right_ch.is_none_or(|c| !is_ident_char(c)))
            && (!is_single_token || right_ch.is_none_or(|c| !is_path_or_flag_boundary(c)));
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

const BUILTIN_MARKDOWN_COMPACTORS: &[(&str, &str)] = &[
    ("in order to ", "to "),
    ("In order to ", "To "),
    ("due to the fact that ", "because "),
    ("Due to the fact that ", "Because "),
    ("in the event that ", "if "),
    ("In the event that ", "If "),
    ("whether or not ", "whether "),
    ("Whether or not ", "Whether "),
    ("prior to ", "before "),
    ("Prior to ", "Before "),
    ("subsequent to ", "after "),
    ("Subsequent to ", "After "),
    ("make sure that ", "ensure "),
    ("Make sure that ", "Ensure "),
    ("for example, ", "e.g. "),
    ("For example, ", "E.g. "),
    ("for example ", "e.g. "),
    ("For example ", "E.g. "),
    ("as well as ", "and "),
    ("As well as ", "And "),
    ("is able to ", "can "),
    ("are able to ", "can "),
    ("is required to ", "must "),
    ("are required to ", "must "),
    ("with respect to ", "for "),
    ("in addition to ", "besides "),
    ("a minimum of ", "at least "),
    ("a maximum of ", "at most "),
    ("on the other hand, ", "however, "),
];

/// Losslessly compacts Markdown table separator rows (`| ------- | :------: |` -> `| --- | :---: |`).
fn compact_markdown_table_separator(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') || !trimmed.ends_with('|') || trimmed.len() < 5 {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut cells = Vec::new();
    for raw_cell in inner.split('|') {
        let cell = raw_cell.trim();
        if cell.len() < 3 {
            return None;
        }
        let left_colon = cell.starts_with(':');
        let right_colon = cell.ends_with(':');
        let core = cell.trim_matches(':');
        if core.len() < 3 || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        let compact = match (left_colon, right_colon) {
            (true, true) => ":---:",
            (true, false) => ":---",
            (false, true) => "---:",
            (false, false) => "---",
        };
        cells.push(compact);
    }
    if cells.is_empty() {
        return None;
    }
    let leading_ws = &line[..line.len() - line.trim_start().len()];
    Some(format!("{leading_ws}| {} |", cells.join(" | ")))
}

fn rewrite_prose_segment(seg: &str, replacements: &[LearnedReplacement]) -> (String, usize) {
    let mut s = seg.to_owned();
    let mut applied = 0usize;
    let mut ordered: Vec<(&str, &str)> =
        Vec::with_capacity(BUILTIN_MARKDOWN_COMPACTORS.len() + replacements.len());
    ordered.extend_from_slice(BUILTIN_MARKDOWN_COMPACTORS);
    for rep in replacements {
        if rep.from.len() >= 4 && rep.to.len() < rep.from.len() {
            ordered.push((rep.from.as_str(), rep.to.as_str()));
        }
    }
    // Sort longest-first so compound learned rules are never preempted by shorter substrings.
    ordered.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    for (from, to) in ordered {
        if s.contains(from) {
            let (next, count) = replace_with_word_boundary(&s, from, to);
            s = next;
            applied += count;
        }
    }
    (s, applied)
}

fn strip_inline_backtick_spans(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    let mut prose_start = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'\\' | b'`') {
            i += 2;
            continue;
        }
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let tick_start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - tick_start;
        let mut scan = i;
        let mut close_end = None;
        while scan < bytes.len() {
            if bytes[scan] == b'`' {
                let run_start = scan;
                while scan < bytes.len() && bytes[scan] == b'`' {
                    scan += 1;
                }
                if scan - run_start == tick_len {
                    close_end = Some(scan);
                    break;
                }
            } else {
                scan += 1;
            }
        }
        if let Some(end) = close_end {
            out.push_str(&line[prose_start..tick_start]);
            out.push(' ');
            i = end;
            prose_start = end;
        }
    }
    out.push_str(&line[prose_start..]);
    out
}

fn apply_bpe_replacements_outside_backticks(
    line: &str,
    replacements: &[LearnedReplacement],
) -> (String, usize) {
    if line.contains("http://")
        || line.contains("https://")
        || line.contains("file://")
        || line.contains("ssh://")
    {
        return (line.to_owned(), 0);
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut applied = 0usize;
    let mut i = 0usize;
    let mut prose_start = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'\\' | b'`') {
            i += 2;
            continue;
        }
        // Protect Markdown link destinations `](target)` verbatim so paths/URLs are never rewritten.
        if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let link_start = i;
            let mut scan = i + 2;
            let mut depth = 1usize;
            while scan < bytes.len() && depth > 0 {
                if bytes[scan] == b'\\' && scan + 1 < bytes.len() {
                    scan += 2;
                    continue;
                }
                if bytes[scan] == b'(' {
                    depth += 1;
                } else if bytes[scan] == b')' {
                    depth -= 1;
                }
                scan += 1;
            }
            if depth == 0 {
                let (rewritten, hits) =
                    rewrite_prose_segment(&line[prose_start..link_start], replacements);
                out.push_str(&rewritten);
                applied += hits;
                out.push_str(&line[link_start..scan]);
                i = scan;
                prose_start = scan;
                continue;
            }
        }
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let tick_start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - tick_start;
        // Find matching closing backtick run of exact length `tick_len` (CommonMark inline code span).
        let mut scan = i;
        let mut close_end = None;
        while scan < bytes.len() {
            if bytes[scan] == b'`' {
                let run_start = scan;
                while scan < bytes.len() && bytes[scan] == b'`' {
                    scan += 1;
                }
                if scan - run_start == tick_len {
                    close_end = Some(scan);
                    break;
                }
            } else {
                scan += 1;
            }
        }
        if let Some(end) = close_end {
            let (rewritten, hits) =
                rewrite_prose_segment(&line[prose_start..tick_start], replacements);
            out.push_str(&rewritten);
            applied += hits;
            out.push_str(&line[tick_start..end]);
            i = end;
            prose_start = end;
        }
    }
    let (rewritten, hits) = rewrite_prose_segment(&line[prose_start..], replacements);
    out.push_str(&rewritten);
    applied += hits;
    (out, applied)
}

fn parse_fence_marker(trimmed_start: &str) -> Option<(char, usize)> {
    let first = trimmed_start.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = trimmed_start.chars().take_while(|&c| c == first).count();
    if run < 3 {
        return None;
    }
    // CommonMark §4.5: backtick code fence info strings cannot contain backticks.
    if first == '`' && trimmed_start[run..].contains('`') {
        return None;
    }
    Some((first, run))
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
    let mut fence_state: Option<(char, usize)> = None;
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
        if let Some((f_ch, f_len)) = fence_state {
            if let Some((c_ch, c_len)) = parse_fence_marker(trimmed_start)
                && c_ch == f_ch
                && c_len >= f_len
                && trimmed_start[c_len..].trim().is_empty()
            {
                fence_state = None;
            }
            out_lines.push((*raw).to_owned());
            prev_blank = false;
            continue;
        }
        if let Some(opened) = parse_fence_marker(trimmed_start) {
            fence_state = Some(opened);
            out_lines.push((*raw).to_owned());
            prev_blank = false;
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

        let (compacted, rep_hits) = if let Some(sep) = compact_markdown_table_separator(cleaned) {
            let hit = usize::from(sep.len() < cleaned.len());
            (sep, hit)
        } else {
            apply_bpe_replacements_outside_backticks(cleaned, reps)
        };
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

    let volatile_prefix_detected = detect_volatile_markdown_outside_fences(&optimized);
    OptimizeInstructionsReport {
        original_bytes,
        optimized_bytes,
        original_tokens,
        optimized_tokens,
        duplicate_lines_removed,
        bpe_replacements_applied,
        volatile_prefix_detected,
        saved_pct: (saved_pct * 100.0).round() / 100.0,
        optimized,
    }
}

/// Checks non-fenced Markdown lines for true volatile prompt-cache timestamps (`YYYY-MM-DD[T ]HH:MM`)
/// or UUIDs while ignoring fenced code examples and plain static changelog dates (`YYYY-MM-DD`).
fn detect_volatile_markdown_outside_fences(markdown: &str) -> bool {
    let mut fence_marker: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed_start = line.trim_start();
        if let Some((fc, flen)) = fence_marker {
            let run = trimmed_start.chars().take_while(|&c| c == fc).count();
            if run >= flen && trimmed_start[run..].trim().is_empty() {
                fence_marker = None;
            }
            continue;
        }
        if let Some(first) = trimmed_start.chars().next()
            && (first == '`' || first == '~')
        {
            let run = trimmed_start.chars().take_while(|&c| c == first).count();
            if run >= 3 && !(first == '`' && trimmed_start[run..].contains('`')) {
                fence_marker = Some((first, run));
                continue;
            }
        }
        let stripped = strip_inline_backtick_spans(line);
        let bytes = stripped.as_bytes();
        // Match full ISO-8601 date-time (`YYYY-MM-DD[T ]HH:MM`), avoiding plain static `YYYY-MM-DD ` dates
        // and inline CommonMark code examples.
        for win in bytes.windows(16) {
            if win[0..4].iter().all(u8::is_ascii_digit)
                && win[4] == b'-'
                && win[5..7].iter().all(u8::is_ascii_digit)
                && win[7] == b'-'
                && win[8..10].iter().all(u8::is_ascii_digit)
                && (win[10] == b'T' || win[10] == b' ')
                && win[11..13].iter().all(u8::is_ascii_digit)
                && win[13] == b':'
                && win[14..16].iter().all(u8::is_ascii_digit)
            {
                return true;
            }
        }
        // Match 36-byte UUID (`8-4-4-4-12` hex) outside inline code spans.
        if bytes.windows(36).any(|w| {
            w[8] == b'-'
                && w[13] == b'-'
                && w[18] == b'-'
                && w[23] == b'-'
                && w.iter()
                    .enumerate()
                    .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
        }) && crate::prompt_cache_plan::detect_volatile_prefix_pollution(&stripped)
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct InstructionSurfaceAudit {
    pub files_checked: usize,
    pub savable_tokens: usize,
    pub max_saved_pct: f64,
    pub volatile_files: usize,
}

const MAX_INSTRUCTION_AUDIT_BYTES: u64 = 256 * 1024;

/// Audits active user/workspace instruction Markdown files for lossless token bloat and
/// volatile prompt-cache prefix pollution without mutating disk. Reports realistic single-turn
/// standing bloat (`home_savable + max_single_workspace_savable`) rather than summing all roots.
#[must_use]
pub fn audit_instruction_surfaces(
    homes: &[std::path::PathBuf],
    workspace_roots: &[&std::path::Path],
) -> InstructionSurfaceAudit {
    let profile = crate::bpe_builder::load_active_profile();
    let mut seen: HashSet<std::path::PathBuf> = HashSet::new();
    let mut audit = InstructionSurfaceAudit::default();

    let mut inspect_file = |path: &std::path::Path| -> usize {
        if path
            .parent()
            .and_then(|p| std::fs::symlink_metadata(p).ok())
            .is_some_and(|m| m.file_type().is_symlink())
        {
            return 0;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return 0;
        };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.len() > MAX_INSTRUCTION_AUDIT_BYTES
        {
            return 0;
        }
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !seen.insert(canon.clone()) {
            return 0;
        }
        let Ok(text) = std::fs::read_to_string(&canon) else {
            return 0;
        };
        let report = optimize_instructions_markdown(&text, profile.as_ref());
        audit.files_checked += 1;
        if report.saved_pct > audit.max_saved_pct {
            audit.max_saved_pct = report.saved_pct;
        }
        if report.volatile_prefix_detected {
            audit.volatile_files += 1;
        }
        report.original_tokens.saturating_sub(report.optimized_tokens)
    };

    let mut home_savable = 0usize;
    for home in homes {
        home_savable = home_savable
            .saturating_add(inspect_file(
                &home.join(".copilot").join("copilot-instructions.md"),
            ))
            .saturating_add(inspect_file(&home.join(".claude").join("CLAUDE.md")))
            .saturating_add(inspect_file(&home.join(".codex").join("AGENTS.md")));
    }
    let mut max_ws_savable = 0usize;
    for root in workspace_roots.iter().take(16) {
        let ws_saved = inspect_file(&root.join(".github").join("copilot-instructions.md"))
            .saturating_add(inspect_file(&root.join("AGENTS.md")))
            .saturating_add(inspect_file(&root.join("CLAUDE.md")));
        if ws_saved > max_ws_savable {
            max_ws_savable = ws_saved;
        }
    }
    audit.savable_tokens = home_savable.saturating_add(max_ws_savable);
    audit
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

    #[test]
    fn builtin_markdown_compactors_apply_losslessly_outside_backticks() {
        let sample = "- In order to check caches, make sure that `in order to ` stays intact prior to edits.\n";
        let report = optimize_instructions_markdown(sample, None);
        assert_eq!(report.bpe_replacements_applied, 3);
        assert_eq!(
            report.optimized,
            "- To check caches, ensure `in order to ` stays intact before edits.\n"
        );
        assert!(report.optimized_bytes < report.original_bytes);

        // Multi-backtick inline code spans, escaped backticks, and nested fences stay untouched.
        let nested = "````markdown\n```sh\nIn order to test prior to deploy\n```\nIn order to keep fenced text\n````\nUse \\` and ``in order to `run` `` at this time window.\n";
        let nested_report = optimize_instructions_markdown(nested, None);
        assert_eq!(nested_report.bpe_replacements_applied, 0);
        assert_eq!(nested_report.optimized, nested);

        // Markdown table separator compaction preserves alignment colons and flags volatile timestamps.
        let table = "| Col A | Col B | Col C |\n| :-------- | ----------: | :---------: |\n| For example, check `as well as ` | as well as docs | 2026-12-15T09:00:00Z |\n";
        let t_report = optimize_instructions_markdown(table, None);
        assert!(t_report.optimized.contains("| :--- | ---: | :---: |"), "{}", t_report.optimized);
        assert!(t_report.optimized.contains("E.g. check `as well as `"), "{}", t_report.optimized);
        assert!(t_report.optimized.contains("| and docs |"), "{}", t_report.optimized);
        assert!(t_report.volatile_prefix_detected);

        // CommonMark §4.5 inline 3-backtick span at line start must not open a fence,
        // and escaped backslash before backtick (`\\`code``) must still protect the code span.
        let edge = "```foo``` in order to run\n```sh\nin order to keep\n```\nUse \\\\`in order to ` in order to test.\n";
        let edge_report = optimize_instructions_markdown(edge, None);
        assert!(edge_report.optimized.contains("```foo``` to run\n"), "{}", edge_report.optimized);
        assert!(edge_report.optimized.contains("```sh\nin order to keep\n```"), "{}", edge_report.optimized);
        assert!(edge_report.optimized.contains("Use \\\\`in order to ` to test."), "{}", edge_report.optimized);

        // Surface auditor detects bloated/volatile instruction files safely in an isolated temp dir.
        let tmp = tempfile::tempdir().unwrap();
        let agents_md = tmp.path().join("AGENTS.md");
        std::fs::write(
            &agents_md,
            "# Rules\n- In order to verify, please make sure that prior to deploy at this time 2026-12-15T09:00:00Z.\n",
        )
        .unwrap();
        let surface = audit_instruction_surfaces(&[], &[tmp.path()]);
        assert_eq!(surface.files_checked, 1);
        assert_eq!(surface.volatile_files, 1);
        assert!(surface.savable_tokens > 0);

        // Hangul word boundary, Markdown link destinations, CLI flags, longest-first ordering,
        // and inline backtick timestamp examples must all be protected.
        let reps = vec![
            LearnedReplacement {
                from: "진행해".into(),
                to: "진행".into(),
                frequency: 10,
                session_count: 5,
                tokens_saved: 20,
            },
            LearnedReplacement {
                from: "configuration".into(),
                to: "cfg".into(),
                frequency: 10,
                session_count: 5,
                tokens_saved: 20,
            },
            LearnedReplacement {
                from: "configuration file".into(),
                to: "cfg-file".into(),
                frequency: 10,
                session_count: 5,
                tokens_saved: 30,
            },
        ];
        let (ko_out, _) = apply_bpe_replacements_outside_backticks("먼저 진행해야 한다.", &reps);
        assert_eq!(ko_out, "먼저 진행해야 한다.");
        let (link_out, _) = apply_bpe_replacements_outside_backticks(
            "[guide](docs/configuration/main.md) --configuration configuration file",
            &reps,
        );
        assert!(link_out.contains("[guide](docs/configuration/main.md)"), "{link_out}");
        assert!(link_out.contains("--configuration"), "{link_out}");
        assert!(link_out.contains("cfg-file"), "longest-first rule must win: {link_out}");
        assert!(
            !detect_volatile_markdown_outside_fences(
                "Never put `2026-12-15T09:00:00Z` in prompts.\n"
            ),
            "inline backtick timestamp must not flag volatile"
        );
    }
}
