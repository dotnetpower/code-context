use crate::search::{Hit, Search, SearchResult, search};
use crate::workspace::{MAX_RESPONSE, Workspace};
use crate::{Result, invalid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRange {
    pub path: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snippet {
    pub path: String,
    pub start: usize,
    pub end: usize,
    pub sha256: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRequest {
    pub ranges: Vec<ReadRange>,
    #[serde(default = "default_split_ranges")]
    pub split_ranges: bool,
    #[serde(default)]
    pub page: bool,
    #[serde(default)]
    pub outline: bool,
    #[serde(default)]
    pub compress: bool,
    #[serde(default)]
    pub symbol: Option<String>,
}

fn default_split_ranges() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRequest {
    #[serde(flatten)]
    pub search: Search,
    #[serde(default = "default_radius")]
    pub radius: usize,
}

fn default_radius() -> usize {
    3
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContextResult {
    pub search: SearchResult,
    pub snippets: Vec<Snippet>,
    pub consistency: String,
}

pub fn read_many(workspace: &Workspace, ranges: &[ReadRange]) -> Result<Vec<Snippet>> {
    validate_ranges(ranges)?;
    let allowed = workspace.files()?;
    let mut loaded: BTreeMap<String, (String, String, Vec<usize>)> = BTreeMap::new();
    let mut snippets = Vec::with_capacity(ranges.len());
    for range in ranges {
        if !loaded.contains_key(&range.path) {
            let bytes = workspace.read_allowed(&range.path, &allowed)?;
            let hash = format!("{:x}", Sha256::digest(&bytes));
            let text = String::from_utf8(bytes)?;
            let mut starts = Vec::new();
            if !text.is_empty() {
                starts.push(0usize);
                for nl in memchr::memchr_iter(b'\n', text.as_bytes()) {
                    let next = nl + 1;
                    if next < text.len() {
                        starts.push(next);
                    }
                }
            }
            loaded.insert(range.path.clone(), (hash, text, starts));
        }
        let (hash, text, starts) = &loaded[&range.path];
        let total_lines = starts.len();
        if range.start > total_lines {
            let tail_start = total_lines.saturating_sub(79).max(1);
            return Err(invalid(format!(
                "READ_RANGE_OUT_OF_BOUNDS root={} path={} requested={}..{} lines={} valid_tail={}..{}: start exceeds EOF; locate current lines with code_context instead of repeating this range",
                workspace.root.display(), range.path, range.start, range.end, total_lines, tail_start, total_lines.max(1)
            )).into());
        }
        let end = range.end.min(total_lines);
        let mut out_lines = Vec::with_capacity(end - range.start + 1);
        for idx in (range.start - 1)..end {
            let line_start = starts[idx];
            let mut line_end = starts.get(idx + 1).copied().unwrap_or(text.len());
            if line_end > line_start && text.as_bytes()[line_end - 1] == b'\n' {
                line_end -= 1;
            }
            out_lines.push(text[line_start..line_end].to_owned());
        }
        snippets.push(Snippet {
            path: range.path.clone(),
            start: range.start,
            end,
            sha256: hash.clone(),
            lines: out_lines,
        });
    }
    check_snippets_size(&snippets)?;
    Ok(snippets)
}

fn ensure_size_bound(bound: usize) -> Result<()> {
    if bound > MAX_RESPONSE {
        return Err(ResponseBudgetError.into());
    }

    Ok(())
}

#[derive(Debug)]
struct ResponseBudgetError;
impl std::fmt::Display for ResponseBudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RESPONSE_BUDGET_EXCEEDED: response exceeds 256 KiB; narrow the request. For context reduce limit/radius, set max_matches_per_file=2, or select one file; for reads use page=true or fewer ranges (<=150 lines per call). No partial success was returned.")
    }
}
impl std::error::Error for ResponseBudgetError {}
pub(crate) fn is_response_budget(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<ResponseBudgetError>().is_some()
}

#[inline]
pub(crate) fn string_bound(value: &str) -> usize {
    let bytes = value.as_bytes();
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        return 2 + bytes.len();
    }
    let mut extra = 0usize;
    for &byte in bytes {
        if byte < 0x20 {
            extra += 5;
        } else if byte == b'"' || byte == b'\\' {
            extra += 1;
        }
    }
    2 + bytes.len() + extra
}

pub(crate) fn truncate_search_to_budget(result: &mut SearchResult) {
    let base = 192 + string_bound(&result.consistency);
    let mut used = base;
    let mut keep = 0usize;
    for hit in &result.matches {
        let cost = 96 + string_bound(&hit.path) + string_bound(&hit.text);
        if keep > 0 && used + cost > MAX_RESPONSE {
            break;
        }
        used += cost;
        keep += 1;
    }
    if keep < result.matches.len() {
        result.matches.truncate(keep);
        result.truncated = true;
    }
}

pub(crate) fn check_search_size(result: &SearchResult) -> Result<()> {
    let matches = result
        .matches
        .iter()
        .map(|hit| 96 + string_bound(&hit.path) + string_bound(&hit.text))
        .sum::<usize>();
    ensure_size_bound(192 + string_bound(&result.consistency) + matches)
}

pub(crate) fn check_snippets_size(snippets: &[Snippet]) -> Result<()> {
    let size = snippets
        .iter()
        .map(|snippet| {
            192 + string_bound(&snippet.path)
                + string_bound(&snippet.sha256)
                + snippet
                    .lines
                    .iter()
                    .map(|line| 2 + string_bound(line))
                    .sum::<usize>()
        })
        .sum::<usize>();
    ensure_size_bound(64 + size)
}

fn check_context_size(result: &ContextResult) -> Result<()> {
    let search_matches = result
        .search
        .matches
        .iter()
        .map(|hit| 96 + string_bound(&hit.path) + string_bound(&hit.text))
        .sum::<usize>();
    let snippets = result
        .snippets
        .iter()
        .map(|snippet| {
            192 + string_bound(&snippet.path)
                + string_bound(&snippet.sha256)
                + snippet
                    .lines
                    .iter()
                    .map(|line| 2 + string_bound(line))
                    .sum::<usize>()
        })
        .sum::<usize>();
    ensure_size_bound(
        512 + string_bound(&result.consistency)
            + string_bound(&result.search.consistency)
            + search_matches
            + snippets,
    )
}

pub(crate) fn validate_ranges(ranges: &[ReadRange]) -> Result<()> {
    if ranges.is_empty() || ranges.len() > 64 {
        return Err(invalid("provide 1..64 ranges").into());
    }
    for range in ranges {
        if range.start == 0 || range.end < range.start || range.end - range.start >= 500 {
            return Err(invalid(format!(
                "READ_RANGE_LIMIT path={} requested={}..{}: ranges are 1-based inclusive, maximum 500 lines. Split this range into explicitly labeled batches of at most 500 lines; do not repeat the oversized request.",
                range.path, range.start, range.end
            )).into());
        }
    }
    Ok(())
}

pub fn context(workspace: &Workspace, request: &ContextRequest) -> Result<ContextResult> {
    validate_context(request)?;
    assemble(
        search(workspace, &request.search)?,
        request.radius,
        |ranges| read_many(workspace, ranges),
    )
}

pub(crate) fn validate_context(request: &ContextRequest) -> Result<()> {
    if request.radius > 100 || request.search.limit > 64 {
        return Err(invalid(
            "context radius must be 0..100 and search limit 1..64; use code_read for larger ranges",
        )
        .into());
    }
    Ok(())
}

fn is_python_top_header(line: &str) -> bool {
    [
        "def ",
        "async def ",
        "class ",
        "type ",
        "@",
        "if __name__",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn is_end_keyword_language_path(path: &str) -> bool {
    [".rb", ".ex", ".exs", ".lua", ".sh", ".bash", ".zsh", ".jl", ".cr"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn is_makefile_or_justfile_path(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file_name,
        "Makefile" | "makefile" | "GNUmakefile" | "Justfile" | "justfile"
    ) || path.ends_with(".mk")
        || path.ends_with(".just")
}

fn is_dockerfile_path(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let lower = file_name.to_ascii_lowercase();
    file_name == "Dockerfile"
        || file_name == "Containerfile"
        || file_name.starts_with("Dockerfile.")
        || file_name.starts_with("Containerfile.")
        || lower.ends_with(".dockerfile")
        || lower.ends_with(".containerfile")
}

fn is_makefile_target_header(line: &str) -> bool {
    if leading_indent_cols(line) > 0 {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('@')
        || trimmed.starts_with("ifeq")
        || trimmed.starts_with("ifneq")
        || trimmed.starts_with("ifdef")
        || trimmed.starts_with("ifndef")
        || trimmed.starts_with("else")
        || trimmed.starts_with("endif")
        || trimmed.starts_with("include ")
        || trimmed.starts_with("-include ")
    {
        return false;
    }
    if let Some((before_colon, after_colon)) = trimmed.split_once(':') {
        !before_colon.is_empty()
            && !before_colon.contains(['=', ' ', '\t'])
            && !after_colon.starts_with('=')
    } else {
        false
    }
}

fn is_sql_statement_start(line: &str) -> bool {
    if leading_indent_cols(line) > 2 {
        return false;
    }
    let trimmed = crate::query::trim_line_start(line);
    [
        "CREATE ",
        "ALTER ",
        "DROP ",
        "INSERT INTO ",
        "UPDATE ",
        "DELETE FROM ",
        "SELECT ",
        "WITH ",
    ]
    .iter()
    .any(|prefix| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

fn is_sql_statement_end(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.ends_with(';')
        || trimmed.eq_ignore_ascii_case("GO")
        || trimmed.ends_with("$$;")
        || trimmed.ends_with("END;")
        || trimmed.ends_with("end;")
}

fn leading_indent_cols(line: &str) -> usize {
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn is_frontend_block_header(trimmed: &str) -> bool {
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    match first {
        b'u' => {
            trimmed.starts_with("useEffect(")
                || trimmed.starts_with("useLayoutEffect(")
                || trimmed.starts_with("useMemo(")
                || trimmed.starts_with("useCallback(")
        }
        b'R' => {
            trimmed.starts_with("React.useEffect(") || trimmed.starts_with("React.useLayoutEffect(")
        }
        b'd' => trimmed.starts_with("describe(") || trimmed.starts_with("describe.each("),
        b't' => {
            trimmed.starts_with("test(")
                || trimmed.starts_with("test.each(")
                || trimmed.starts_with("test.describe(")
                || trimmed.starts_with("transform(")
        }
        b'i' => trimmed.starts_with("it(") || trimmed.starts_with("it.each("),
        b'b' => trimmed.starts_with("beforeEach("),
        b'a' => trimmed.starts_with("afterEach("),
        b'c' => trimmed.starts_with("configResolved(") || trimmed.starts_with("configureServer("),
        b'r' => trimmed.starts_with("resolveId("),
        b'h' => trimmed.starts_with("handleHotUpdate("),
        _ => false,
    }
}

fn is_block_definition_header(line: &str) -> bool {
    let trimmed = crate::query::trim_line_start(line);
    if trimmed.is_empty() || leading_indent_cols(line) > 4 {
        return false;
    }
    crate::query::is_definition_line(line) || is_frontend_block_header(trimmed)
}

fn is_leading_doc_or_attr(line: &str) -> bool {
    if leading_indent_cols(line) > 4 {
        return false;
    }
    let trimmed = crate::query::trim_line_start(line);
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    match first {
        b'#' => {
            trimmed.starts_with("#[")
                || trimmed.starts_with("#![")
                || trimmed.starts_with("# ")
        }
        b'/' => trimmed.starts_with("//") || trimmed.starts_with("/*"),
        b'-' => trimmed.starts_with("-- "),
        b'*' => trimmed == "*" || trimmed.starts_with("* ") || trimmed.starts_with("*/"),
        b'@' => true,
        b't' => trimmed.starts_with("template<") || trimmed.starts_with("template <"),
        b'[' => trimmed.ends_with(']') && !trimmed.starts_with("[[") && trimmed.len() >= 3,
        b'"' => trimmed.starts_with("\"use client\"") || trimmed.starts_with("\"use server\""),
        b'\'' => trimmed.starts_with("'use client'") || trimmed.starts_with("'use server'"),
        _ => false,
    }
}

fn rewind_leading_docs_and_attrs(lines: &[String], mut idx: usize) -> usize {
    let min_allowed = idx.saturating_sub(12);
    while idx > min_allowed {
        let prev = &lines[idx - 1];
        if is_leading_doc_or_attr(prev) {
            idx -= 1;
            continue;
        }
        let prev_trim = prev.trim();
        if prev_trim.ends_with("*/") {
            idx -= 1;
            while idx > min_allowed && !lines[idx].contains("/*") {
                idx -= 1;
            }
            continue;
        }
        if (prev_trim.ends_with(")]") || prev_trim.ends_with(')'))
            && idx >= 2
            && lines[..idx].iter().rev().take(6).any(|l| {
                let t = crate::query::trim_line_start(l);
                leading_indent_cols(l) <= 4
                    && (t.starts_with("#[") || t.starts_with("#![") || t.starts_with('@'))
            })
        {
            idx -= 1;
            while idx > min_allowed {
                let t = crate::query::trim_line_start(&lines[idx]);
                if leading_indent_cols(&lines[idx]) <= 4
                    && (t.starts_with("#[") || t.starts_with("#![") || t.starts_with('@'))
                {
                    break;
                }
                idx -= 1;
            }
            continue;
        }
        break;
    }
    idx
}

fn is_type_or_schema_definition(line: &str) -> bool {
    let mut trimmed = crate::query::trim_line_start(line);
    for prefix in [
        "pub(crate) ",
        "pub(super) ",
        "pub ",
        "export ",
        "default ",
        "declare ",
        "public ",
        "private ",
        "protected ",
        "internal ",
        "abstract ",
        "sealed ",
        "final ",
        "data ",
        "value ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            trimmed = rest.trim_start();
        }
    }
    [
        "struct ",
        "enum ",
        "trait ",
        "interface ",
        "type ",
        "class ",
        "message ",
        "service ",
        "model ",
        "table ",
        "schema ",
        "input ",
        "CREATE TABLE ",
        "create table ",
    ]
    .iter()
    .any(|kw| trimmed.starts_with(kw))
}

fn is_multiline_signature_open(line: &str) -> bool {
    let trimmed = line.trim_end();
    let mut open_parens = 0usize;
    let mut close_parens = 0usize;
    let mut has_open_brace = false;
    for b in trimmed.bytes() {
        match b {
            b'(' => open_parens += 1,
            b')' => close_parens += 1,
            b'{' => has_open_brace = true,
            _ => {}
        }
    }
    if open_parens > 0
        && (open_parens > close_parens
            || (!has_open_brace && !trimmed.ends_with(';') && !trimmed.ends_with(':')))
    {
        return true;
    }
    let start = crate::query::trim_line_start(trimmed);
    (start.starts_with("impl ")
        || start.starts_with("impl<")
        || start.starts_with("pub trait ")
        || start.starts_with("trait ")
        || start.starts_with("export class ")
        || start.starts_with("class ")
        || start.starts_with("export interface ")
        || start.starts_with("interface "))
        && !trimmed.ends_with('{')
        && !trimmed.ends_with(';')
}

fn is_overload_or_stub_signature(line: &str) -> bool {
    let trimmed = crate::query::trim_line_start(line).trim_end();
    (trimmed.starts_with("export function ")
        || trimmed.starts_with("function ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("fn "))
        && trimmed.ends_with(';')
        && !trimmed.contains('{')
}

fn is_sfc_section_open(line: &str) -> bool {
    let trimmed = crate::query::trim_line_start(line);
    leading_indent_cols(line) == 0
        && (trimmed == "<script>"
            || trimmed.starts_with("<script ")
            || trimmed == "<template>"
            || trimmed.starts_with("<template ")
            || trimmed == "<style>"
            || trimmed.starts_with("<style ")
            || trimmed == "---")
}

fn is_sfc_section_close(line: &str) -> bool {
    let trimmed = crate::query::trim_line_start(line).trim_end();
    leading_indent_cols(line) == 0
        && (trimmed.starts_with("</script>")
            || trimmed.starts_with("</template>")
            || trimmed.starts_with("</style>")
            || trimmed == "---")
}

fn is_frontend_component_path(path: &str) -> bool {
    path.ends_with(".tsx")
        || path.ends_with(".jsx")
        || path.ends_with(".vue")
        || path.ends_with(".svelte")
        || path.ends_with(".astro")
}

fn is_multiline_jsx_or_call_open(line: &str) -> bool {
    let trimmed = line.trim_end();
    if trimmed.ends_with(['(', ',', '{', '<', '='])
        || trimmed.ends_with("=>")
        || trimmed.ends_with("=> (")
    {
        return true;
    }
    let start = crate::query::trim_line_start(trimmed);
    start.starts_with('<')
        && !start.starts_with("</")
        && !start.starts_with("<!--")
        && !trimmed.ends_with('>')
}

fn clamp_snippet_to_block(snippet: &mut Snippet, hits: &[Hit], radius: usize) {
    let is_doc = crate::document::is_document_path(&snippet.path);
    if (!is_doc && radius < 6) || (is_doc && radius == 0) || snippet.lines.len() <= 2 {
        return;
    }
    let mut min_hit = usize::MAX;
    let mut max_hit = 0usize;
    for hit in hits {
        if hit.line >= snippet.start && hit.line <= snippet.end && hit.path == snippet.path {
            min_hit = min_hit.min(hit.line);
            max_hit = max_hit.max(hit.line);
        }
    }
    if min_hit > max_hit {
        return;
    }
    let min_idx = min_hit - snippet.start;
    let max_idx = max_hit - snippet.start;
    let mut new_start_idx = 0usize;
    let mut new_end_idx = snippet.lines.len() - 1;
    // Git merge conflict block (`<<<<<<<` .. `=======` .. `>>>>>>>`) full preservation
    if let Some(conflict_start) = (0..=min_idx)
        .rev()
        .find(|&i| snippet.lines[i].starts_with("<<<<<<<"))
    {
        let already_closed_before = ((conflict_start + 1)..min_idx)
            .any(|i| snippet.lines[i].starts_with(">>>>>>>"));
        if !already_closed_before
            && let Some(conflict_end) = (max_idx..snippet.lines.len())
                .find(|&i| snippet.lines[i].starts_with(">>>>>>>"))
        {
            snippet.lines.truncate(conflict_end + 1);
            if conflict_start > 0 {
                snippet.lines.drain(..conflict_start);
            }
            snippet.start += conflict_start;
            snippet.end = snippet.start + snippet.lines.len() - 1;
            return;
        }
    }
    if crate::document::is_document_path(&snippet.path)
        && let Some((doc_start, doc_end)) = crate::document::clamp_document_snippet(
            &snippet.path,
            &snippet.lines,
            min_idx,
            max_idx,
        )
    {
        new_start_idx = doc_start;
        new_end_idx = doc_end;
    } else if snippet.path.ends_with(".py") || snippet.path.ends_with(".pyi") {
        let is_py_header = |line: &str| {
            leading_indent_cols(line) <= 4 && is_python_top_header(line.trim_start())
        };
        for idx in (1..=min_idx).rev() {
            if is_py_header(&snippet.lines[idx]) {
                let mut header_start = idx;
                while header_start > 0 {
                    let prev = &snippet.lines[header_start - 1];
                    let prev_trimmed = prev.trim_start();
                    if (leading_indent_cols(prev) <= 4 && prev_trimmed.starts_with('@'))
                        || (header_start >= 2
                            && (prev_trimmed.starts_with(')') || leading_indent_cols(prev) > 0)
                            && snippet.lines[..header_start]
                                .iter()
                                .rev()
                                .take(6)
                                .any(|l| leading_indent_cols(l) <= 4 && l.trim_start().starts_with('@')))
                    {
                        header_start -= 1;
                    } else {
                        break;
                    }
                }
                if header_start > 0
                    && (snippet.lines[header_start - 1].trim().is_empty()
                        || snippet.lines[header_start - 1]
                            .trim_start()
                            .starts_with("class "))
                {
                    new_start_idx = header_start;
                    break;
                }
            }
        }
        for idx in (max_idx + 1)..snippet.lines.len() {
            if is_py_header(&snippet.lines[idx])
                && snippet.lines[idx - 1].trim().is_empty()
            {
                let mut end_idx = idx - 1;
                while end_idx > max_idx && snippet.lines[end_idx].trim().is_empty() {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    } else if snippet.path.ends_with(".sql") {
        for idx in (1..=min_idx).rev() {
            if is_sql_statement_start(&snippet.lines[idx])
                && (snippet.lines[idx - 1].trim().is_empty()
                    || is_sql_statement_end(&snippet.lines[idx - 1])
                    || snippet.lines[idx - 1].trim_start().starts_with("--"))
            {
                let mut header_start = idx;
                while header_start > 0
                    && snippet.lines[header_start - 1].trim_start().starts_with("--")
                {
                    header_start -= 1;
                }
                new_start_idx = header_start;
                break;
            }
        }
        for idx in max_idx..snippet.lines.len() {
            if is_sql_statement_end(&snippet.lines[idx]) {
                new_end_idx = idx;
                break;
            }
            if idx > max_idx
                && is_sql_statement_start(&snippet.lines[idx])
                && snippet.lines[idx - 1].trim().is_empty()
            {
                let mut end_idx = idx - 1;
                while end_idx > max_idx && snippet.lines[end_idx].trim().is_empty() {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    } else if is_makefile_or_justfile_path(&snippet.path) {
        for idx in (1..=min_idx).rev() {
            if is_makefile_target_header(&snippet.lines[idx]) {
                let mut header_start = idx;
                while header_start > 0
                    && snippet.lines[header_start - 1].trim_start().starts_with('#')
                {
                    header_start -= 1;
                }
                if header_start == 0 || snippet.lines[header_start - 1].trim().is_empty() {
                    new_start_idx = header_start;
                    break;
                }
            }
        }
        for idx in (max_idx + 1)..snippet.lines.len() {
            if is_makefile_target_header(&snippet.lines[idx])
                && snippet.lines[idx - 1].trim().is_empty()
            {
                let mut end_idx = idx - 1;
                while end_idx > max_idx && snippet.lines[end_idx].trim().is_empty() {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    } else if is_dockerfile_path(&snippet.path) {
        let is_from_line = |line: &str| {
            leading_indent_cols(line) == 0
                && line
                    .trim_start()
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("FROM "))
        };
        for idx in (1..=min_idx).rev() {
            if is_from_line(&snippet.lines[idx]) {
                let mut header_start = idx;
                while header_start > 0
                    && snippet.lines[header_start - 1].trim_start().starts_with('#')
                {
                    header_start -= 1;
                }
                new_start_idx = header_start;
                break;
            }
        }
        for idx in (max_idx + 1)..snippet.lines.len() {
            if is_from_line(&snippet.lines[idx]) {
                let mut end_idx = idx - 1;
                while end_idx > max_idx
                    && (snippet.lines[end_idx].trim().is_empty()
                        || snippet.lines[end_idx].trim_start().starts_with('#'))
                {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    } else if snippet.path.ends_with(".toml") {
        let is_toml_section = |line: &str| {
            let t = line.trim();
            leading_indent_cols(line) == 0 && t.starts_with('[') && t.ends_with(']')
        };
        for idx in (0..=min_idx).rev() {
            if is_toml_section(&snippet.lines[idx]) {
                let mut header_start = idx;
                while header_start > 0
                    && snippet.lines[header_start - 1].trim_start().starts_with('#')
                {
                    header_start -= 1;
                }
                new_start_idx = header_start;
                break;
            }
        }
        for idx in (max_idx + 1)..snippet.lines.len() {
            if is_toml_section(&snippet.lines[idx]) {
                let mut end_idx = idx - 1;
                while end_idx > max_idx
                    && (snippet.lines[end_idx].trim().is_empty()
                        || snippet.lines[end_idx].trim_start().starts_with('#'))
                {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    } else if snippet.path.ends_with(".yaml") || snippet.path.ends_with(".yml") {
        let is_yaml_block_header = |line: &str| {
            let indent = leading_indent_cols(line);
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                return false;
            }
            (indent == 0 && t.ends_with(':'))
                || (indent <= 4
                    && (t.starts_with('/') && t.ends_with(':')
                        || t.starts_with("- name:")
                        || t.starts_with("- id:")))
        };
        let mut start_indent = None;
        for idx in (0..=min_idx).rev() {
            if is_yaml_block_header(&snippet.lines[idx]) {
                start_indent = Some(leading_indent_cols(&snippet.lines[idx]));
                let mut header_start = idx;
                while header_start > 0
                    && snippet.lines[header_start - 1].trim_start().starts_with('#')
                {
                    header_start -= 1;
                }
                new_start_idx = header_start;
                break;
            }
        }
        if let Some(s_indent) = start_indent {
            for idx in (max_idx + 1)..snippet.lines.len() {
                let t = snippet.lines[idx].trim();
                if !t.is_empty()
                    && !t.starts_with('#')
                    && leading_indent_cols(&snippet.lines[idx]) <= s_indent
                    && (is_yaml_block_header(&snippet.lines[idx])
                        || (s_indent == 0 && leading_indent_cols(&snippet.lines[idx]) == 0))
                {
                    let mut end_idx = idx - 1;
                    while end_idx > max_idx && snippet.lines[end_idx].trim().is_empty() {
                        end_idx -= 1;
                    }
                    new_end_idx = end_idx;
                    break;
                }
            }
        }
    } else {
        let is_sfc = snippet.path.ends_with(".vue")
            || snippet.path.ends_with(".svelte")
            || snippet.path.ends_with(".astro");
        let is_end_lang = is_end_keyword_language_path(&snippet.path);
        let is_block_close = |line: &str| {
            if leading_indent_cols(line) > 4 {
                return false;
            }
            let trimmed = line.trim();
            trimmed == "}"
                || trimmed == "};"
                || trimmed == "});"
                || trimmed == "})"
                || trimmed == "})?"
                || trimmed == "})?;"
                || trimmed == "]);"
                || trimmed == "])"
                || trimmed == "));"
                || trimmed == "))"
                || trimmed == ");"
                || trimmed.starts_with("} satisfies ")
                || trimmed.starts_with("} as ")
                || trimmed.starts_with("}; //")
                || trimmed.starts_with("}); //")
                || trimmed.starts_with("}).")
                || (is_end_lang
                    && (trimmed == "end"
                        || trimmed == "fi"
                        || trimmed == "done"
                        || trimmed == "esac"))
        };
        let mut matched_header_indent: Option<usize> = None;
        for idx in (0..=min_idx).rev() {
            if is_sfc && is_sfc_section_open(&snippet.lines[idx]) {
                new_start_idx = idx;
                break;
            }
            if is_sfc && idx < min_idx && is_sfc_section_close(&snippet.lines[idx]) {
                let mut candidate = idx + 1;
                while candidate < min_idx && snippet.lines[candidate].trim().is_empty() {
                    candidate += 1;
                }
                new_start_idx = candidate;
                break;
            }
            if is_block_definition_header(&snippet.lines[idx]) {
                let header_start = rewind_leading_docs_and_attrs(&snippet.lines, idx);
                let def_indent = leading_indent_cols(&snippet.lines[idx]);
                let valid_boundary = header_start == 0
                    || snippet.lines[header_start - 1].trim().is_empty()
                    || (is_sfc && is_sfc_section_open(&snippet.lines[header_start - 1]))
                    || is_block_close(&snippet.lines[header_start - 1])
                    || (snippet.lines[header_start - 1].trim_end().ends_with('{')
                        && leading_indent_cols(&snippet.lines[header_start - 1]) < def_indent);
                if valid_boundary {
                    new_start_idx = header_start;
                    matched_header_indent = Some(def_indent);
                    break;
                }
            }
            if idx > 0 && idx < min_idx && is_block_close(&snippet.lines[idx]) {
                let mut candidate = idx + 1;
                while candidate < min_idx && snippet.lines[candidate].trim().is_empty() {
                    candidate += 1;
                }
                new_start_idx = candidate;
                break;
            }
        }
        if new_start_idx == 0 && min_idx > 0 && is_block_close(&snippet.lines[0]) {
            let mut candidate = 1;
            while candidate < min_idx && snippet.lines[candidate].trim().is_empty() {
                candidate += 1;
            }
            new_start_idx = candidate;
        }
        let mut effective_max_idx = max_idx;
        if is_multiline_signature_open(&snippet.lines[effective_max_idx]) {
            for idx in (effective_max_idx + 1)..snippet.lines.len().min(effective_max_idx + 8) {
                effective_max_idx = idx;
                let t = snippet.lines[idx].trim();
                if t.ends_with('{') || t.ends_with(';') || t.ends_with("=>") {
                    if t.ends_with('{') && idx + 1 < snippet.lines.len() {
                        effective_max_idx = idx + 1;
                    }
                    break;
                }
            }
        }
        for idx in effective_max_idx..snippet.lines.len().saturating_sub(1) {
            if is_sfc && idx > effective_max_idx && is_sfc_section_close(&snippet.lines[idx]) {
                new_end_idx = idx;
                break;
            }
            if is_sfc && idx > effective_max_idx && is_sfc_section_open(&snippet.lines[idx]) {
                let mut end_idx = idx - 1;
                while end_idx > effective_max_idx && snippet.lines[end_idx].trim().is_empty() {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
            let close_indent = leading_indent_cols(&snippet.lines[idx]);
            if is_block_close(&snippet.lines[idx])
                && matched_header_indent.is_none_or(|h_ind| close_indent <= h_ind)
                && (snippet.lines[idx + 1].trim().is_empty()
                    || (is_sfc && is_sfc_section_close(&snippet.lines[idx + 1]))
                    || (is_block_close(&snippet.lines[idx + 1])
                        && leading_indent_cols(&snippet.lines[idx + 1]) < close_indent)
                    || is_block_definition_header(&snippet.lines[idx + 1]))
            {
                new_end_idx = idx;
                break;
            }
            if idx > effective_max_idx
                && is_block_definition_header(&snippet.lines[idx])
                && !is_overload_or_stub_signature(&snippet.lines[idx - 1])
                && snippet.lines[idx - 1].trim().is_empty()
            {
                let mut end_idx = idx - 1;
                while end_idx > effective_max_idx && snippet.lines[end_idx].trim().is_empty() {
                    end_idx -= 1;
                }
                new_end_idx = end_idx;
                break;
            }
        }
    }
    while new_start_idx < min_idx && snippet.lines[new_start_idx].trim().is_empty() {
        new_start_idx += 1;
    }
    while new_end_idx > max_idx && snippet.lines[new_end_idx].trim().is_empty() {
        new_end_idx -= 1;
    }
    if (new_start_idx > 0 || new_end_idx + 1 < snippet.lines.len())
        && new_start_idx <= min_idx
        && max_idx <= new_end_idx
    {
        snippet.lines.truncate(new_end_idx + 1);
        if new_start_idx > 0 {
            snippet.lines.drain(..new_start_idx);
        }
        snippet.start += new_start_idx;
        snippet.end = snippet.start + snippet.lines.len() - 1;
    }
}

pub(crate) fn assemble(
    result: SearchResult,
    radius: usize,
    read: impl FnOnce(&[ReadRange]) -> Result<Vec<Snippet>>,
) -> Result<ContextResult> {
    assemble_inner(result, radius, true, read)
}

pub(crate) fn assemble_trusted(
    result: SearchResult,
    radius: usize,
    read: impl FnOnce(&[ReadRange]) -> Result<Vec<Snippet>>,
) -> Result<ContextResult> {
    assemble_inner(result, radius, false, read)
}

fn assemble_inner(
    result: SearchResult,
    radius: usize,
    verify_lines: bool,
    read: impl FnOnce(&[ReadRange]) -> Result<Vec<Snippet>>,
) -> Result<ContextResult> {
    let has_definition_hit = radius >= 6
        && result.matches.iter().any(|hit| {
            !crate::document::is_document_path(&hit.path)
                && (crate::query::is_definition_line(&hit.text)
                    || is_python_top_header(hit.text.trim_start()))
        });
    let mut ranges: Vec<ReadRange> = Vec::with_capacity(result.matches.len());
    for hit in &result.matches {
        let (above, below, max_span) = if has_definition_hit {
            let is_doc = crate::document::is_document_path(&hit.path);
            let is_def = crate::query::is_definition_line(&hit.text)
                || is_python_top_header(hit.text.trim_start())
                || (is_doc && crate::document::is_document_definition_line(&hit.text));
            if is_def {
                if is_doc {
                    (1usize, radius.min(10), 24usize)
                } else if is_type_or_schema_definition(&hit.text) {
                    (radius.min(5), radius.min(10), 24usize)
                } else if is_frontend_component_path(&hit.path) {
                    (2usize, radius.min(7), 20usize)
                } else if is_multiline_signature_open(&hit.text) {
                    (radius.min(4), radius.min(8), 20usize)
                } else {
                    (1usize, radius.min(5), 16usize)
                }
            } else if is_doc {
                (radius.min(3), radius.min(5), 16usize)
            } else if result.matches.len() <= 8 && is_multiline_jsx_or_call_open(&hit.text) {
                (1usize, 2usize, 5usize)
            } else if result.matches.len() <= 6
                && hit.text.trim().len() < 24
            {
                // Short/non-unique line (e.g. `return Ok(());` or `break;`): include 1 line of context
                // so VS Code `edit` does not fail with "Multiple matches found".
                (1usize, 1usize, 4usize)
            } else {
                (0usize, 0usize, 2usize)
            }
        } else {
            (radius, radius, 500usize)
        };
        let start = hit.line.saturating_sub(above).max(1);
        let end = hit.line.saturating_add(below);
        let max_gap = if has_definition_hit { 1 } else { 0 };
        if let Some(last) = ranges.last_mut()
            && last.path == hit.path
            && end.saturating_sub(last.start) < max_span
        {
            let merged = crate::ranking_kernels::merge_adjacent_line_spans(
                &[(last.start, last.end), (start, end)],
                max_gap,
            );
            if merged.len() == 1 {
                last.start = merged[0].0;
                last.end = merged[0].1;
                continue;
            }
        }
        ranges.push(ReadRange {
            path: hit.path.clone(),
            start,
            end,
        });
    }
    let mut snippets = if ranges.is_empty() {
        Vec::new()
    } else {
        read(&ranges)?
    };
    for snippet in &mut snippets {
        clamp_snippet_to_block(snippet, &result.matches, radius);
    }
    coalesce_adjacent_snippets(&mut snippets);
    if verify_lines {
        let mut snippet_cursor = 0usize;
        for hit in &result.matches {
            while snippet_cursor < snippets.len()
                && (snippets[snippet_cursor].path != hit.path
                    || snippets[snippet_cursor].end < hit.line)
            {
                snippet_cursor += 1;
            }
            let current = snippets
                .get(snippet_cursor)
                .filter(|s| s.path == hit.path && s.start <= hit.line && s.end >= hit.line)
                .or_else(|| {
                    snippets
                        .iter()
                        .find(|s| s.path == hit.path && s.start <= hit.line && s.end >= hit.line)
                })
                .and_then(|s| s.lines.get(hit.line - s.start));
            if current != Some(&hit.text) {
                return Err(
                    invalid("file changed between search and read; retry the request").into(),
                );
            }
        }
    }
    let consistency = format!(
        "{}; matched lines checked against read; hashes describe read versions; revalidate live files before editing",
        result.consistency
    );
    let output = ContextResult {
        search: result,
        snippets,
        consistency,
    };
    check_context_size(&output)?;
    Ok(output)
}

fn coalesce_adjacent_snippets(snippets: &mut Vec<Snippet>) {
    if snippets.len() <= 1 {
        return;
    }
    let mut merged: Vec<Snippet> = Vec::with_capacity(snippets.len());
    for current in snippets.drain(..) {
        if let Some(prev) = merged.last_mut()
            && prev.path == current.path
            && prev.sha256 == current.sha256
            && current.start >= prev.start
            && current.start <= prev.end.saturating_add(1)
            && current.end.max(prev.end) - prev.start < 500
        {
            if current.end > prev.end {
                let skip = (prev.end + 1).saturating_sub(current.start);
                if skip < current.lines.len() {
                    prev.lines.reserve(current.lines.len() - skip);
                    prev.lines.extend_from_slice(&current.lines[skip..]);
                    prev.end = current.end;
                }
            }
        } else {
            merged.push(current);
        }
    }
    *snippets = merged;
}
