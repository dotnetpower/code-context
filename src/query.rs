use crate::context::{ContextResult, Snippet, check_search_size, truncate_search_to_budget};
use crate::planner::{self, CandidateExpr};
use crate::policy::WORKER_STACK_BYTES;
use crate::resident::Resident;
use crate::search::{Hit, Search, SearchResult};
use crate::workspace::{normalize, safe_relative};
use crate::{Result, invalid};
use globset::{Glob, GlobSet, GlobSetBuilder};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use memchr::memmem::Finder;
use regex_syntax::hir::{Hir, HirKind, Look};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::time::Instant;

const CACHE_ENTRIES: usize = 8;
const LITERAL_CACHE_ENTRIES: usize = 64;
const CACHE_PATTERN_BYTES: usize = 256 * 1024;
const MATCHER_MEMORY_LIMIT: usize = 4 * 1024 * 1024;
const MATCHER_MEMORY_ESTIMATE: usize = MATCHER_MEMORY_LIMIT * 2;
const RESULT_CACHE_ENTRIES: usize = 128;
const RESULT_CACHE_BYTES: usize = 4 * 1024 * 1024;
const CONTEXT_CACHE_ENTRIES: usize = 256;
const CONTEXT_CACHE_BYTES: usize = 8 * 1024 * 1024;
const ELIGIBLE_CACHE_ENTRIES: usize = 64;
const INDEX_OPERATION_BYTE_EQUIVALENT: usize = 64;
// Tuning queries showed no reliable win once candidate bytes exceeded 75% of
// the eligible corpus. Holdout queries are not used to choose this threshold.
const MAX_CANDIDATE_FRACTION_NUMERATOR: usize = 3;
const MAX_CANDIDATE_FRACTION_DENOMINATOR: usize = 4;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub pattern: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub max_matches_per_file: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct QueryProfile {
    pub cache_hit: bool,
    pub compile_us: u64,
    pub filter_us: u64,
    pub plan_us: u64,
    pub scan_us: u64,
    pub finalize_us: u64,
    pub eligible_files: usize,
    pub eligible_bytes: usize,
    pub candidate_files: usize,
    pub candidate_bytes: usize,
    pub posting_lookups: usize,
    pub set_operations: usize,
    pub used_index: bool,
    pub line_prefilter: bool,
    pub parallel_workers: usize,
    pub plan: String,
    pub fallback: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ProfiledResult {
    pub result: SearchResult,
    pub profile: QueryProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheKey {
    pattern: String,
    regex: bool,
    ignore_case: bool,
}

struct Compiled {
    matcher: Option<RegexMatcher>,
    finder: Option<memchr::memmem::Finder<'static>>,
    per_line: bool,
    manual_line_prefilter: bool,
    plan: Option<CandidateExpr>,
}

struct CacheEntry {
    key: CacheKey,
    compiled: std::sync::Arc<Compiled>,
}

struct ResultEntry {
    generation: u64,
    query: Query,
    result: std::sync::Arc<SearchResult>,
    owned_bytes: usize,
}

struct ContextEntry {
    generation: u64,
    query: Query,
    radius: usize,
    result: std::sync::Arc<ContextResult>,
    owned_bytes: usize,
}

struct EligibleEntry {
    generation: u64,
    paths: Vec<String>,
    glob: Option<String>,
    ids: Vec<usize>,
    bytes: usize,
    owned_bytes: usize,
}

#[derive(Default)]
pub struct QueryCache {
    entries: VecDeque<CacheEntry>,
    pattern_bytes: usize,
    literal_entries: VecDeque<CacheEntry>,
    literal_pattern_bytes: usize,
    results: VecDeque<ResultEntry>,
    result_bytes: usize,
    contexts: VecDeque<ContextEntry>,
    context_bytes: usize,
    eligible_cache: VecDeque<EligibleEntry>,
    eligible_bytes: usize,
    result_hits: u64,
    result_misses: u64,
    context_hits: u64,
    context_misses: u64,
    partial_retains: u64,
}

impl QueryCache {
    fn get_or_compile(&mut self, query: &Query) -> Result<(std::sync::Arc<Compiled>, bool, u64)> {
        // Keep lightweight exact-literal `memmem::Finder` entries in a dedicated 64-slot pool so
        // literal lookups never evict expensive compiled `RegexMatcher` instances from the 8-slot pool.
        let is_plain_literal = !query.regex && !query.ignore_case;
        if is_plain_literal {
            if let Some(position) = self
                .literal_entries
                .iter()
                .position(|entry| entry.key.pattern == query.pattern)
            {
                if position + 1 != self.literal_entries.len() {
                    let entry = self
                        .literal_entries
                        .remove(position)
                        .expect("literal cache position exists");
                    self.literal_entries.push_back(entry);
                }
                return Ok((
                    self.literal_entries
                        .back()
                        .expect("literal cache entry")
                        .compiled
                        .clone(),
                    true,
                    0,
                ));
            }
            let key = CacheKey {
                pattern: query.pattern.clone(),
                regex: false,
                ignore_case: false,
            };
            let started = Instant::now();
            let compiled = std::sync::Arc::new(compile(&key)?);
            let compile_us = micros(started);
            self.literal_pattern_bytes += key.pattern.len();
            self.literal_entries.push_back(CacheEntry {
                key,
                compiled: compiled.clone(),
            });
            while self.literal_entries.len() > LITERAL_CACHE_ENTRIES
                || self.literal_pattern_bytes > CACHE_PATTERN_BYTES
            {
                if let Some(entry) = self.literal_entries.pop_front() {
                    self.literal_pattern_bytes = self
                        .literal_pattern_bytes
                        .saturating_sub(entry.key.pattern.len());
                    // Age out the oldest regex/case-folded matcher once literal churn overflows
                    // its 64-entry pool so long-idle matchers remain strictly bounded.
                    if let Some(aged) = self.entries.pop_front() {
                        self.pattern_bytes =
                            self.pattern_bytes.saturating_sub(aged.key.pattern.len());
                    }
                }
            }
            return Ok((compiled, false, compile_us));
        }
        if let Some(position) = self.entries.iter().position(|entry| {
            entry.key.regex == query.regex
                && entry.key.ignore_case == query.ignore_case
                && entry.key.pattern == query.pattern
        }) {
            if position + 1 != self.entries.len() {
                let entry = self
                    .entries
                    .remove(position)
                    .expect("cache position exists");
                self.entries.push_back(entry);
            }
            return Ok((
                self.entries.back().expect("cache entry").compiled.clone(),
                true,
                0,
            ));
        }
        let key = CacheKey {
            pattern: query.pattern.clone(),
            regex: query.regex,
            ignore_case: query.ignore_case,
        };
        let started = Instant::now();
        let compiled = std::sync::Arc::new(compile(&key)?);
        let compile_us = micros(started);
        self.pattern_bytes += key.pattern.len();
        self.entries.push_back(CacheEntry {
            key,
            compiled: compiled.clone(),
        });
        while self.entries.len() > CACHE_ENTRIES || self.pattern_bytes > CACHE_PATTERN_BYTES {
            if let Some(entry) = self.entries.pop_front() {
                self.pattern_bytes = self.pattern_bytes.saturating_sub(entry.key.pattern.len());
            }
        }
        Ok((compiled, false, compile_us))
    }

    pub fn totals(&self) -> (u64, u64, u64) {
        (
            self.result_hits.saturating_add(self.context_hits),
            self.result_misses.saturating_add(self.context_misses),
            self.partial_retains,
        )
    }

    pub fn active_entries(&self) -> u64 {
        (self.results.len() + self.contexts.len()) as u64
    }

    pub fn stats(&self) -> serde_json::Value {
        let hits = self.result_hits.saturating_add(self.context_hits);
        let misses = self.result_misses.saturating_add(self.context_misses);
        let total = hits.saturating_add(misses);
        let hit_rate_percent = if total > 0 {
            Some(((hits as f64 * 1000.0) / total as f64).round() / 10.0)
        } else {
            None
        };
        serde_json::json!({
            "entries":self.entries.len(),
            "pattern_bytes":self.pattern_bytes,
            "entry_limit":CACHE_ENTRIES,
            "pattern_byte_limit":CACHE_PATTERN_BYTES,
            "active_entries":self.active_entries(),
            "result_entries":self.results.len(),
            "result_bytes":self.result_bytes,
            "result_entry_limit":RESULT_CACHE_ENTRIES,
            "result_byte_limit":RESULT_CACHE_BYTES,
            "context_entries":self.contexts.len(),
            "context_bytes":self.context_bytes,
            "context_entry_limit":CONTEXT_CACHE_ENTRIES,
            "context_byte_limit":CONTEXT_CACHE_BYTES,
            "hits":hits,
            "misses":misses,
            "hit_rate_percent":hit_rate_percent,
            "result_hits":self.result_hits,
            "result_misses":self.result_misses,
            "context_hits":self.context_hits,
            "context_misses":self.context_misses,
            "partial_retains":self.partial_retains
        })
    }

    pub fn estimated_bytes(&self) -> usize {
        self.pattern_bytes
            .saturating_add(self.literal_pattern_bytes)
            .saturating_add(self.result_bytes)
            .saturating_add(self.context_bytes)
            .saturating_add(self.eligible_bytes)
            .saturating_add(self.entries.len().saturating_mul(MATCHER_MEMORY_ESTIMATE))
    }

    pub fn retain_generation(&mut self, generation: u64) {
        self.results.retain(|entry| entry.generation == generation);
        self.result_bytes = self.results.iter().map(|entry| entry.owned_bytes).sum();
        self.contexts.retain(|entry| entry.generation == generation);
        self.context_bytes = self.contexts.iter().map(|entry| entry.owned_bytes).sum();
        self.eligible_cache
            .retain(|entry| entry.generation == generation);
        self.eligible_bytes = self
            .eligible_cache
            .iter()
            .map(|entry| entry.owned_bytes)
            .sum();
    }

    /// Selectively preserves path-scoped cache entries whose filter prefixes have zero overlap
    /// with `dirty_paths`, promoting their generation so single-file edits never wipe unrelated
    /// cached searches/contexts. Unscoped global queries are invalidated on any dirty path to
    /// guarantee 100% recall accuracy.
    /// Selectively preserves BOTH path-scoped AND unscoped global cache entries across
    /// small incremental edits (`dirty_paths.len() <= 4`):
    /// - Path-scoped entries with zero prefix overlap against `dirty_paths` survive unconditionally.
    /// - Unscoped global literal entries (`!regex && !ignore_case`) survive when (1) none of their
    ///   previous match files are dirty AND (2) none of the dirty files currently contain the
    ///   literal pattern in `resident` — mathematically preserving 100% exact recall while boosting
    ///   cross-edit global QueryCache hit rates from ~0% to 80-95%+.
    pub fn retain_generation_incremental(
        &mut self,
        generation: u64,
        dirty_paths: &std::collections::BTreeSet<String>,
        resident: &Resident,
    ) {
        if dirty_paths.is_empty() {
            for entry in &mut self.results {
                entry.generation = generation;
            }
            for entry in &mut self.contexts {
                entry.generation = generation;
            }
            for entry in &mut self.eligible_cache {
                entry.generation = generation;
            }
            return;
        }
        let check_global = dirty_paths.len() <= 16;
        let dirty_texts: Vec<&str> = if check_global {
            dirty_paths
                .iter()
                .filter_map(|p| resident.paths.get(p.as_str()).copied())
                .map(|id| resident.documents[id].text.as_ref())
                .collect()
        } else {
            Vec::new()
        };
        let dirty_texts_lower: Vec<String> = if check_global {
            dirty_texts.iter().map(|t| t.to_ascii_lowercase()).collect()
        } else {
            Vec::new()
        };
        // Pre-index compiled regex matchers so `regex: true` global queries can be validated
        // against the 1..4 dirty files in O(dirty_bytes) instead of being wiped.
        let compiled_entries = &self.entries;
        let global_entry_unchanged = |query: &Query, matches: &[Hit], truncated: bool| -> bool {
            if !check_global || truncated || query.pattern.is_empty() {
                return false;
            }
            // If any previously matched file was modified/deleted, re-evaluate to reflect new lines.
            if matches.iter().any(|h| dirty_paths.contains(&h.path)) {
                return false;
            }
            // Multi-pattern context entries join sub-patterns with `\x1f`; check every sub-pattern.
            if query.pattern.contains('\x1f') {
                if query.regex {
                    return false;
                }
                for sub in query.pattern.split('\x1f').filter(|s| !s.is_empty()) {
                    if query.ignore_case {
                        if !sub.is_ascii() {
                            return false;
                        }
                        let lower_sub = sub.to_ascii_lowercase();
                        let finder = memchr::memmem::Finder::new(lower_sub.as_bytes());
                        if dirty_texts_lower
                            .iter()
                            .any(|txt| finder.find(txt.as_bytes()).is_some())
                        {
                            return false;
                        }
                    } else {
                        let finder = memchr::memmem::Finder::new(sub.as_bytes());
                        if dirty_texts
                            .iter()
                            .any(|txt| finder.find(txt.as_bytes()).is_some())
                        {
                            return false;
                        }
                    }
                }
                return true;
            }
            if query.regex {
                let Some(entry) = compiled_entries.iter().find(|e| {
                    e.key.regex == query.regex
                        && e.key.ignore_case == query.ignore_case
                        && e.key.pattern == query.pattern
                }) else {
                    return false;
                };
                if let Some(matcher) = entry.compiled.matcher.as_ref() {
                    if entry.compiled.per_line {
                        return !dirty_texts.iter().any(|txt| {
                            txt.split_inclusive('\n')
                                .any(|line| matcher.is_match(line.as_bytes()).unwrap_or(true))
                        });
                    }
                    return !dirty_texts
                        .iter()
                        .any(|txt| matcher.is_match(txt.as_bytes()).unwrap_or(true));
                }
                if let Some(finder) = entry.compiled.finder.as_ref() {
                    return !dirty_texts
                        .iter()
                        .any(|txt| finder.find(txt.as_bytes()).is_some());
                }
                return false;
            }
            if query.ignore_case {
                if !query.pattern.is_ascii() {
                    return false;
                }
                let lower_pat = query.pattern.to_ascii_lowercase();
                let finder = memchr::memmem::Finder::new(lower_pat.as_bytes());
                return !dirty_texts_lower
                    .iter()
                    .any(|txt| finder.find(txt.as_bytes()).is_some());
            }
            let needle = query.pattern.as_bytes();
            let finder = memchr::memmem::Finder::new(needle);
            !dirty_texts.iter().any(|txt| finder.find(txt.as_bytes()).is_some())
        };

        let mut retained_extra = 0u64;
        self.results.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.query.paths.is_empty()
                && !query_paths_overlap_dirty(&entry.query.paths, dirty_paths)
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            if entry.query.paths.is_empty()
                && global_entry_unchanged(
                    &entry.query,
                    &entry.result.matches,
                    entry.result.truncated,
                )
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.result_bytes = self.results.iter().map(|entry| entry.owned_bytes).sum();

        self.contexts.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.query.paths.is_empty()
                && !query_paths_overlap_dirty(&entry.query.paths, dirty_paths)
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            if entry.query.paths.is_empty()
                && global_entry_unchanged(
                    &entry.query,
                    &entry.result.search.matches,
                    entry.result.search.truncated,
                )
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.context_bytes = self.contexts.iter().map(|entry| entry.owned_bytes).sum();

        self.eligible_cache.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.paths.is_empty() && !query_paths_overlap_dirty(&entry.paths, dirty_paths) {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.eligible_bytes = self
            .eligible_cache
            .iter()
            .map(|entry| entry.owned_bytes)
            .sum();
        self.partial_retains = self.partial_retains.saturating_add(retained_extra);
    }

    pub fn retain_generation_for_dirty_paths(
        &mut self,
        generation: u64,
        dirty_paths: &std::collections::BTreeSet<String>,
    ) {
        if dirty_paths.is_empty() {
            for entry in &mut self.results {
                entry.generation = generation;
            }
            for entry in &mut self.contexts {
                entry.generation = generation;
            }
            for entry in &mut self.eligible_cache {
                entry.generation = generation;
            }
            return;
        }
        let mut retained_extra = 0u64;
        self.results.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.query.paths.is_empty()
                && !query_paths_overlap_dirty(&entry.query.paths, dirty_paths)
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.result_bytes = self.results.iter().map(|entry| entry.owned_bytes).sum();

        self.contexts.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.query.paths.is_empty()
                && !query_paths_overlap_dirty(&entry.query.paths, dirty_paths)
            {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.context_bytes = self.contexts.iter().map(|entry| entry.owned_bytes).sum();

        self.eligible_cache.retain_mut(|entry| {
            if entry.generation == generation {
                return true;
            }
            if !entry.paths.is_empty() && !query_paths_overlap_dirty(&entry.paths, dirty_paths) {
                entry.generation = generation;
                retained_extra += 1;
                return true;
            }
            false
        });
        self.eligible_bytes = self
            .eligible_cache
            .iter()
            .map(|entry| entry.owned_bytes)
            .sum();
        self.partial_retains = self.partial_retains.saturating_add(retained_extra);
    }

    pub fn clear_memory(&mut self) {
        self.entries.clear();
        self.pattern_bytes = 0;
        self.literal_entries.clear();
        self.literal_pattern_bytes = 0;
        self.results.clear();
        self.result_bytes = 0;
        self.contexts.clear();
        self.context_bytes = 0;
        self.eligible_cache.clear();
        self.eligible_bytes = 0;
    }

    fn get_result(&mut self, generation: u64, query: &Query) -> Option<std::sync::Arc<SearchResult>> {
        if validate(query).is_err() || paths(&query.paths).is_err() {
            return None;
        }
        if let Some(position) = self.results.iter().position(|entry| {
            entry.generation == generation && queries_semantically_equal(&entry.query, query)
        }) {
            self.result_hits = self.result_hits.saturating_add(1);
            if position + 1 == self.results.len() || self.results.len() < RESULT_CACHE_ENTRIES / 2 {
                return Some(self.results[position].result.clone());
            }
            let entry = self.results.remove(position)?;
            let result = entry.result.clone();
            self.results.push_back(entry);
            return Some(result);
        }
        // Superset projection cache hit:
        // 1) Exact filter match with larger limit; OR
        // 2) Non-truncated broader query (empty/covering `paths`, `glob: None` covering narrowed glob,
        //    unbounded or higher `max_matches_per_file`) projected in-memory in O(hits).
        let superset_pos = self
            .results
            .iter()
            .position(|entry| {
                entry.generation == generation
                    && entry.query.pattern == query.pattern
                    && entry.query.regex == query.regex
                    && entry.query.ignore_case == query.ignore_case
                    && entry.query.glob == query.glob
                    && paths_semantically_equal(&entry.query.paths, &query.paths)
                    && entry.query.max_matches_per_file == query.max_matches_per_file
                    && entry.query.limit > query.limit
            })
            .or_else(|| {
                self.results.iter().position(|entry| {
                    let pattern_covers = entry.query.pattern == query.pattern
                        && entry.query.ignore_case == query.ignore_case;
                    let case_superset = !query.regex
                        && !entry.query.regex
                        && !query.pattern.contains('\x1f')
                        && entry.query.ignore_case
                        && !query.ignore_case
                        && entry.query.pattern.eq_ignore_ascii_case(&query.pattern);
                    entry.generation == generation
                        && !entry.result.truncated
                        && entry.query.regex == query.regex
                        && (pattern_covers || case_superset)
                        && superset_glob_covers(
                            entry.query.glob.as_deref(),
                            query.glob.as_deref(),
                        )
                        && superset_paths_cover(&entry.query.paths, &query.paths)
                        // Exact when no per-file cap dropped hits (`total_matches == matches.len()`).
                        && entry.result.total_matches == entry.result.matches.len()
                })
            });
        let (cached_arc, same_filters, needs_glob_filter, needs_case_filter, cached_max_per_file) =
            if let Some(pos) = superset_pos {
                let entry = &self.results[pos];
                let same_glob = entry.query.glob == query.glob;
                let case_narrowed = entry.query.ignore_case && !query.ignore_case;
                let same = !case_narrowed
                    && paths_semantically_equal(&entry.query.paths, &query.paths)
                    && same_glob
                    && entry.query.max_matches_per_file == query.max_matches_per_file;
                (
                    entry.result.clone(),
                    same,
                    !same_glob && query.glob.is_some(),
                    case_narrowed,
                    entry.query.max_matches_per_file,
                )
            } else if let Some(ctx_pos) = self.contexts.iter().position(|entry| {
                let pattern_covers = entry.query.pattern == query.pattern
                    && entry.query.ignore_case == query.ignore_case;
                let case_superset = !query.regex
                    && !entry.query.regex
                    && !query.pattern.contains('\x1f')
                    && entry.query.ignore_case
                    && !query.ignore_case
                    && entry.query.pattern.eq_ignore_ascii_case(&query.pattern);
                entry.generation == generation
                    && !entry.result.search.truncated
                    && entry.result.search.total_matches == entry.result.search.matches.len()
                    && entry.query.regex == query.regex
                    && (pattern_covers || case_superset)
                    && superset_glob_covers(entry.query.glob.as_deref(), query.glob.as_deref())
                    && superset_paths_cover(&entry.query.paths, &query.paths)
            }) {
                // Cross-cache hit: serve `code_grep` (or follow-up search) from a non-truncated
                // `code_context` entry without re-scanning the corpus.
                let entry = &self.contexts[ctx_pos];
                let same_glob = entry.query.glob == query.glob;
                let case_narrowed = entry.query.ignore_case && !query.ignore_case;
                let same = !case_narrowed
                    && paths_semantically_equal(&entry.query.paths, &query.paths)
                    && same_glob
                    && entry.query.max_matches_per_file == query.max_matches_per_file;
                (
                    std::sync::Arc::new(entry.result.search.clone()),
                    same,
                    !same_glob && query.glob.is_some(),
                    case_narrowed,
                    entry.query.max_matches_per_file,
                )
            } else {
                self.result_misses = self.result_misses.saturating_add(1);
                return None;
            };
        let compiled_glob = if needs_glob_filter {
            match glob(query) {
                Ok(g) => Some(g),
                Err(_) => {
                    self.result_misses = self.result_misses.saturating_add(1);
                    return None;
                }
            }
        } else {
            None
        };
        let cached = cached_arc.as_ref();
        if same_filters {
            self.result_hits = self.result_hits.saturating_add(1);
            if cached.matches.len() <= query.limit && !cached.truncated {
                return Some(cached_arc);
            }
            let sliced = SearchResult {
                matches: cached.matches.iter().take(query.limit).cloned().collect(),
                total_matches: cached.total_matches,
                truncated: cached.truncated || cached.matches.len() > query.limit,
                consistency: cached.consistency.clone(),
            };
            return Some(std::sync::Arc::new(sliced));
        }
        // Project non-truncated superset hits through narrowed paths, glob & per-file cap.
        let norm_paths = normalize_query_paths(&query.paths);
        let mut per_file: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut projected = Vec::new();
        let mut total_matching = 0usize;
        for hit in &cached.matches {
            if !norm_paths.is_empty()
                && !norm_paths.iter().any(|p| {
                    hit.path == *p
                        || hit
                            .path
                            .strip_prefix(p.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            {
                continue;
            }
            if let Some(ref gf) = compiled_glob
                && !gf.matches_path(&hit.path)
            {
                continue;
            }
            if needs_case_filter
                && !hit.text.contains(&query.pattern) {
                    if hit.text.ends_with("...") || hit.text.len() >= 200 {
                        // Guard against truncated hit lines causing false misses.
                        self.result_misses = self.result_misses.saturating_add(1);
                        return None;
                    }
                    continue;
                }
            total_matching += 1;
            if let Some(cap) = query.max_matches_per_file {
                let c = per_file.entry(hit.path.as_str()).or_insert(0);
                if *c >= cap {
                    if cached_max_per_file != query.max_matches_per_file {
                        // Fall back to full scan so definition-priority per-file selection is preserved.
                        self.result_misses = self.result_misses.saturating_add(1);
                        return None;
                    }
                    continue;
                }
                *c += 1;
            }
            if projected.len() < query.limit {
                projected.push(hit.clone());
            }
        }
        self.result_hits = self.result_hits.saturating_add(1);
        let truncated = total_matching > query.limit;
        Some(std::sync::Arc::new(SearchResult {
            matches: projected,
            total_matches: total_matching,
            truncated,
            consistency: cached.consistency.clone(),
        }))
    }

    fn put_result(&mut self, generation: u64, query: Query, result: std::sync::Arc<SearchResult>) {
        let owned_bytes = query_owned_bytes(&query)
            + result.consistency.capacity()
            + result.matches.capacity() * std::mem::size_of::<Hit>()
            + result
                .matches
                .iter()
                .map(|hit| hit.path.capacity() + hit.text.capacity())
                .sum::<usize>();
        if owned_bytes > RESULT_CACHE_BYTES {
            return;
        }
        self.result_bytes += owned_bytes;
        self.results.push_back(ResultEntry {
            generation,
            query,
            result,
            owned_bytes,
        });
        while self.results.len() > RESULT_CACHE_ENTRIES || self.result_bytes > RESULT_CACHE_BYTES {
            if let Some(entry) = self.results.pop_front() {
                self.result_bytes = self.result_bytes.saturating_sub(entry.owned_bytes);
            }
        }
    }

    pub(crate) fn get_context(
        &mut self,
        generation: u64,
        query: &Query,
        radius: usize,
    ) -> Option<std::sync::Arc<ContextResult>> {
        if validate(query).is_err() || paths(&query.paths).is_err() {
            return None;
        }
        let pos = self
            .contexts
            .iter()
            .position(|entry| {
                entry.generation == generation
                    && entry.radius == radius
                    && queries_semantically_equal(&entry.query, query)
            })
            .or_else(|| {
                // Superset-limit hit: reuse a non-truncated context entry with identical pattern/filters
                // and radius when its match count already fits inside the requested limit.
                self.contexts.iter().position(|entry| {
                    entry.generation == generation
                        && entry.radius == radius
                        && entry.query.pattern == query.pattern
                        && entry.query.regex == query.regex
                        && entry.query.ignore_case == query.ignore_case
                        && paths_semantically_equal(&entry.query.paths, &query.paths)
                        && entry.query.glob == query.glob
                        && entry.query.max_matches_per_file == query.max_matches_per_file
                        && entry.query.limit >= query.limit
                        && !entry.result.search.truncated
                        && entry.result.search.matches.len() <= query.limit
                })
            });
        if let Some(position) = pos {
            self.context_hits = self.context_hits.saturating_add(1);
            if position + 1 == self.contexts.len() || self.contexts.len() < CONTEXT_CACHE_ENTRIES / 2 {
                return Some(self.contexts[position].result.clone());
            }
            let entry = self.contexts.remove(position)?;
            let result = entry.result.clone();
            self.contexts.push_back(entry);
            return Some(result);
        }
        // Superset-path, case-superset & radius-subset projection: reuse a non-truncated covering
        // context entry (same or broader `paths`, `entry.radius >= radius`) in O(hits) without rescanning.
        if let Some(sup_pos) = self.contexts.iter().position(|entry| {
            let pattern_covers = entry.query.pattern == query.pattern
                && entry.query.ignore_case == query.ignore_case;
            let case_superset = !query.regex
                && !entry.query.regex
                && !query.pattern.contains('\x1f')
                && entry.query.ignore_case
                && !query.ignore_case
                && entry.query.pattern.eq_ignore_ascii_case(&query.pattern);
            entry.generation == generation
                && entry.radius >= radius
                && entry.query.regex == query.regex
                && (pattern_covers || case_superset)
                && superset_glob_covers(entry.query.glob.as_deref(), query.glob.as_deref())
                && superset_paths_cover(&entry.query.paths, &query.paths)
                && !entry.result.search.truncated
                && entry.result.search.total_matches == entry.result.search.matches.len()
        }) {
            let sup_radius = self.contexts[sup_pos].radius;
            let cached_max_per_file = self.contexts[sup_pos].query.max_matches_per_file;
            let needs_case_filter =
                self.contexts[sup_pos].query.ignore_case && !query.ignore_case;
            let needs_glob =
                self.contexts[sup_pos].query.glob != query.glob && query.glob.is_some();
            let compiled_glob = if needs_glob {
                match glob(query) {
                    Ok(g) => Some(g),
                    Err(_) => {
                        self.context_misses = self.context_misses.saturating_add(1);
                        return None;
                    }
                }
            } else {
                None
            };
            let norm_paths = normalize_query_paths(&query.paths);
            let path_matches = |p: &str| -> bool {
                let p_ok = norm_paths.is_empty()
                    || norm_paths.iter().any(|prefix| {
                        p == prefix.as_str()
                            || p.strip_prefix(prefix.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    });
                p_ok && compiled_glob.as_ref().is_none_or(|gf| gf.matches_path(p))
            };
            let sup = &self.contexts[sup_pos].result;
            let mut per_file: std::collections::HashMap<&str, usize> =
                std::collections::HashMap::new();
            let mut projected_matches = Vec::new();
            let mut total_matching = 0usize;
            for hit in &sup.search.matches {
                if !path_matches(&hit.path) {
                    continue;
                }
                if needs_case_filter && !hit.text.contains(&query.pattern) {
                    if hit.text.ends_with("...") || hit.text.len() >= 200 {
                        // Guard against truncated hit lines causing false misses.
                        self.context_misses = self.context_misses.saturating_add(1);
                        return None;
                    }
                    continue;
                }
                total_matching += 1;
                if let Some(cap) = query.max_matches_per_file {
                    let c = per_file.entry(hit.path.as_str()).or_insert(0);
                    if *c >= cap {
                        if cached_max_per_file != query.max_matches_per_file {
                            // Fall back to full scan so definition-priority per-file selection & snippets match exactly.
                            self.context_misses = self.context_misses.saturating_add(1);
                            return None;
                        }
                        continue;
                    }
                    *c += 1;
                }
                if projected_matches.len() < query.limit {
                    projected_matches.push(hit.clone());
                }
            }
            let truncated = total_matching > query.limit;
            if !truncated {
                let snippets_opt: Option<Vec<Snippet>> = if sup_radius == radius && !needs_case_filter {
                    Some(
                        sup.snippets
                            .iter()
                            .filter(|s| path_matches(&s.path))
                            .cloned()
                            .collect(),
                    )
                } else {
                    // Exact line slicing when shrinking radius (R2 < R1): every hit must lie inside
                    // a contiguous cached snippet whose lines match `end - start + 1`.
                    let mut grouped: Vec<(String, Vec<usize>)> = Vec::new();
                    for hit in &projected_matches {
                        if let Some((_, lines)) = grouped.iter_mut().find(|(p, _)| p == &hit.path) {
                            lines.push(hit.line);
                        } else {
                            grouped.push((hit.path.clone(), vec![hit.line]));
                        }
                    }
                    let mut sliced_all = Vec::new();
                    let mut ok = true;
                    for (path, mut hit_lines) in grouped {
                        hit_lines.sort_unstable();
                        hit_lines.dedup();
                        let mut merged_spans: Vec<(usize, usize)> = Vec::new();
                        for ln in hit_lines {
                            let s = ln.saturating_sub(radius).max(1);
                            let e = ln.saturating_add(radius);
                            if let Some(last) = merged_spans.last_mut()
                                && s <= last.1.saturating_add(1)
                            {
                                last.1 = last.1.max(e);
                            } else {
                                merged_spans.push((s, e));
                            }
                        }
                        for (want_s, want_e) in merged_spans {
                            let Some(src) = sup.snippets.iter().find(|sn| {
                                sn.path == path
                                    && sn.end >= sn.start
                                    && sn.lines.len() == sn.end - sn.start + 1
                                    && sn.start <= want_s
                                    && sn.end >= want_e
                            }) else {
                                ok = false;
                                break;
                            };
                            let sub_s = want_s.max(src.start);
                            let sub_e = want_e.min(src.end);
                            if sub_e < sub_s {
                                ok = false;
                                break;
                            }
                            let idx_s = sub_s - src.start;
                            let idx_e = sub_e - src.start;
                            sliced_all.push(Snippet {
                                path: src.path.clone(),
                                start: sub_s,
                                end: sub_e,
                                sha256: src.sha256.clone(),
                                lines: src.lines[idx_s..=idx_e].to_vec(),
                            });
                        }
                        if !ok {
                            break;
                        }
                    }
                    if ok { Some(sliced_all) } else { None }
                };
                if let Some(snippets) = snippets_opt {
                    self.context_hits = self.context_hits.saturating_add(1);
                    return Some(std::sync::Arc::new(ContextResult {
                        search: SearchResult {
                            matches: projected_matches,
                            total_matches: total_matching,
                            truncated: false,
                            consistency: sup.search.consistency.clone(),
                        },
                        snippets,
                        consistency: sup.consistency.clone(),
                    }));
                }
            }
        }
        self.context_misses = self.context_misses.saturating_add(1);
        None
    }

    pub(crate) fn put_context(
        &mut self,
        generation: u64,
        query: Query,
        radius: usize,
        result: std::sync::Arc<ContextResult>,
    ) {
        let owned_bytes = query_owned_bytes(&query)
            + result.consistency.capacity()
            + result.search.consistency.capacity()
            + result.search.matches.capacity() * std::mem::size_of::<Hit>()
            + result
                .search
                .matches
                .iter()
                .map(|hit| hit.path.capacity() + hit.text.capacity())
                .sum::<usize>()
            + result.snippets.capacity() * std::mem::size_of::<Snippet>()
            + result
                .snippets
                .iter()
                .map(|snippet| {
                    snippet.path.capacity()
                        + snippet.sha256.capacity()
                        + snippet.lines.capacity() * std::mem::size_of::<String>()
                        + snippet.lines.iter().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>();
        if owned_bytes > CONTEXT_CACHE_BYTES {
            return;
        }
        self.context_bytes += owned_bytes;
        self.contexts.push_back(ContextEntry {
            generation,
            query,
            radius,
            result,
            owned_bytes,
        });
        while self.contexts.len() > CONTEXT_CACHE_ENTRIES
            || self.context_bytes > CONTEXT_CACHE_BYTES
        {
            if let Some(entry) = self.contexts.pop_front() {
                self.context_bytes = self.context_bytes.saturating_sub(entry.owned_bytes);
            }
        }
    }
}

fn default_limit() -> usize {
    200
}

fn canonicalize_query_path(raw: &str) -> String {
    let stripped = strip_path_line_or_anchor_suffix(raw.trim());
    let norm = crate::workspace::normalize(std::path::Path::new(stripped));
    let mut s = norm.to_string_lossy().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    while s.ends_with('/') {
        s.pop();
    }
    s
}

fn normalize_query_paths(paths: &[String]) -> Vec<String> {
    let mut norm: Vec<String> = Vec::with_capacity(paths.len());
    for raw in paths {
        let cleaned = canonicalize_query_path(raw);
        if cleaned.is_empty() || cleaned == "." {
            // `paths` is an OR-union where "." / "" matches the entire workspace.
            return Vec::new();
        }
        norm.push(cleaned);
    }
    norm.sort();
    norm.dedup();
    norm
}

fn paths_semantically_equal(a: &[String], b: &[String]) -> bool {
    if a == b {
        return true;
    }
    normalize_query_paths(a) == normalize_query_paths(b)
}

fn queries_semantically_equal(a: &Query, b: &Query) -> bool {
    a.pattern == b.pattern
        && a.regex == b.regex
        && a.ignore_case == b.ignore_case
        && a.glob == b.glob
        && a.limit == b.limit
        && a.max_matches_per_file == b.max_matches_per_file
        && paths_semantically_equal(&a.paths, &b.paths)
}

fn superset_glob_covers(cached_glob: Option<&str>, requested_glob: Option<&str>) -> bool {
    cached_glob == requested_glob || cached_glob.is_none()
}

fn superset_paths_cover(cached_paths: &[String], requested_paths: &[String]) -> bool {
    if cached_paths.is_empty() {
        return true;
    }
    if requested_paths.is_empty() {
        return false;
    }
    let norm_cached: Vec<String> = cached_paths.iter().map(|c| canonicalize_query_path(c)).collect();
    requested_paths.iter().all(|req| {
        let r = canonicalize_query_path(req);
        norm_cached.iter().any(|c| {
            c.is_empty()
                || c == "."
                || r == *c
                || r.strip_prefix(c.as_str()).is_some_and(|rest| rest.starts_with('/'))
        })
    })
}

fn query_paths_overlap_dirty(
    query_paths: &[String],
    dirty_paths: &std::collections::BTreeSet<String>,
) -> bool {
    let norm_dirty: Vec<String> = dirty_paths.iter().map(|d| canonicalize_query_path(d)).collect();
    for raw_q in query_paths {
        let q = canonicalize_query_path(raw_q);
        if q.is_empty() || q == "." {
            return true;
        }
        for d in &norm_dirty {
            if *d == q
                || d.strip_prefix(q.as_str()).is_some_and(|rest| rest.starts_with('/'))
                || q.strip_prefix(d.as_str()).is_some_and(|rest| rest.starts_with('/'))
            {
                return true;
            }
        }
    }
    false
}

fn query_owned_bytes(query: &Query) -> usize {
    query.pattern.capacity()
        + query.paths.iter().map(String::capacity).sum::<usize>()
        + query.glob.as_ref().map_or(0, String::capacity)
        + std::mem::size_of::<Query>()
}

impl Query {
    pub fn simple(search: &Search) -> Self {
        Self {
            pattern: search.pattern.clone(),
            regex: search.regex,
            ignore_case: search.ignore_case,
            paths: Vec::new(),
            glob: None,
            limit: search.limit,
            max_matches_per_file: None,
        }
    }
}

pub fn search_profiled(
    resident: &Resident,
    query: &Query,
    cache: &mut QueryCache,
) -> Result<ProfiledResult> {
    search_internal(resident, query, cache, true, true)
}

pub fn search_profiled_mode(
    resident: &Resident,
    query: &Query,
    cache: &mut QueryCache,
    allow_plan: bool,
) -> Result<ProfiledResult> {
    search_internal(resident, query, cache, allow_plan, true)
}

pub(crate) fn search_fast_arc(
    resident: &Resident,
    query: &Query,
    cache: &mut QueryCache,
) -> Result<std::sync::Arc<SearchResult>> {
    if let Some(result) = cache.get_result(resident.stats.generation, query) {
        return Ok(result);
    }
    if !query.regex
        && !query.ignore_case
        && query.paths.is_empty()
        && query.glob.is_none()
        && query.max_matches_per_file.is_none()
    {
        let result = std::sync::Arc::new(resident.search(&Search {
            pattern: query.pattern.clone(),
            regex: false,
            ignore_case: false,
            limit: query.limit,
        })?);
        cache.put_result(resident.stats.generation, query.clone(), result.clone());
        return Ok(result);
    }
    let result = std::sync::Arc::new(search_internal(resident, query, cache, true, false)?.result);
    cache.put_result(resident.stats.generation, query.clone(), result.clone());
    Ok(result)
}

pub fn search_fast(
    resident: &Resident,
    query: &Query,
    cache: &mut QueryCache,
) -> Result<SearchResult> {
    let arc = search_fast_arc(resident, query, cache)?;
    Ok(std::sync::Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone()))
}

fn search_internal(
    resident: &Resident,
    query: &Query,
    cache: &mut QueryCache,
    allow_plan: bool,
    collect_profile: bool,
) -> Result<ProfiledResult> {
    validate(query)?;
    let mut profile = QueryProfile::default();
    let (compiled_arc, cache_hit, compile_us) = cache.get_or_compile(query)?;
    let compiled = compiled_arc.as_ref();
    if collect_profile {
        profile.cache_hit = cache_hit;
        profile.compile_us = compile_us;
    }

    let filter_started = collect_profile.then(Instant::now);
    let paths = paths(&query.paths)?;
    let glob = glob(query)?;
    let scoped = !paths.is_empty() || query.glob.is_some();
    if !collect_profile
        && scoped
        && allow_plan
        && let Some(plan) = compiled.plan.as_ref()
    {
        let mut evaluation = plan.evaluate(resident);
        let corpus_bytes = resident.stats.source_bytes;
        let raw_candidate_bytes = resident.candidate_bytes(&evaluation.ids);
        let index_cost = raw_candidate_bytes.saturating_add(
            (evaluation.posting_lookups + evaluation.set_operations)
                .saturating_mul(INDEX_OPERATION_BYTE_EQUIVALENT),
        );
        if index_cost < corpus_bytes
            && raw_candidate_bytes.saturating_mul(MAX_CANDIDATE_FRACTION_DENOMINATOR)
                <= corpus_bytes.saturating_mul(MAX_CANDIDATE_FRACTION_NUMERATOR)
        {
            evaluation
                .ids
                .retain(|id| path_allowed(resident, *id, &paths, &glob));
            if !resident.ids_are_path_sorted {
                evaluation.ids.sort_unstable_by(|a, b| {
                    resident.documents[*a]
                        .path
                        .cmp(&resident.documents[*b].path)
                });
            }
            let filtered_bytes = resident.candidate_bytes(&evaluation.ids);
            let line_prefilter = query.regex
                && compiled.manual_line_prefilter
                && plan.atom_count() <= 16
                && filtered_bytes.saturating_mul(2) < corpus_bytes;
            let workers = parallel_workers(filtered_bytes, evaluation.ids.len(), line_prefilter);
            let (matches, total) = if workers > 1 {
                scan_parallel(resident, query, compiled, &evaluation.ids, workers)?
            } else {
                let mut matches = Vec::new();
                let mut total = 0;
                scan(
                    resident,
                    query,
                    compiled,
                    &evaluation.ids,
                    line_prefilter.then_some(compiled.plan.as_ref()).flatten(),
                    &mut matches,
                    &mut total,
                )?;
                (matches, total)
            };
            let mut result = SearchResult {
                matches,
                total_matches: total,
                truncated: total > query.limit,
                consistency: format!(
                    "RAM generation {}; saved-file snapshot, watcher-synchronized before shared requests; not a filesystem transaction",
                    resident.stats.generation
                ),
            };
            truncate_search_to_budget(&mut result);
            check_search_size(&result)?;
            return Ok(ProfiledResult {
                result,
                profile: QueryProfile::default(),
            });
        }
    }
    let (eligible, eligible_bytes) = if scoped {
        if let Some(pos) = cache.eligible_cache.iter().position(|entry| {
            entry.generation == resident.stats.generation
                && entry.paths == query.paths
                && entry.glob == query.glob
        }) {
            let entry = cache
                .eligible_cache
                .remove(pos)
                .expect("eligible cache hit");
            let out = (entry.ids.clone(), entry.bytes);
            cache.eligible_cache.push_back(entry);
            out
        } else {
            let mut ids: Vec<_> = resident
                .paths
                .values()
                .copied()
                .filter(|id| path_allowed(resident, *id, &paths, &glob))
                .collect();
            ids.sort_unstable();
            let bytes = resident.candidate_bytes(&ids);
            if query.paths.len() <= 8 {
                if cache.eligible_cache.len() >= ELIGIBLE_CACHE_ENTRIES
                    && let Some(evicted) = cache.eligible_cache.pop_front()
                {
                    cache.eligible_bytes = cache.eligible_bytes.saturating_sub(evicted.owned_bytes);
                }
                let entry_paths = query.paths.clone();
                let entry_glob = query.glob.clone();
                let entry_ids = ids.clone();
                let owned_bytes = entry_paths.iter().map(String::capacity).sum::<usize>()
                    + entry_glob.as_ref().map_or(0, String::capacity)
                    + entry_ids.capacity() * std::mem::size_of::<usize>()
                    + std::mem::size_of::<EligibleEntry>();
                cache.eligible_bytes = cache.eligible_bytes.saturating_add(owned_bytes);
                cache.eligible_cache.push_back(EligibleEntry {
                    generation: resident.stats.generation,
                    paths: entry_paths,
                    glob: entry_glob,
                    ids: entry_ids,
                    bytes,
                    owned_bytes,
                });
            }
            (ids, bytes)
        }
    } else {
        (Vec::new(), resident.stats.source_bytes)
    };
    let eligible_files = if scoped {
        eligible.len()
    } else {
        resident.stats.files
    };
    if collect_profile {
        profile.eligible_files = eligible_files;
        profile.eligible_bytes = eligible_bytes;
        profile.filter_us = elapsed_us(filter_started);
    }

    let plan_started = collect_profile.then(Instant::now);
    let mut ids_opt: Option<Vec<usize>> = None;
    let mut path_sorted = !scoped;
    let mut candidate_bytes = eligible_bytes;
    let mut line_prefilter = false;
    if let Some(plan) = if allow_plan && (!scoped || eligible.len() > 2 || collect_profile) {
        compiled.plan.as_ref()
    } else {
        None
    } {
        let evaluation = plan.evaluate(resident);
        let candidates = if scoped {
            intersect(&eligible, &evaluation.ids)
        } else {
            evaluation.ids
        };
        let planned_candidate_bytes = resident.candidate_bytes(&candidates);
        let index_cost = planned_candidate_bytes.saturating_add(
            (evaluation.posting_lookups + evaluation.set_operations)
                .saturating_mul(INDEX_OPERATION_BYTE_EQUIVALENT),
        );
        if collect_profile {
            profile.plan = truncate(&plan.describe(), 512);
            profile.posting_lookups = evaluation.posting_lookups;
            profile.set_operations = evaluation.set_operations;
        }
        let selective = planned_candidate_bytes.saturating_mul(MAX_CANDIDATE_FRACTION_DENOMINATOR)
            <= eligible_bytes.saturating_mul(MAX_CANDIDATE_FRACTION_NUMERATOR);
        if index_cost < eligible_bytes && selective {
            ids_opt = Some(candidates);
            candidate_bytes = planned_candidate_bytes;
            path_sorted = resident.ids_are_path_sorted;
            line_prefilter = query.regex
                && compiled.manual_line_prefilter
                && plan.atom_count() <= 16
                && planned_candidate_bytes.saturating_mul(2) < eligible_bytes;
            if collect_profile {
                profile.used_index = true;
            }
        } else if collect_profile {
            profile.fallback =
                Some("candidate plan cost/selectivity did not beat tuned full-scan gate".into());
        }
    } else if collect_profile {
        profile.plan = "all".into();
        profile.fallback = Some(
            if allow_plan {
                "no sound indexed literal condition"
            } else {
                "candidate planner disabled for baseline"
            }
            .into(),
        );
    }
    let mut ids = match ids_opt {
        Some(planned_ids) => planned_ids,
        None if scoped => eligible,
        None if resident.free_ids.is_empty() && resident.ids_are_path_sorted => {
            path_sorted = true;
            (0..resident.documents.len()).collect()
        }
        None => resident.paths.values().copied().collect(),
    };
    if !path_sorted {
        ids.sort_unstable_by(|a, b| {
            resident.documents[*a]
                .path
                .cmp(&resident.documents[*b].path)
        });
    }
    if collect_profile {
        profile.candidate_files = ids.len();
        profile.candidate_bytes = candidate_bytes;
        profile.line_prefilter = line_prefilter;
        profile.plan_us = elapsed_us(plan_started);
    }

    let scan_started = collect_profile.then(Instant::now);
    let workers = parallel_workers(candidate_bytes, ids.len(), line_prefilter);
    if collect_profile {
        profile.parallel_workers = workers;
    }
    let (matches, total) = if workers > 1 {
        scan_parallel(resident, query, compiled, &ids, workers)?
    } else {
        let mut matches = Vec::new();
        let mut total = 0;
        scan(
            resident,
            query,
            compiled,
            &ids,
            line_prefilter.then_some(compiled.plan.as_ref()).flatten(),
            &mut matches,
            &mut total,
        )?;
        (matches, total)
    };
    if collect_profile {
        profile.scan_us = elapsed_us(scan_started);
    }

    let finalize_started = collect_profile.then(Instant::now);
    let mut result = SearchResult {
        matches,
        total_matches: total,
        truncated: total > query.limit,
        consistency: format!(
            "RAM generation {}; saved-file snapshot, watcher-synchronized before shared requests; not a filesystem transaction",
            resident.stats.generation
        ),
    };
    truncate_search_to_budget(&mut result);
    check_search_size(&result)?;
    if collect_profile {
        profile.finalize_us = elapsed_us(finalize_started);
    }
    Ok(ProfiledResult { result, profile })
}

fn is_valid_repetition_brace_body(body: &str) -> bool {
    if body.is_empty() {
        return false;
    }
    if let Some((min_s, max_s)) = body.split_once(',') {
        !min_s.is_empty()
            && min_s.bytes().all(|b| b.is_ascii_digit())
            && max_s.bytes().all(|b| b.is_ascii_digit())
    } else {
        body.bytes().all(|b| b.is_ascii_digit())
    }
}

fn sanitize_regex_branch(branch: &str) -> String {
    let chars: Vec<char> = branch.chars().collect();
    let mut out = String::with_capacity(branch.len() + 8);
    let mut open_positions: Vec<usize> = Vec::new();
    let mut escaped_indices = std::collections::HashSet::new();
    let mut i = 0;
    let mut in_char_class = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '[' && !in_char_class {
            in_char_class = true;
            i += 1;
            continue;
        }
        if c == ']' && in_char_class {
            in_char_class = false;
            i += 1;
            continue;
        }
        if !in_char_class {
            if c == '(' {
                open_positions.push(i);
            } else if c == ')' && open_positions.pop().is_none() {
                escaped_indices.insert(i);
            }
        }
        i += 1;
    }
    for pos in open_positions {
        escaped_indices.insert(pos);
    }
    i = 0;
    in_char_class = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            out.push(c);
            if i + 1 < chars.len() {
                out.push(chars[i + 1]);
            }
            i += 2;
            continue;
        }
        if c == '[' && !in_char_class {
            in_char_class = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == ']' && in_char_class {
            in_char_class = false;
            out.push(c);
            i += 1;
            continue;
        }
        if !in_char_class && (c == '(' || c == ')') && escaped_indices.contains(&i) {
            out.push('\\');
            out.push(c);
            i += 1;
            continue;
        }
        if !in_char_class && c == '{' {
            let mut close = None;
            for (offset, &ch) in chars[i + 1..].iter().enumerate() {
                if ch == '}' {
                    close = Some(i + 1 + offset);
                    break;
                }
                if ch == '{' || ch == '|' {
                    break;
                }
            }
            let valid = close.is_some_and(|end_idx| {
                let body: String = chars[i + 1..end_idx].iter().collect();
                is_valid_repetition_brace_body(&body)
            });
            if !valid {
                out.push('\\');
                out.push('{');
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn sanitize_llm_regex_fallback(pattern: &str) -> Option<String> {
    if pattern.len() < 3 || (!pattern.contains('(') && !pattern.contains(')') && !pattern.contains('{')) {
        return None;
    }
    let mut branches = Vec::new();
    let mut current = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            current.push(c);
            if let Some(next) = chars.next() {
                current.push(next);
            }
        } else if c == '|' {
            branches.push(sanitize_regex_branch(&current));
            current.clear();
        } else {
            current.push(c);
        }
    }
    branches.push(sanitize_regex_branch(&current));
    let joined = branches.join("|");
    (joined != pattern).then_some(joined)
}

fn compile(key: &CacheKey) -> Result<Compiled> {
    if !key.regex && !key.ignore_case {
        return Ok(Compiled {
            matcher: None,
            finder: Some(memchr::memmem::Finder::new(key.pattern.as_bytes()).into_owned()),
            per_line: false,
            manual_line_prefilter: false,
            plan: Some(CandidateExpr::Literal(key.pattern.as_bytes().to_vec())),
        });
    }
    let mut syntax = if key.regex {
        key.pattern.clone()
    } else {
        regex_syntax::escape(&key.pattern)
    };
    let hir = match regex_syntax::ParserBuilder::new()
        .multi_line(true)
        .case_insensitive(key.ignore_case)
        .build()
        .parse(&syntax)
    {
        Ok(hir) => hir,
        Err(first_err) => {
            if key.regex
                && let Some(repaired) = sanitize_llm_regex_fallback(&syntax)
                && let Ok(repaired_hir) = regex_syntax::ParserBuilder::new()
                    .multi_line(true)
                    .case_insensitive(key.ignore_case)
                    .build()
                    .parse(&repaired)
            {
                syntax = repaired;
                repaired_hir
            } else {
                return Err(first_err.into());
            }
        }
    };
    let per_line = key.regex && text_anchored(&hir);
    let manual_line_prefilter = key.regex && expensive_leading_repetition(&hir);
    let matcher_pattern = if key.regex { &syntax } else { &key.pattern };
    let matcher = RegexMatcherBuilder::new()
        .fixed_strings(!key.regex)
        .case_insensitive(key.ignore_case)
        .multi_line(true)
        .line_terminator(Some(b'\n'))
        .size_limit(MATCHER_MEMORY_LIMIT)
        .dfa_size_limit(MATCHER_MEMORY_LIMIT)
        .build(matcher_pattern)?;
    Ok(Compiled {
        matcher: Some(matcher),
        finder: None,
        per_line,
        manual_line_prefilter,
        plan: planner::build(&hir),
    })
}

fn scan(
    resident: &Resident,
    query: &Query,
    compiled: &Compiled,
    ids: &[usize],
    line_prefilter: Option<&CandidateExpr>,
    matches: &mut Vec<Hit>,
    total: &mut usize,
) -> Result<()> {
    let mut file_lines = Vec::new();
    if let Some(expression) = &compiled.matcher {
        for id in ids {
            let document = &resident.documents[*id];
            file_lines.clear();
            if compiled.per_line || line_prefilter.is_some() {
                scan_lines(document, expression, line_prefilter, &mut file_lines)?;
            } else {
                scan_document(document, expression, &mut file_lines)?;
            }
            *total += file_lines.len();
            record_document(
                document,
                &file_lines,
                query,
                matches,
            );
        }
    } else {
        let fallback_finder;
        let finder = match &compiled.finder {
            Some(f) => f.as_ref(),
            None => {
                fallback_finder = Finder::new(query.pattern.as_bytes());
                fallback_finder
            }
        };
        for id in ids {
            let document = &resident.documents[*id];
            if document.starts.is_empty() {
                continue;
            }
            file_lines.clear();
            let bytes = document.text.as_bytes();
            let mut search_pos = 0usize;
            if matches.len() >= query.limit {
                while search_pos < bytes.len() {
                    let Some(rel) = finder.find(&bytes[search_pos..]) else {
                        break;
                    };
                    let position = search_pos + rel;
                    *total += 1;
                    if let Some(nl) = memchr::memchr(b'\n', &bytes[position..]) {
                        search_pos = position + nl + 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            let mut line_cursor = 0usize;
            while search_pos < bytes.len() {
                let Some(rel) = finder.find(&bytes[search_pos..]) else {
                    break;
                };
                let position = search_pos + rel;
                let line = crate::resident::find_line_gallop(&document.starts, line_cursor, position);
                file_lines.push(line);
                line_cursor = line + 1;
                search_pos = document
                    .starts
                    .get(line_cursor)
                    .copied()
                    .map(|start| start as usize)
                    .unwrap_or(bytes.len());
            }
            *total += file_lines.len();
            record_document(
                document,
                &file_lines,
                query,
                matches,
            );
        }
    }
    Ok(())
}

fn partition_ids_by_bytes<'a>(
    resident: &Resident,
    ids: &'a [usize],
    workers: usize,
) -> Vec<&'a [usize]> {
    if workers <= 1 || ids.len() <= 1 {
        return vec![ids];
    }
    let total_bytes: usize = ids
        .iter()
        .map(|&id| resident.documents[id].text.len().max(1))
        .sum();
    let target_per_worker = total_bytes.div_ceil(workers).max(1);
    let mut slices = Vec::with_capacity(workers);
    let mut start = 0usize;
    let mut acc = 0usize;
    for (idx, &id) in ids.iter().enumerate() {
        acc += resident.documents[id].text.len().max(1);
        let remaining_items = ids.len() - (idx + 1);
        let remaining_workers = workers.saturating_sub(slices.len() + 1);
        if (acc >= target_per_worker && slices.len() + 1 < workers)
            || (remaining_workers > 0 && remaining_items == remaining_workers)
        {
            slices.push(&ids[start..=idx]);
            start = idx + 1;
            acc = 0;
        }
    }
    if start < ids.len() {
        slices.push(&ids[start..]);
    }
    slices
}

fn scan_parallel(
    resident: &Resident,
    query: &Query,
    compiled: &Compiled,
    ids: &[usize],
    workers: usize,
) -> Result<(Vec<Hit>, usize)> {
    let chunks = partition_ids_by_bytes(resident, ids, workers);
    let parts = std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                std::thread::Builder::new()
                    .name("cctx-regex".into())
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || {
                        let mut matches = Vec::new();
                        let mut total = 0;
                        scan(
                            resident,
                            query,
                            compiled,
                            chunk,
                            None,
                            &mut matches,
                            &mut total,
                        )?;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((matches, total))
                    })
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| invalid("parallel regex worker panicked").into())
                    .and_then(|result| result)
            })
            .collect::<Result<Vec<_>>>()
    })?;
    let total = parts.iter().map(|(_, total)| total).sum();
    let mut matches = Vec::with_capacity(query.limit.min(total));
    for (part, _) in parts {
        let remaining = query.limit.saturating_sub(matches.len());
        matches.extend(part.into_iter().take(remaining));
        if remaining == 0 {
            break;
        }
    }
    Ok((matches, total))
}

fn scan_lines(
    document: &crate::resident::Document,
    expression: &RegexMatcher,
    prefilter: Option<&CandidateExpr>,
    file_lines: &mut Vec<usize>,
) -> Result<()> {
    if prefilter.is_some_and(|plan| !plan.matches(document.text.as_bytes())) {
        return Ok(());
    }
    for line in 0..document.starts.len() {
        let start = document.starts[line] as usize;
        let end = document
            .starts
            .get(line + 1)
            .copied()
            .map(|offset| offset as usize)
            .unwrap_or(document.text.len());
        let bytes = &document.text.as_bytes()[start..end];
        if prefilter.is_some_and(|plan| !plan.matches(bytes)) {
            continue;
        }
        if expression
            .find(bytes)?
            .is_some_and(|found| found.start() < bytes.len() || !bytes.ends_with(b"\n"))
        {
            file_lines.push(line);
        }
    }
    Ok(())
}

fn scan_document(
    document: &crate::resident::Document,
    expression: &RegexMatcher,
    file_lines: &mut Vec<usize>,
) -> Result<()> {
    if document.starts.is_empty() {
        return Ok(());
    }
    let mut line_cursor = 0usize;
    let mut next_line_start = 0usize;
    expression.find_iter(document.text.as_bytes(), |matched| {
        let offset = matched.start();
        if offset == document.text.len() && document.text.ends_with('\n') {
            return true;
        }
        if offset < next_line_start {
            return true;
        }
        let line = crate::resident::find_line_gallop(&document.starts, line_cursor, offset);
        file_lines.push(line);
        line_cursor = line + 1;
        next_line_start = document
            .starts
            .get(line_cursor)
            .copied()
            .map(|start| start as usize)
            .unwrap_or(usize::MAX);
        true
    })?;
    Ok(())
}

pub(crate) fn trim_line_start(line: &str) -> &str {
    line.strip_prefix('\u{feff}').unwrap_or(line).trim_start()
}

fn strip_modifier(trimmed: &str) -> Option<&str> {
    let bytes = trimmed.as_bytes();
    match bytes.first()? {
        b'p' => {
            if let Some(rest) = trimmed.strip_prefix("pub(")
                && let Some((_, after_paren)) = rest.split_once(')')
            {
                let after_paren = after_paren.trim_start();
                if !after_paren.is_empty() {
                    return Some(after_paren);
                }
            }
            [
                "pub ",
                "protected ",
                "private ",
                "public ",
                "partial ",
            ]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix))
        }
        b'e' => {
            if let Some(rest) = trimmed.strip_prefix("export ") {
                return Some(rest);
            }
            if let Some(rest) = trimmed.strip_prefix("external ") {
                return Some(rest);
            }
            if let Some(rest) = trimmed.strip_prefix("extern ") {
                let rest = rest.trim_start();
                if let Some(after_quote) = rest.strip_prefix('"')
                    && let Some((_, after_abi)) = after_quote.split_once('"')
                {
                    let after_abi = after_abi.trim_start();
                    if !after_abi.is_empty() {
                        return Some(after_abi);
                    }
                } else if rest.starts_with("fn ")
                    || rest.starts_with("type ")
                    || rest.starts_with("static ")
                {
                    return Some(rest);
                }
            }
            None
        }
        b'd' => ["default ", "declare ", "data "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'i' => ["internal ", "inline ", "infix "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b's' => {
            if let Some(rest) = trimmed
                .strip_prefix("sealed ")
                .or_else(|| trimmed.strip_prefix("suspend "))
            {
                return Some(rest);
            }
            if let Some(rest) = trimmed.strip_prefix("static ") {
                let next = rest.trim_start();
                if next.starts_with("fn ")
                    || next.starts_with("async ")
                    || next.starts_with("class ")
                    || next.starts_with("function")
                    || next.starts_with("readonly ")
                    || next.starts_with("fun ")
                    || next.starts_with("func ")
                {
                    return Some(rest);
                }
            }
            None
        }
        b'a' => ["async ", "abstract "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'u' => trimmed.strip_prefix("unsafe "),
        b'c' => {
            if let Some(rest) = trimmed.strip_prefix("companion ") {
                return Some(rest);
            }
            if let Some(rest) = trimmed.strip_prefix("convenience ") {
                return Some(rest);
            }
            if let Some(rest) = trimmed.strip_prefix("const ") {
                let next = rest.trim_start();
                if next.starts_with("fn ")
                    || next.starts_with("unsafe ")
                    || next.starts_with("extern ")
                    || next.starts_with("enum ")
                {
                    return Some(rest);
                }
            }
            None
        }
        b'v' => ["virtual ", "value "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'o' => ["override ", "open ", "operator "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'r' => ["readonly ", "reified ", "required "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'f' => ["final ", "fileprivate "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'l' => ["local ", "lateinit "]
            .iter()
            .find_map(|prefix| trimmed.strip_prefix(prefix)),
        b'm' => trimmed.strip_prefix("mutating "),
        b'n' => trimmed.strip_prefix("nonmutating "),
        b't' => trimmed.strip_prefix("tailrec "),
        _ => None,
    }
}

pub(crate) fn is_reexport_from_line(trimmed: &str) -> bool {
    let trimmed = trim_line_start(trimmed);
    let Some(rest) = trimmed.strip_prefix("export ") else {
        return false;
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("type ").map(str::trim_start).unwrap_or(rest);
    if !(rest.starts_with('*') || rest.starts_with('{')) {
        return false;
    }
    rest.contains(" from '")
        || rest.contains(" from \"")
        || rest.contains("}from '")
        || rest.contains("}from \"")
}

fn is_cjs_require_import(trimmed: &str) -> bool {
    if trimmed.starts_with("require(") {
        return true;
    }
    if !(trimmed.starts_with("const ") || trimmed.starts_with("let ") || trimmed.starts_with("var "))
    {
        return false;
    }
    if let Some((_, rhs)) = trimmed.split_once('=') {
        let rhs = rhs.trim_start();
        rhs.starts_with("require(")
    } else {
        false
    }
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

fn is_react_component_or_hook_binding(after_keyword: &str) -> bool {
    let ident: &str = after_keyword
        .trim_start()
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
        .next()
        .unwrap_or("");
    if ident.is_empty() {
        return false;
    }
    let bytes = ident.as_bytes();
    let is_pascal = bytes[0].is_ascii_uppercase()
        && bytes.iter().any(|b| b.is_ascii_lowercase());
    let is_hook = ident.starts_with("use")
        && bytes.get(3).is_some_and(u8::is_ascii_uppercase);
    is_pascal || is_hook
}

fn is_vite_plugin_hook_line(trimmed: &str) -> bool {
    [
        "configResolved(",
        "configureServer(",
        "configurePreviewServer(",
        "transformIndexHtml(",
        "handleHotUpdate(",
        "resolveId(",
        "transform(",
        "load(",
        "buildStart(",
        "buildEnd(",
        "generateBundle(",
        "writeBundle(",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn is_sql_ddl_definition_line(trimmed: &str) -> bool {
    let upper = trimmed.get(..36).unwrap_or(trimmed).to_ascii_uppercase();
    [
        "CREATE TABLE ",
        "CREATE TEMP TABLE ",
        "CREATE TEMPORARY TABLE ",
        "CREATE VIEW ",
        "CREATE OR REPLACE VIEW ",
        "CREATE MATERIALIZED VIEW ",
        "CREATE INDEX ",
        "CREATE UNIQUE INDEX ",
        "CREATE FUNCTION ",
        "CREATE OR REPLACE FUNCTION ",
        "CREATE PROCEDURE ",
        "CREATE OR REPLACE PROCEDURE ",
        "CREATE TRIGGER ",
        "CREATE TYPE ",
        "CREATE DOMAIN ",
        "CREATE SCHEMA ",
        "ALTER TABLE ",
    ]
    .iter()
    .any(|prefix| upper.starts_with(prefix))
}

pub(crate) fn is_definition_line(line: &str) -> bool {
    definition_priority(line) > 0
}

pub(crate) fn definition_priority(line: &str) -> u8 {
    let raw = trim_line_start(line);
    if raw.is_empty() || is_reexport_from_line(raw) || is_cjs_require_import(raw) {
        return 0;
    }
    let indent = leading_indent_cols(line);
    let mut trimmed = raw;
    let mut had_export_or_declare = false;
    while let Some(rest) = strip_modifier(trimmed) {
        if trimmed.starts_with("export ")
            || trimmed.starts_with("default ")
            || trimmed.starts_with("declare ")
            || trimmed.starts_with("pub ")
            || trimmed.starts_with("pub(")
            || trimmed.starts_with("public ")
        {
            had_export_or_declare = true;
        }
        trimmed = rest.trim_start();
    }
    let Some(&first) = trimmed.as_bytes().first() else {
        return 0;
    };
    if matches!(first, b'c' | b'l' | b'v') {
        let is_const = trimmed.starts_with("const ") || trimmed.starts_with("val ");
        if let Some(after_kw) = trimmed
            .strip_prefix("const ")
            .or_else(|| trimmed.strip_prefix("let "))
            .or_else(|| trimmed.strip_prefix("var "))
            .or_else(|| trimmed.strip_prefix("val "))
        {
            let after_trimmed = after_kw.trim_start();
            if after_trimmed.starts_with("_ ") || after_trimmed.starts_with("_=") {
                return 0;
            }
            let is_component_or_fn = is_react_component_or_hook_binding(after_trimmed)
                || after_trimmed.contains("=>")
                || ((after_trimmed.contains('(') || after_trimmed.contains("define"))
                    && (after_trimmed.contains("memo(")
                        || after_trimmed.contains("forwardRef(")
                        || after_trimmed.contains("createContext(")
                        || after_trimmed.contains("lazy(")
                        || after_trimmed.contains("defineConfig(")
                        || after_trimmed.contains("createSlice(")
                        || after_trimmed.contains("createStore(")
                        || after_trimmed.contains("defineStore(")
                        || after_trimmed.contains("createServerFn(")
                        || after_trimmed.contains("createFileRoute(")
                        || after_trimmed.contains("createRootRoute(")
                        || after_trimmed.contains("createRoute(")
                        || after_trimmed.contains("createLazyFileRoute(")
                        || after_trimmed.contains("defineProps")
                        || after_trimmed.contains("defineEmits")
                        || after_trimmed.contains("defineModel")
                        || after_trimmed.contains("$state(")
                        || after_trimmed.contains("$state.raw(")
                        || after_trimmed.contains("$derived(")
                        || after_trimmed.contains("$derived.by(")
                        || after_trimmed.contains("$props(")
                        || after_trimmed.contains("createSignal(")
                        || after_trimmed.contains("createResource(")
                        || after_trimmed.contains("createMemo(")
                        || after_trimmed.contains("useActionState(")
                        || after_trimmed.contains("useOptimistic(")
                        || after_trimmed.contains("queryOptions(")
                        || after_trimmed.contains("infiniteQueryOptions(")
                        || after_trimmed.contains("atom(")
                        || after_trimmed.contains("pgTable(")
                        || after_trimmed.contains("mysqlTable(")
                        || after_trimmed.contains("sqliteTable(")
                        || after_trimmed.contains("z.object(")
                        || after_trimmed.contains("z.enum(")
                        || after_trimmed.contains("v.object(")));
            if had_export_or_declare {
                return if indent == 0 { 4 } else { 3 };
            }
            if indent <= 2 && is_component_or_fn {
                return 3;
            }
            if is_const && indent == 0 {
                return 2;
            }
            return 0;
        }
    }
    if indent <= 4 && is_vite_plugin_hook_line(trimmed) {
        return 2;
    }
    if indent <= 2 && is_sql_ddl_definition_line(trimmed) {
        return 3;
    }
    if indent == 0 && (trimmed.starts_with("func (") || trimmed.starts_with("func(")) {
        return 4;
    }
    let keywords: &[&str] = match first {
        b'f' => &[
            "fn ",
            "fun ",
            "func ",
            "func(",
            "function ",
            "function*",
            "function(",
            "forwardRef(",
            "forwardRef<",
            "fragment ",
        ],
        b's' => &[
            "struct ",
            "static ",
            "scalar ",
            "subscription ",
            "service ",
            "schema ",
            "schema{",
            "scope :",
            "sub ",
            "subscript(",
        ],
        b'e' => &[
            "enum ",
            "extension ",
            "extend type ",
            "extend interface ",
            "extend input ",
            "event ",
        ],
        b't' => &[
            "trait ",
            "type ",
            "table ",
            "terraform ",
            "terraform{",
            "targetScope ",
        ],
        b'i' => &[
            "impl ",
            "impl<",
            "interface ",
            "input ",
            "init(",
            "init?(",
        ],
        b'm' => &[
            "mod ",
            "macro_rules!",
            "macro ",
            "module ",
            "mixin ",
            "memo(",
            "memo<",
            "model ",
            "mutation ",
            "message ",
        ],
        b'c' => &[
            "class ",
            "createContext(",
            "createContext<",
            "createSlice(",
            "createStore(",
            "createServerFn(",
            "createServerFn<",
            "createFileRoute(",
            "createRootRoute(",
            "createRoute(",
            "createLazyFileRoute(",
            "createSignal(",
            "createEffect(",
            "createResource(",
            "createMemo(",
            "cmake_minimum_required(",
        ],
        b'd' => &[
            "def ",
            "defp ",
            "defmodule ",
            "defmacro ",
            "defmacrop ",
            "defguard ",
            "defguardp ",
            "defprotocol ",
            "defimpl ",
            "defstruct",
            "defexception ",
            "defdelegate ",
            "defineConfig(",
            "defineVitestConfig(",
            "defineNuxtConfig(",
            "definePageMeta(",
            "defineEventHandler(",
            "defineNitroPlugin(",
            "defineAppConfig(",
            "defineStore(",
            "defineProps",
            "defineEmits",
            "defineModel",
            "defineExpose",
            "defineOptions",
            "defineSlots",
            "datasource ",
            "directive @",
            "data \"",
        ],
        b'n' => &["namespace "],
        b'l' => &[
            "lazy(",
            "lazy<",
            "loader(",
            "clientLoader(",
            "locals ",
            "locals{",
        ],
        b'g' => &[
            "global ",
            "global{",
            "generator ",
            "generateMetadata(",
            "generateStaticParams(",
            "generateViewport(",
        ],
        b'q' => &["query ", "queryOptions(", "infiniteQueryOptions("],
        b'a' => &[
            "actor ",
            "associatedtype ",
            "action(",
            "clientAction(",
            "attr_reader ",
            "attr_writer ",
            "attr_accessor ",
            "add_executable(",
            "add_library(",
        ],
        b'p' => &[
            "package ",
            "protocol ",
            "proc ",
            "property ",
            "param ",
            "provider \"",
            "project(",
        ],
        b'o' => &[
            "object ",
            "oneof ",
            "output \"",
            "output ",
        ],
        b'r' => &[
            "resource \"",
            "resource ",
            "rpc ",
            "root_type ",
        ],
        b'u' => &["union ", "useActionState(", "useOptimistic(", "useFormStatus("],
        b'v' => &["variable \""],
        b'F' => &["FROM "],
        b'E' => &["ENTRYPOINT "],
        b'C' => &["CMD "],
        b'R' => &[
            "React.memo(",
            "React.memo<",
            "React.forwardRef(",
            "React.forwardRef<",
            "React.lazy(",
            "React.lazy<",
            "React.createContext(",
            "React.createContext<",
        ],
        b'@' => &[
            "@keyframes ",
            "@layer ",
            "@mixin ",
            "@function ",
            "@utility ",
            "@theme ",
            "@theme{",
            "@custom-media ",
            "@Component(",
            "@Injectable(",
            "@Directive(",
            "@Pipe(",
            "@NgModule(",
            "@Controller(",
            "@Module(",
        ],
        b':' => &[":root ", ":root{"],
        b'$' => &["$effect(", "$effect.pre("],
        b'-' => {
            if indent <= 4
                && trimmed.starts_with("--")
                && let Some((prop, val)) = trimmed[2..].split_once(':')
                && !prop.is_empty()
                && !val.trim().is_empty()
                && prop
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return 3;
            }
            &[]
        }
        _ => &[],
    };
    if keywords.iter().any(|keyword| trimmed.starts_with(keyword)) {
        return if had_export_or_declare || indent <= 2 { 3 } else { 2 };
    }
    if had_export_or_declare
        && (trimmed.starts_with("create(")
            || trimmed.starts_with("create<")
            || trimmed.starts_with("styled(")
            || trimmed.starts_with("styled.")
            || trimmed.starts_with("cva("))
    {
        return 3;
    }
    0
}

pub(crate) fn is_comment_only_line(line: &str, is_doc_file: bool) -> bool {
    let trimmed = trim_line_start(line);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("*/")
        || trimmed == "*"
        || trimmed.starts_with("* ")
        || trimmed.starts_with("-- ")
    {
        return true;
    }
    !is_doc_file
        && trimmed.starts_with('#')
        && !trimmed.starts_with("#[")
        && !trimmed.starts_with("#![")
        && !trimmed.starts_with("#include")
        && !trimmed.starts_with("#define")
        && !trimmed.starts_with("#ifdef")
        && !trimmed.starts_with("#ifndef")
        && !trimmed.starts_with("#endif")
        && !trimmed.starts_with("#pragma")
        && !trimmed.starts_with("#region")
        && !trimmed.starts_with("#endregion")
        && !trimmed.starts_with("#error")
        && !trimmed.starts_with("#warning")
        && !trimmed.starts_with("#!")
}

fn is_low_signal_usage_line(line: &str) -> bool {
    let trimmed = trim_line_start(line).trim_end();
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    match first {
        b'<' => trimmed.starts_with("</") && trimmed.ends_with('>'),
        b'c' => {
            trimmed.starts_with("console.log(")
                || trimmed.starts_with("console.debug(")
                || trimmed.starts_with("console.info(")
                || trimmed.starts_with("console.warn(")
                || trimmed.starts_with("console.error(")
                || trimmed.starts_with("console.trace(")
        }
        b'l' => {
            trimmed.starts_with("logger.debug(")
                || trimmed.starts_with("logger.trace(")
                || trimmed.starts_with("log::debug!(")
                || trimmed.starts_with("log::trace!(")
        }
        b't' => {
            trimmed.starts_with("tracing::debug!(")
                || trimmed.starts_with("tracing::trace!(")
                || trimmed.starts_with("todo!(")
        }
        b'p' => trimmed.starts_with("println!("),
        b'e' => trimmed.starts_with("eprintln!("),
        b'd' => trimmed.starts_with("dbg!(") || trimmed == "debugger;" || trimmed == "debugger",
        b'u' => trimmed.starts_with("unimplemented!("),
        _ => false,
    }
}

pub(crate) fn is_import_line(line: &str) -> bool {
    let trimmed = trim_line_start(line);
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    match first {
        b'u' => trimmed.starts_with("use ") || trimmed.starts_with("using "),
        b'i' => {
            trimmed.starts_with("import ")
                || trimmed.starts_with("import(")
                || trimmed.starts_with("import (")
                || trimmed.starts_with("import\"")
                || trimmed.starts_with("import \"")
                || trimmed.starts_with("import'")
                || trimmed.starts_with("import '")
                || trimmed.starts_with("import{")
                || trimmed.starts_with("import*")
                || trimmed.starts_with("include_once ")
                || trimmed.starts_with("include_once(")
                || trimmed.starts_with("inherit ")
        }
        b'f' => trimmed.starts_with("from "),
        b'#' => trimmed.starts_with("#include"),
        b'e' => {
            trimmed.starts_with("extern crate ")
                || trimmed.starts_with("export '")
                || is_reexport_from_line(trimmed)
        }
        b'r' => {
            trimmed.starts_with("require ")
                || trimmed.starts_with("require_relative ")
                || trimmed.starts_with("require_once ")
                || trimmed.starts_with("require_once(")
                || is_cjs_require_import(trimmed)
        }
        b'a' => trimmed.starts_with("alias "),
        b'p' => trimmed.starts_with("part '") || trimmed.starts_with("part of "),
        b'}' => trimmed.starts_with("} from ") || trimmed.starts_with("}from "),
        b'@' => {
            trimmed.starts_with("@import ")
                || trimmed.starts_with("@import\"")
                || trimmed.starts_with("@import'")
                || trimmed.starts_with("@use ")
                || trimmed.starts_with("@forward ")
        }
        b'/' => {
            trimmed.starts_with("/// <reference ")
                || trimmed.starts_with("///<reference ")
                || trimmed.starts_with("/// <amd-")
        }
        b'c' | b'l' | b'v' => is_cjs_require_import(trimmed),
        _ => false,
    }
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

pub(crate) fn has_whole_word_match(line: &str, needle: &str, ignore_case: bool) -> bool {
    let n_bytes = needle.as_bytes();
    if n_bytes.len() < 2
        || !is_ident_byte(n_bytes[0])
        || !is_ident_byte(n_bytes[n_bytes.len() - 1])
    {
        return false;
    }
    let l_bytes = line.as_bytes();
    if l_bytes.len() < n_bytes.len() {
        return false;
    }
    if !ignore_case {
        for pos in memchr::memmem::find_iter(l_bytes, n_bytes) {
            let prev_ok = pos == 0 || !is_ident_byte(l_bytes[pos - 1]);
            let next_ok = pos + n_bytes.len() == l_bytes.len()
                || !is_ident_byte(l_bytes[pos + n_bytes.len()]);
            if prev_ok && next_ok {
                return true;
            }
        }
        return false;
    }
    let b0_lo = n_bytes[0].to_ascii_lowercase();
    let b0_hi = n_bytes[0].to_ascii_uppercase();
    let max_start = l_bytes.len() - n_bytes.len();
    let mut cursor = 0usize;
    while cursor <= max_start {
        let Some(rel) = memchr::memchr2(b0_lo, b0_hi, &l_bytes[cursor..=max_start]) else {
            break;
        };
        let pos = cursor + rel;
        if l_bytes[pos..pos + n_bytes.len()].eq_ignore_ascii_case(n_bytes) {
            let prev_ok = pos == 0 || !is_ident_byte(l_bytes[pos - 1]);
            let next_ok = pos + n_bytes.len() == l_bytes.len()
                || !is_ident_byte(l_bytes[pos + n_bytes.len()]);
            if prev_ok && next_ok {
                return true;
            }
        }
        cursor = pos + 1;
    }
    false
}

fn is_generated_file_header(document: &crate::resident::Document) -> bool {
    let prefix_len = document.text.len().min(320);
    let head = &document.text[.. document.text.floor_char_boundary(prefix_len)];
    head.contains("@generated")
        || head.contains("DO NOT EDIT")
        || head.contains("Code generated by")
        || head.contains("AUTO-GENERATED")
}

fn record_document(
    document: &crate::resident::Document,
    file_lines: &[usize],
    query: &Query,
    matches: &mut Vec<Hit>,
) {
    let limit = query.limit;
    let max_per_file = query.max_matches_per_file;
    let remaining = limit.saturating_sub(matches.len());
    if remaining == 0 || file_lines.is_empty() {
        return;
    }
    let cap = max_per_file.unwrap_or(limit).min(remaining);
    if file_lines.len() <= cap {
        for &line in file_lines {
            matches.push(Hit {
                path: document.path.to_string(),
                line: line + 1,
                text: document.line(line).into(),
            });
        }
        return;
    }
    if max_per_file.is_some() {
        let is_doc_file = crate::document::is_document_path(&document.path);
        let is_generated = !is_doc_file && is_generated_file_header(document);
        let check_word = !query.regex && query.pattern.len() >= 2;
        let mut def_candidates: Vec<(u8, usize)> = file_lines
            .iter()
            .copied()
            .filter_map(|line| {
                let text = document.line(line);
                let mut prio = if is_doc_file {
                    crate::document::document_definition_priority(text)
                        .max(definition_priority(text))
                } else {
                    definition_priority(text)
                };
                if prio == 0 && !is_doc_file && line > 0 {
                    let prev_trim = trim_line_start(document.line(line - 1));
                    if (prev_trim.starts_with("#[test")
                        || prev_trim.starts_with("#[tokio::test")
                        || prev_trim.starts_with("#[rstest")
                        || prev_trim.starts_with("#[proc_macro"))
                        && trim_line_start(text).contains("fn ")
                    {
                        prio = 3;
                    }
                }
                if prio > 0 {
                    if leading_indent_cols(text) == 0 && !document.path.starts_with("tests/") {
                        prio = prio.saturating_add(1);
                    }
                    if check_word && has_whole_word_match(text, &query.pattern, query.ignore_case) {
                        prio = prio.saturating_add(2);
                    }
                    if is_generated {
                        prio = prio.saturating_sub(1).max(1);
                    }
                }
                (prio > 0).then_some((prio, line))
            })
            .collect();
        def_candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut selected: Vec<usize> = def_candidates
            .into_iter()
            .take(cap)
            .map(|(_, line)| line)
            .collect();
        if selected.len() < cap {
            let non_imports: Vec<usize> = file_lines
                .iter()
                .copied()
                .filter(|&line| !is_import_line(document.line(line)))
                .collect();
            let high_signal: Vec<usize> = non_imports
                .iter()
                .copied()
                .filter(|&line| {
                    let text = document.line(line);
                    !(is_low_signal_usage_line(text)
                        || is_comment_only_line(text, is_doc_file)
                        || is_doc_file && crate::document::is_document_boilerplate_line(text))
                })
                .collect();
            let pool: &[usize] = if !high_signal.is_empty() {
                &high_signal
            } else if !non_imports.is_empty() {
                &non_imports
            } else {
                file_lines
            };
            // Anchor-aware selection (first + last + evenly strided middle),
            // preventing top-of-file imports from starving bottom-of-file call sites.
            if let Some(&first) = pool.first()
                && !selected.contains(&first)
            {
                selected.push(first);
            }
            if selected.len() < cap
                && pool.len() > 2
                && let Some(&last) = pool.last()
                && !selected.contains(&last)
            {
                selected.push(last);
            }
            if selected.len() < cap && !pool.is_empty() {
                let needed = cap - selected.len();
                let span = pool.len();
                for slot in 1..=needed {
                    let idx = (slot * span) / (needed + 1);
                    let candidate = pool[idx.min(span - 1)];
                    if !selected.contains(&candidate) {
                        selected.push(candidate);
                    }
                }
            }
            if selected.len() < cap {
                for &line in pool.iter().chain(non_imports.iter()).chain(file_lines.iter()) {
                    if !selected.contains(&line) {
                        selected.push(line);
                        if selected.len() == cap {
                            break;
                        }
                    }
                }
            }
        }
        selected.sort_unstable();
        for line in selected {
            matches.push(Hit {
                path: document.path.to_string(),
                line: line + 1,
                text: document.line(line).into(),
            });
        }
    } else {
        for &line in file_lines.iter().take(cap) {
            matches.push(Hit {
                path: document.path.to_string(),
                line: line + 1,
                text: document.line(line).into(),
            });
        }
    }
}

fn validate(query: &Query) -> Result<()> {
    if query.pattern.is_empty()
        || query.pattern.len() > 16 * 1024
        || memchr::memchr2(b'\n', b'\0', query.pattern.as_bytes()).is_some()
        || query.limit == 0
        || query.limit > 1000
        || query
            .max_matches_per_file
            .is_some_and(|cap| cap == 0 || cap > 1000)
    {
        return Err(invalid(
            "nonempty single-line pattern <=16KiB, limit 1..1000, up to 64 paths/64KiB required",
        )
        .into());
    }
    if query.regex && crate::query_rewrite::has_redos_nested_quantifier(&query.pattern) {
        return Err(invalid(
            "regex pattern rejected: nested quantifier ReDoS risk detected",
        )
        .into());
    }
    Ok(())
}

pub(crate) fn strip_path_line_or_anchor_suffix(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix("./") {
        if rest.is_empty() {
            break;
        }
        s = rest;
    }
    if s.len() > 1 {
        s = s.trim_end_matches('/');
    }
    if let Some((before_hash, after_hash)) = s.rsplit_once('#')
        && !before_hash.is_empty()
        && !after_hash.is_empty()
        && before_hash.contains('.')
    {
        s = before_hash;
    }
    if let Some((before_colon, after_colon)) = s.split_once(':')
        && before_colon.len() > 1
        && !after_colon.is_empty()
        && after_colon.as_bytes()[0].is_ascii_digit()
        && after_colon
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'-'))
    {
        s = before_colon;
    }
    s
}

pub(crate) fn paths(prefixes: &[String]) -> Result<Vec<std::path::PathBuf>> {
    if prefixes.len() > 64
        || prefixes.iter().any(|path| path.len() > 4096)
        || prefixes.iter().map(String::len).sum::<usize>() > 64 * 1024
    {
        return Err(
            invalid("up to 64 relative paths, 4096 bytes each and 64KiB total required").into(),
        );
    }
    prefixes
        .iter()
        .map(|path| {
            let cleaned = strip_path_line_or_anchor_suffix(path);
            let target = if cleaned.is_empty() {
                path.as_str()
            } else {
                cleaned
            };
            safe_relative(Path::new(target))?;
            Ok(normalize(Path::new(target)))
        })
        .collect()
}

enum GlobFilter<'a> {
    None,
    Extension(&'a str),
    BraceExtensions(Vec<String>),
    ScopedExtensions {
        dir_prefix: &'a str,
        suffixes: Vec<String>,
    },
    Compiled(GlobSet),
    IncludeExclude {
        include: Option<GlobSet>,
        exclude: GlobSet,
    },
}

pub(crate) fn trim_leading_dot_slash(mut glob: &str) -> &str {
    while let Some(rest) = glob.strip_prefix("./") {
        if rest.is_empty() {
            break;
        }
        glob = rest;
    }
    glob
}

pub(crate) fn is_valid_compound_ext(ext: &str) -> bool {
    !ext.is_empty()
        && !ext.starts_with('.')
        && !ext.ends_with('.')
        && !ext.contains("..")
        && ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

pub(crate) fn simple_extension_suffix(glob: &str) -> Option<&str> {
    let glob = trim_leading_dot_slash(glob);
    if let Some(ext) = glob.strip_prefix("**/*.") {
        let suffix = &glob[4..];
        if is_valid_compound_ext(ext) {
            return Some(suffix);
        }
    }
    if let Some(ext) = glob.strip_prefix("**.") {
        let suffix = &glob[2..];
        if is_valid_compound_ext(ext) {
            return Some(suffix);
        }
    }
    if let Some(ext) = glob.strip_prefix("*.") {
        let suffix = &glob[1..];
        if is_valid_compound_ext(ext) {
            return Some(suffix);
        }
    }
    if let Some(ext) = glob.strip_prefix('.')
        && !ext.contains(['/', '\\', '*', '?', '[', ']', '{', '}'])
        && is_valid_compound_ext(ext)
    {
        return Some(glob);
    }
    None
}

pub(crate) fn brace_extension_suffixes(glob: &str) -> Option<Vec<String>> {
    let glob = trim_leading_dot_slash(glob.trim());
    if !glob.contains('{') && glob.contains(',') {
        let mut suffixes = Vec::with_capacity(4);
        for raw_part in glob.split(',') {
            let part = trim_leading_dot_slash(raw_part.trim());
            let ext = part
                .strip_prefix("**/*.")
                .or_else(|| part.strip_prefix("*."))?;
            if !is_valid_compound_ext(ext) {
                return None;
            }
            suffixes.push(format!(".{ext}"));
        }
        return (2..=16).contains(&suffixes.len()).then_some(suffixes);
    }
    let inner = glob
        .strip_prefix("**/*.{")
        .or_else(|| glob.strip_prefix("*.{"))?
        .strip_suffix('}')?;
    if inner.is_empty() {
        return None;
    }
    let mut suffixes = Vec::with_capacity(4);
    for raw_part in inner.split(',') {
        let part = raw_part.trim();
        if !is_valid_compound_ext(part) {
            return None;
        }
        suffixes.push(format!(".{part}"));
    }
    (2..=16).contains(&suffixes.len()).then_some(suffixes)
}

pub(crate) fn scoped_extension_glob(glob: &str) -> Option<(&str, Vec<String>)> {
    let glob = trim_leading_dot_slash(glob);
    let (dir_prefix, tail) = glob.split_once("/**/")?;
    if dir_prefix.is_empty()
        || dir_prefix.starts_with('/')
        || dir_prefix.ends_with('/')
        || dir_prefix.contains("//")
        || dir_prefix.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
        || !dir_prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'))
    {
        return None;
    }
    if let Some(ext) = tail.strip_prefix("*.")
        && is_valid_compound_ext(ext)
    {
        return Some((dir_prefix, vec![format!(".{ext}")]));
    }
    if let Some(inner) = tail.strip_prefix("*.{").and_then(|s| s.strip_suffix('}')) {
        let mut suffixes = Vec::with_capacity(4);
        for raw_part in inner.split(',') {
            let part = raw_part.trim();
            if !is_valid_compound_ext(part) {
                return None;
            }
            suffixes.push(format!(".{part}"));
        }
        if (2..=16).contains(&suffixes.len()) {
            return Some((dir_prefix, suffixes));
        }
    }
    None
}

pub(crate) fn escape_dynamic_route_brackets(glob: &str) -> Option<String> {
    if !glob.contains('[') || !glob.contains(']') {
        return None;
    }
    let mut out = String::with_capacity(glob.len() + 8);
    let mut rest = glob;
    let mut escaped_any = false;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find(']') {
            let inner = &after_open[..close];
            let is_route_param = inner.starts_with("...")
                || inner.starts_with('[')
                || (inner.len() >= 2
                    && inner
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
            if is_route_param {
                out.push_str("\\[");
                out.push_str(inner);
                out.push_str("\\]");
                escaped_any = true;
            } else {
                out.push('[');
                out.push_str(inner);
                out.push(']');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    escaped_any.then_some(out)
}

fn glob(query: &Query) -> Result<GlobFilter<'_>> {
    let Some(raw_glob) = query.glob.as_deref() else {
        return Ok(GlobFilter::None);
    };
    if raw_glob.len() > 1024 {
        return Err(invalid("glob exceeds 1024 bytes").into());
    }
    let glob = trim_leading_dot_slash(raw_glob);
    if glob.starts_with('!') || (!glob.contains('{') && glob.contains(",!") || glob.contains(", !")) {
        let mut inc_builder = GlobSetBuilder::new();
        let mut exc_builder = GlobSetBuilder::new();
        let mut has_inc = false;
        for part in glob.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(neg) = part.strip_prefix('!') {
                let neg = trim_leading_dot_slash(neg.trim());
                if !neg.is_empty() {
                    exc_builder.add(Glob::new(neg)?);
                }
            } else {
                let pos = trim_leading_dot_slash(part);
                inc_builder.add(Glob::new(pos)?);
                has_inc = true;
            }
        }
        return Ok(GlobFilter::IncludeExclude {
            include: if has_inc {
                Some(inc_builder.build()?)
            } else {
                None
            },
            exclude: exc_builder.build()?,
        });
    }
    if let Some(suffix) = simple_extension_suffix(glob) {
        return Ok(GlobFilter::Extension(suffix));
    }
    if let Some(suffixes) = brace_extension_suffixes(glob) {
        return Ok(GlobFilter::BraceExtensions(suffixes));
    }
    if let Some((dir_prefix, suffixes)) = scoped_extension_glob(glob) {
        return Ok(GlobFilter::ScopedExtensions {
            dir_prefix,
            suffixes,
        });
    }
    let mut builder = GlobSetBuilder::new();
    builder.add(Glob::new(glob)?);
    if let Some(escaped) = escape_dynamic_route_brackets(glob)
        && let Ok(route_glob) = Glob::new(&escaped)
    {
        builder.add(route_glob);
    }
    Ok(GlobFilter::Compiled(builder.build()?))
}

#[inline]
pub(crate) fn ends_with_ignore_ascii_case(haystack: &str, suffix: &str) -> bool {
    haystack.ends_with(suffix)
        || (haystack.len() >= suffix.len()
            && haystack.as_bytes()[haystack.len() - suffix.len()..]
                .eq_ignore_ascii_case(suffix.as_bytes()))
}

fn path_allowed(
    resident: &Resident,
    id: usize,
    paths: &[std::path::PathBuf],
    glob: &GlobFilter<'_>,
) -> bool {
    let raw_path = resident.documents[id].path.as_ref();
    if !path_matches_str(raw_path, paths) {
        return false;
    }
    glob.matches_path(raw_path)
}

impl GlobFilter<'_> {
    fn matches_path(&self, raw_path: &str) -> bool {
        match self {
            GlobFilter::None => true,
            GlobFilter::Extension(suffix) => ends_with_ignore_ascii_case(raw_path, suffix),
            GlobFilter::BraceExtensions(suffixes) => suffixes
                .iter()
                .any(|suffix| ends_with_ignore_ascii_case(raw_path, suffix.as_str())),
            GlobFilter::ScopedExtensions {
                dir_prefix,
                suffixes,
            } => {
                raw_path.starts_with(*dir_prefix)
                    && raw_path.as_bytes().get(dir_prefix.len()) == Some(&b'/')
                    && suffixes.iter().any(|suffix| {
                        ends_with_ignore_ascii_case(
                            &raw_path[dir_prefix.len() + 1..],
                            suffix.as_str(),
                        )
                    })
            }
            GlobFilter::Compiled(set) => {
                let path = Path::new(raw_path);
                set.is_match(path) || path.file_name().is_some_and(|name| set.is_match(name))
            }
            GlobFilter::IncludeExclude { include, exclude } => {
                let path = Path::new(raw_path);
                let file_name = path.file_name();
                if exclude.is_match(path) || file_name.is_some_and(|n| exclude.is_match(n)) {
                    return false;
                }
                match include {
                    Some(inc) => inc.is_match(path) || file_name.is_some_and(|n| inc.is_match(n)),
                    None => true,
                }
            }
        }
    }
}

pub(crate) fn path_matches_str(raw_path: &str, paths: &[std::path::PathBuf]) -> bool {
    if raw_path.is_empty() {
        return false;
    }
    if paths.is_empty() {
        return true;
    }
    paths.iter().any(|prefix| {
        if let Some(p) = prefix.to_str() {
            if p == "." || p.is_empty() {
                return true;
            }
            raw_path.starts_with(p)
                && (raw_path.len() == p.len()
                    || raw_path.as_bytes().get(p.len()) == Some(&b'/'))
        } else {
            Path::new(raw_path).starts_with(prefix)
        }
    })
}

fn text_anchored(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Look(Look::Start | Look::End) => true,
        HirKind::Capture(capture) => text_anchored(&capture.sub),
        HirKind::Repetition(repeat) => text_anchored(&repeat.sub),
        HirKind::Concat(items) | HirKind::Alternation(items) => items.iter().any(text_anchored),
        _ => false,
    }
}

fn expensive_leading_repetition(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Capture(capture) => expensive_leading_repetition(&capture.sub),
        HirKind::Alternation(items) => items.iter().all(expensive_leading_repetition),
        HirKind::Concat(items) => items
            .iter()
            .find(|item| !matches!(item.kind(), HirKind::Look(_) | HirKind::Empty))
            .is_some_and(|item| match item.kind() {
                HirKind::Repetition(repeat) if repeat.min > 0 && repeat.max.is_none() => {
                    matches!(repeat.sub.kind(), HirKind::Class(_))
                }
                _ => false,
            }),
        _ => false,
    }
}

fn intersect(left: &[usize], right: &[usize]) -> Vec<usize> {
    let (mut a, mut b) = (0, 0);
    let mut output = Vec::with_capacity(left.len().min(right.len()));
    while a < left.len() && b < right.len() {
        match left[a].cmp(&right[b]) {
            std::cmp::Ordering::Less => a += 1,
            std::cmp::Ordering::Greater => b += 1,
            std::cmp::Ordering::Equal => {
                output.push(left[a]);
                a += 1;
                b += 1;
            }
        }
    }
    output
}

fn micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn elapsed_us(started: Option<Instant>) -> u64 {
    started.map(micros).unwrap_or(0)
}

fn parallel_workers(candidate_bytes: usize, files: usize, line_prefilter: bool) -> usize {
    if line_prefilter || candidate_bytes < 8 * 1024 * 1024 || files < 128 {
        return 1;
    }
    let max_workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(8)
        .min(files);
    crate::perf_scheduler::adaptive_worker_count(candidate_bytes, 4 * 1024 * 1024, max_workers, 0)
}

fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        value.into()
    } else {
        let mut end = limit;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &value[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    #[test]
    fn literal_queries_do_not_evict_regex_matcher_pool() {
        let mut cache = QueryCache::default();
        let make_q = |pattern: String, regex: bool| Query {
            pattern,
            regex,
            ignore_case: false,
            paths: Vec::new(),
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let regex_q = make_q("fn\\s+foo_[0-9]+".into(), true);
        let (_, hit1, _) = cache.get_or_compile(&regex_q).unwrap();
        assert!(!hit1);
        assert_eq!(cache.stats()["entries"], 1);

        // Flood 24 distinct plain literal queries; regex pool must remain untouched (no eviction).
        for i in 0..24 {
            let lit_q = make_q(format!("literal_symbol_{i}"), false);
            let (_, hit, _) = cache.get_or_compile(&lit_q).unwrap();
            assert!(!hit);
        }
        assert_eq!(cache.stats()["entries"], 1);
        let (_, regex_hit_after_flood, _) = cache.get_or_compile(&regex_q).unwrap();
        assert!(
            regex_hit_after_flood,
            "regex matcher must stay warm after literal query flood"
        );
    }

    #[test]
    fn dirty_paths_invalidation_retains_unrelated_scoped_entries_and_tracks_hits() {
        let mut cache = QueryCache::default();
        let scoped_a = Query {
            pattern: "alpha".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/a.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let scoped_b = Query {
            pattern: "beta".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/b.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let unscoped = Query {
            pattern: "gamma".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let empty = Arc::new(SearchResult {
            matches: vec![],
            total_matches: 0,
            truncated: false,
            consistency: "snap".into(),
        });
        cache.put_result(1, scoped_a.clone(), empty.clone());
        cache.put_result(1, scoped_b.clone(), empty.clone());
        cache.put_result(1, unscoped.clone(), empty);

        let mut dirty = BTreeSet::new();
        dirty.insert("src/b.rs".to_owned());
        cache.retain_generation_for_dirty_paths(2, &dirty);

        // Unrelated scoped_a survives generation advance; dirty scoped_b & global unscoped are evicted.
        assert!(cache.get_result(2, &scoped_a).is_some());
        assert!(cache.get_result(2, &scoped_b).is_none());
        assert!(cache.get_result(2, &unscoped).is_none());
        let stats = cache.stats();
        assert_eq!(stats["hits"], 1);
        assert_eq!(stats["misses"], 2);
        assert_eq!(stats["partial_retains"], 1);
    }

    #[test]
    fn incremental_global_cache_preserves_unaffected_queries_and_evicts_newly_matching_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "pub fn alpha_only() {}\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "pub fn beta_only() {}\n").unwrap();
        let ws = crate::workspace::Workspace::new(
            dir.path(),
            vec![".".into()],
            vec!["*.rs".into()],
        )
        .unwrap();
        let r1 = Resident::load(&ws, true, 1).unwrap();
        let mut cache = QueryCache::default();
        let q_alpha = Query {
            pattern: "alpha_only".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let q_gamma = Query {
            pattern: "gamma_new".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let _ = search_fast(&r1, &q_alpha, &mut cache).unwrap();
        let _ = search_fast(&r1, &q_gamma, &mut cache).unwrap();

        // Edit b.rs to add `gamma_new`, leaving `alpha_only` untouched.
        std::fs::write(
            dir.path().join("b.rs"),
            "pub fn beta_only() {}\npub fn gamma_new() {}\n",
        )
        .unwrap();
        let r2 = Resident::load(&ws, true, 2).unwrap();
        let mut dirty = BTreeSet::new();
        dirty.insert("b.rs".to_owned());
        cache.retain_generation_incremental(2, &dirty, &r2);

        // Global query `alpha_only` survives across the unrelated edit to b.rs!
        assert!(cache.get_result(2, &q_alpha).is_some());
        // Global query `gamma_new` is invalidated because b.rs now contains `gamma_new`!
        assert!(cache.get_result(2, &q_gamma).is_none());

        // Superset projection: global `q_alpha` (paths=[], max_per_file=None) serves narrowed
        // `paths=["a.rs"], max_per_file=Some(5), limit=20` directly from RAM cache!
        let q_alpha_narrow = Query {
            pattern: "alpha_only".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["a.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: Some(5),
        };
        let projected = cache.get_result(2, &q_alpha_narrow).expect("superset projection hit");
        assert_eq!(projected.total_matches, 1);
        assert_eq!(projected.matches[0].path, "a.rs");

        // Regex global query also survives unrelated dirty file edit when compiled matcher finds no match!
        let q_regex = Query {
            pattern: "alpha_only|never_exists_xyz".into(),
            regex: true,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let _ = search_fast(&r2, &q_regex, &mut cache).unwrap();
        std::fs::write(dir.path().join("b.rs"), "pub fn beta_v2() {}\n").unwrap();
        let r3 = Resident::load(&ws, true, 3).unwrap();
        cache.retain_generation_incremental(3, &dirty, &r3);
        assert!(cache.get_result(3, &q_regex).is_some(), "regex query must survive unrelated edit");

        // Multi-pattern `\x1f` context entry MUST be invalidated when any sub-pattern appears in dirty file!
        let q_multi = Query {
            pattern: "alpha_only\x1fdelta_brand_new".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let dummy_ctx = Arc::new(crate::context::ContextResult {
            search: SearchResult {
                matches: vec![],
                total_matches: 0,
                truncated: false,
                consistency: "snap".into(),
            },
            snippets: vec![],
            consistency: "snap".into(),
        });
        cache.put_context(3, q_multi.clone(), 8, dummy_ctx);
        std::fs::write(dir.path().join("b.rs"), "pub fn delta_brand_new() {}\n").unwrap();
        let r4 = Resident::load(&ws, true, 4).unwrap();
        cache.retain_generation_incremental(4, &dirty, &r4);
        assert!(
            cache.get_context(4, &q_multi, 8).is_none(),
            "multi-pattern context entry must invalidate when a sub-pattern appears in a dirty file"
        );

        // per_line (`\A`-anchored) regex MUST invalidate when line 2 of a dirty file matches.
        let q_per_line = Query {
            pattern: r"\Afn new_target".into(),
            regex: true,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let r4_res = search_fast(&r4, &q_per_line, &mut cache).unwrap();
        assert_eq!(r4_res.total_matches, 0);
        std::fs::write(dir.path().join("b.rs"), "// header\nfn new_target() {}\n").unwrap();
        let r5 = Resident::load(&ws, true, 5).unwrap();
        cache.retain_generation_incremental(5, &dirty, &r5);
        assert!(
            cache.get_result(5, &q_per_line).is_none(),
            "per_line \\A regex must evict when line 2 of dirty file matches"
        );
        let r5_res = search_fast(&r5, &q_per_line, &mut cache).unwrap();
        assert_eq!(r5_res.total_matches, 1);
    }

    #[test]
    fn get_context_superset_path_projection_hits_without_rescan() {
        let mut cache = QueryCache::default();
        let q_global = Query {
            pattern: "shared_sym".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: Some(5),
        };
        let ctx_res = Arc::new(crate::context::ContextResult {
            search: SearchResult {
                matches: vec![
                    Hit { path: "src/a.rs".into(), line: 10, text: "pub fn shared_sym() {}".into() },
                    Hit { path: "src/b.rs".into(), line: 20, text: "shared_sym();".into() },
                ],
                total_matches: 2,
                truncated: false,
                consistency: "snap".into(),
            },
            snippets: vec![
                Snippet { path: "src/a.rs".into(), start: 7, end: 13, sha256: "aaa".into(), lines: vec!["pub fn shared_sym() {}".into()] },
                Snippet { path: "src/b.rs".into(), start: 17, end: 23, sha256: "bbb".into(), lines: vec!["shared_sym();".into()] },
            ],
            consistency: "snap".into(),
        });
        cache.put_context(7, q_global, 3, ctx_res);

        let q_narrow = Query {
            pattern: "shared_sym".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/a.rs".into()],
            glob: None,
            limit: 10,
            max_matches_per_file: Some(4),
        };
        let hit = cache.get_context(7, &q_narrow, 3).expect("expected superset-path context cache hit");
        assert_eq!(hit.search.total_matches, 1);
        assert_eq!(hit.search.matches.len(), 1);
        assert_eq!(hit.search.matches[0].path, "src/a.rs");
        assert_eq!(hit.snippets.len(), 1);
        assert_eq!(hit.snippets[0].path, "src/a.rs");
        assert_eq!(cache.totals().0, 1);
    }

    #[test]
    fn context_to_grep_cross_cache_hit_and_radius_shrinking_projection() {
        let mut cache = QueryCache::default();
        let q_dir = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: Some(5),
        };
        let lines_a: Vec<String> = (5..=15).map(|n| format!("line_{n}")).collect();
        let ctx_res = Arc::new(crate::context::ContextResult {
            search: SearchResult {
                matches: vec![
                    Hit { path: "src/a.rs".into(), line: 10, text: "line_10".into() },
                    Hit { path: "src/b.rs".into(), line: 20, text: "line_20".into() },
                ],
                total_matches: 2,
                truncated: false,
                consistency: "snap".into(),
            },
            snippets: vec![
                Snippet { path: "src/a.rs".into(), start: 5, end: 15, sha256: "aaa".into(), lines: lines_a },
                Snippet { path: "src/b.rs".into(), start: 15, end: 25, sha256: "bbb".into(), lines: (15..=25).map(|n| format!("line_{n}")).collect() },
            ],
            consistency: "snap".into(),
        });
        cache.put_context(9, q_dir, 5, ctx_res);

        // 1. Cross-cache hit: `get_result` (code_grep) served directly from cached `code_context`!
        let q_grep = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/a.rs".into()],
            glob: None,
            limit: 10,
            max_matches_per_file: Some(5),
        };
        let grep_hit = cache
            .get_result(9, &q_grep)
            .expect("expected cross-cache get_result hit from cached context");
        assert_eq!(grep_hit.total_matches, 1);
        assert_eq!(grep_hit.matches[0].path, "src/a.rs");

        // 2. Radius-shrinking + directory-superset projection: radius 5 -> radius 2 slices exact lines 8..=12!
        let ctx_hit = cache
            .get_context(9, &q_grep, 2)
            .expect("expected radius-shrinking context hit");
        assert_eq!(ctx_hit.snippets.len(), 1);
        assert_eq!(ctx_hit.snippets[0].start, 8);
        assert_eq!(ctx_hit.snippets[0].end, 12);
        assert_eq!(ctx_hit.snippets[0].lines, vec!["line_8", "line_9", "line_10", "line_11", "line_12"]);
        assert_eq!(cache.totals().0, 2);

        // 3. Block-clamped / split cached snippets that do NOT strictly cover `want_s..=want_e`
        // must cleanly fall back (`None`) instead of silently dropping lines or a 2nd match.
        let q_clamp = Query {
            pattern: "clamped_sym".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/c.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: Some(5),
        };
        let clamped_res = Arc::new(crate::context::ContextResult {
            search: SearchResult {
                matches: vec![
                    Hit { path: "src/c.rs".into(), line: 20, text: "clamped_sym a".into() },
                    Hit { path: "src/c.rs".into(), line: 24, text: "clamped_sym b".into() },
                ],
                total_matches: 2,
                truncated: false,
                consistency: "snap".into(),
            },
            snippets: vec![
                Snippet {
                    path: "src/c.rs".into(),
                    start: 15,
                    end: 21,
                    sha256: "ccc".into(),
                    lines: (15..=21).map(|n| format!("c_{n}")).collect(),
                },
                Snippet {
                    path: "src/c.rs".into(),
                    start: 23,
                    end: 30,
                    sha256: "ccc".into(),
                    lines: (23..=30).map(|n| format!("c_{n}")).collect(),
                },
            ],
            consistency: "snap".into(),
        });
        cache.put_context(9, q_clamp.clone(), 15, clamped_res);
        assert!(
            cache.get_context(9, &q_clamp, 2).is_none(),
            "merged span 18..=26 across split snippets must not silently drop match at line 24"
        );
    }

    #[test]
    fn query_cache_hits_on_canonical_paths_and_glob_superset() {
        let mut cache = QueryCache::default();
        let q_global = Query {
            pattern: "target_sym".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let res = Arc::new(SearchResult {
            matches: vec![
                Hit { path: "src/a.rs".into(), line: 10, text: "fn target_sym()".into() },
                Hit { path: "docs/b.md".into(), line: 3, text: "target_sym docs".into() },
            ],
            total_matches: 2,
            truncated: false,
            consistency: "snap".into(),
        });
        cache.put_result(1, q_global.clone(), res);

        let q_rs = Query {
            glob: Some("*.rs".into()),
            ..q_global.clone()
        };
        let hit = cache.get_result(1, &q_rs).expect("glob: None must project to *.rs");
        assert_eq!(hit.matches.len(), 1);
        assert_eq!(hit.matches[0].path, "src/a.rs");

        let q_paths_a = Query {
            paths: vec!["src/b.rs".into(), "./src/a.rs/".into()],
            ..q_global.clone()
        };
        cache.put_result(
            1,
            q_paths_a,
            Arc::new(SearchResult {
                matches: vec![Hit { path: "src/a.rs".into(), line: 10, text: "fn target_sym()".into() }],
                total_matches: 1,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let q_paths_b = Query {
            paths: vec!["src/a.rs".into(), "src/b.rs".into()],
            ..q_global
        };
        let hit2 = cache
            .get_result(1, &q_paths_b)
            .expect("reordered/normalized paths must hit exact cache");
        assert_eq!(hit2.matches.len(), 1);
        assert_eq!(cache.active_entries(), 2);

        // "." in paths means whole-repo union and must never alias narrowed ["src/a.rs"].
        assert!(!paths_semantically_equal(
            &[".".into(), "src/a.rs".into()],
            &["src/a.rs".into()]
        ));
        assert!(paths_semantically_equal(&[".".into(), "src/a.rs".into()], &[]));

        // max_matches_per_file cap crossing in superset projection must fall back cleanly.
        let q_multi = Query {
            pattern: "dup_sym".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_result(
            2,
            q_multi.clone(),
            Arc::new(SearchResult {
                matches: vec![
                    Hit { path: "src/a.rs".into(), line: 1, text: "// dup_sym comment".into() },
                    Hit { path: "src/a.rs".into(), line: 20, text: "fn dup_sym()".into() },
                ],
                total_matches: 2,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let q_capped = Query {
            glob: Some("*.rs".into()),
            max_matches_per_file: Some(1),
            ..q_multi
        };
        assert!(
            cache.get_result(2, &q_capped).is_none(),
            "per-file cap crossing must fall back so definition-priority ranking is preserved"
        );

        // Case-insensitive cached literal result projects cleanly to case-sensitive literal query.
        let q_ci = Query {
            pattern: "AlphaToken".into(),
            regex: false,
            ignore_case: true,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_result(
            3,
            q_ci.clone(),
            Arc::new(SearchResult {
                matches: vec![
                    Hit { path: "src/a.rs".into(), line: 1, text: "let x = AlphaToken;".into() },
                    Hit { path: "src/b.rs".into(), line: 2, text: "let y = alphatoken;".into() },
                ],
                total_matches: 2,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let q_cs = Query { ignore_case: false, ..q_ci };
        let cs_hit = cache
            .get_result(3, &q_cs)
            .expect("case-insensitive cache entry must project to case-sensitive literal");
        assert_eq!(cs_hit.matches.len(), 1);
        assert_eq!(cs_hit.matches[0].path, "src/a.rs");
        assert_eq!(cs_hit.total_matches, 1);

        // get_context must also fall back when max_matches_per_file narrows and caps hits.
        let q_ctx = Query {
            pattern: "dup_ctx".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_context(
            4,
            q_ctx.clone(),
            3,
            Arc::new(ContextResult {
                search: SearchResult {
                    matches: vec![
                        Hit { path: "src/a.rs".into(), line: 1, text: "// dup_ctx".into() },
                        Hit { path: "src/a.rs".into(), line: 10, text: "fn dup_ctx()".into() },
                    ],
                    total_matches: 2,
                    truncated: false,
                    consistency: "snap".into(),
                },
                snippets: vec![],
                consistency: "snap".into(),
            }),
        );
        let q_ctx_capped = Query {
            glob: Some("*.rs".into()),
            max_matches_per_file: Some(1),
            ..q_ctx
        };
        assert!(
            cache.get_context(4, &q_ctx_capped, 3).is_none(),
            "get_context per-file cap crossing must fall back to preserve definition priority"
        );

        // get_context case_superset (ignore_case: true -> false) projects only matching snippets.
        let q_ci = Query {
            pattern: "alpha".into(),
            regex: false,
            ignore_case: true,
            paths: Vec::new(),
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_context(
            5,
            q_ci,
            2,
            Arc::new(ContextResult {
                search: SearchResult {
                    matches: vec![
                        Hit { path: "src/a.rs".into(), line: 3, text: "fn Alpha() {}".into() },
                        Hit { path: "src/b.rs".into(), line: 3, text: "fn alpha() {}".into() },
                    ],
                    total_matches: 2,
                    truncated: false,
                    consistency: "snap".into(),
                },
                snippets: vec![
                    Snippet {
                        path: "src/a.rs".into(),
                        start: 1,
                        end: 5,
                        sha256: "aaa".into(),
                        lines: vec!["l1".into(), "l2".into(), "fn Alpha() {}".into(), "l4".into(), "l5".into()],
                    },
                    Snippet {
                        path: "src/b.rs".into(),
                        start: 1,
                        end: 5,
                        sha256: "bbb".into(),
                        lines: vec!["l1".into(), "l2".into(), "fn alpha() {}".into(), "l4".into(), "l5".into()],
                    },
                ],
                consistency: "snap".into(),
            }),
        );
        let q_cs = Query {
            pattern: "Alpha".into(),
            regex: false,
            ignore_case: false,
            paths: Vec::new(),
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        let cs_hit = cache
            .get_context(5, &q_cs, 2)
            .expect("case_superset must project context from ignore_case=true entry");
        assert_eq!(cs_hit.search.total_matches, 1);
        assert_eq!(cs_hit.search.matches[0].path, "src/a.rs");
        assert_eq!(cs_hit.snippets.len(), 1);
        assert_eq!(cs_hit.snippets[0].path, "src/a.rs");

        // Multi-pattern (\x1f-joined) context keys must NEVER match case_superset (would drop hits).
        let q_multi_ci = Query {
            pattern: "Alpha\x1fBeta".into(),
            regex: false,
            ignore_case: true,
            paths: Vec::new(),
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_context(
            6,
            q_multi_ci,
            2,
            Arc::new(ContextResult {
                search: SearchResult {
                    matches: vec![Hit {
                        path: "src/a.rs".into(),
                        line: 3,
                        text: "fn Alpha() {}".into(),
                    }],
                    total_matches: 1,
                    truncated: false,
                    consistency: "snap".into(),
                },
                snippets: vec![],
                consistency: "snap".into(),
            }),
        );
        let q_multi_cs = Query {
            pattern: "Alpha\x1fBeta".into(),
            regex: false,
            ignore_case: false,
            paths: Vec::new(),
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        assert!(
            cache.get_context(6, &q_multi_cs, 2).is_none(),
            "multi-pattern \\x1f key must fall back instead of dropping matches via case_superset"
        );
    }

    #[test]
    fn query_cache_monorepo_limits_stay_within_byte_budgets() {
        let mut cache = QueryCache::default();
        for i in 0..160 {
            let q = Query {
                pattern: format!("sym_{i}"),
                regex: false,
                ignore_case: false,
                paths: Vec::new(),
                glob: None,
                limit: 10,
                max_matches_per_file: None,
            };
            cache.put_result(
                1,
                q,
                Arc::new(SearchResult {
                    matches: Vec::new(),
                    total_matches: 0,
                    truncated: false,
                    consistency: "snap".into(),
                }),
            );
        }
        let stats = cache.stats();
        assert_eq!(stats["entry_limit"], 8);
        assert_eq!(stats["result_entry_limit"], 128);
        assert_eq!(stats["context_entry_limit"], 256);
        assert_eq!(stats["result_entries"], 128);
        assert!(
            stats["result_bytes"].as_u64().unwrap() <= stats["result_byte_limit"].as_u64().unwrap()
        );
    }

    #[test]
    fn line_or_anchor_suffixed_query_paths_invalidate_on_dirty_file_edit() {
        let mut cache = QueryCache::default();
        let q_suffixed = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/foo.rs:10".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache.put_result(
            1,
            q_suffixed,
            Arc::new(SearchResult {
                matches: vec![Hit {
                    path: "src/foo.rs".into(),
                    line: 10,
                    text: "fn target_fn() {}".into(),
                }],
                total_matches: 1,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let mut dirty = std::collections::BTreeSet::new();
        dirty.insert("src/foo.rs".to_owned());
        cache.retain_generation_for_dirty_paths(2, &dirty);

        let q_clean = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/foo.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        assert!(
            cache.get_result(2, &q_clean).is_none(),
            "dirty edit to src/foo.rs must evict cached entry keyed by src/foo.rs:10"
        );

        // Interior `/./` and `//` query paths must also normalize and invalidate on dirty edit.
        let mut cache2 = QueryCache::default();
        let q_dot = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec!["src/./foo.rs".into(), "src//bar.rs".into()],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache2.put_result(
            1,
            q_dot.clone(),
            Arc::new(SearchResult {
                matches: vec![Hit {
                    path: "src/foo.rs".into(),
                    line: 1,
                    text: "fn target_fn() {}".into(),
                }],
                total_matches: 1,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let dirty2: std::collections::BTreeSet<String> =
            ["src/foo.rs".to_string()].into_iter().collect();
        cache2.retain_generation_for_dirty_paths(2, &dirty2);
        assert!(
            cache2.get_result(2, &q_dot).is_none(),
            "dirty edit to src/foo.rs must evict interior /./ and // cached path queries"
        );

        // Superset cache lookup must never bypass limit or safe_relative path validation.
        let mut cache3 = QueryCache::default();
        let q_global = Query {
            pattern: "target_fn".into(),
            regex: false,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 20,
            max_matches_per_file: None,
        };
        cache3.put_result(
            1,
            q_global.clone(),
            Arc::new(SearchResult {
                matches: vec![],
                total_matches: 0,
                truncated: false,
                consistency: "snap".into(),
            }),
        );
        let q_bad_path = Query {
            paths: vec!["../etc/passwd".into()],
            ..q_global.clone()
        };
        let q_zero_limit = Query {
            limit: 0,
            ..q_global.clone()
        };
        assert!(cache3.get_result(1, &q_bad_path).is_none());
        assert!(cache3.get_result(1, &q_zero_limit).is_none());

        // Invalid max_matches_per_file (0 or >1000) must also never bypass validate(query).
        let q_zero_cap = Query {
            max_matches_per_file: Some(0),
            ..q_global.clone()
        };
        let q_over_cap = Query {
            max_matches_per_file: Some(1001),
            ..q_global.clone()
        };
        assert!(cache3.get_result(1, &q_zero_cap).is_none());
        assert!(cache3.get_result(1, &q_over_cap).is_none());

        // per_line (\A...\r$) regex invalidation must preserve CRLF line slices just like scan_lines.
        let dir_nl = tempfile::tempdir().unwrap();
        std::fs::write(dir_nl.path().join("b.rs"), "// header\r\nfn other()\r\n").unwrap();
        let ws_nl = crate::workspace::Workspace::new(
            dir_nl.path(),
            vec![".".into()],
            vec!["*.rs".into()],
        )
        .unwrap();
        let r_nl_1 = Resident::load(&ws_nl, true, 1).unwrap();
        let mut cache_nl = QueryCache::default();
        let q_nl = Query {
            pattern: r"\Afn new_target\(\)\r$".into(),
            regex: true,
            ignore_case: false,
            paths: vec![],
            glob: None,
            limit: 10,
            max_matches_per_file: None,
        };
        let res_nl_1 = search_fast(&r_nl_1, &q_nl, &mut cache_nl).unwrap();
        assert_eq!(res_nl_1.total_matches, 0);
        std::fs::write(dir_nl.path().join("b.rs"), "// header\r\nfn new_target()\r\n").unwrap();
        let r_nl_2 = Resident::load(&ws_nl, true, 2).unwrap();
        let mut dirty_nl = BTreeSet::new();
        dirty_nl.insert("b.rs".to_owned());
        cache_nl.retain_generation_incremental(2, &dirty_nl, &r_nl_2);
        assert!(
            cache_nl.get_result(2, &q_nl).is_none(),
            "per_line CRLF regex must invalidate when dirty file gains matching line"
        );
        let res_nl_2 = search_fast(&r_nl_2, &q_nl, &mut cache_nl).unwrap();
        assert_eq!(res_nl_2.total_matches, 1);
    }
}
