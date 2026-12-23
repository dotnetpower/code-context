use crate::query::{
    brace_extension_suffixes, escape_dynamic_route_brackets, paths, scoped_extension_glob,
    simple_extension_suffix, trim_leading_dot_slash,
};
use crate::workspace::MAX_RESPONSE;
use crate::{Result, invalid};
use globset::{Glob, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileQuery {
    pub glob: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    200
}

#[derive(Debug, Serialize)]
pub struct FileResult {
    pub paths: Vec<String>,
    pub total_matches: usize,
    pub truncated: bool,
}

pub fn find<'a>(
    candidates: impl IntoIterator<Item = &'a str>,
    request: &FileQuery,
) -> Result<FileResult> {
    if request.glob.is_empty() || request.glob.len() > 1024 || !(1..=1000).contains(&request.limit)
    {
        return Err(
            invalid("nonempty filename/path glob <=1024 bytes and limit 1..1000 required").into(),
        );
    }
    let prefixes = paths(&request.paths)?;
    let normalized_glob = trim_leading_dot_slash(&request.glob);
    let ext_suffix = simple_extension_suffix(normalized_glob);
    let brace_suffixes = if ext_suffix.is_none() {
        brace_extension_suffixes(normalized_glob)
    } else {
        None
    };
    let scoped_ext = if ext_suffix.is_none() && brace_suffixes.is_none() {
        scoped_extension_glob(normalized_glob)
    } else {
        None
    };
    let glob = if ext_suffix.is_none() && brace_suffixes.is_none() && scoped_ext.is_none() {
        let mut builder = GlobSetBuilder::new();
        builder.add(Glob::new(normalized_glob)?);
        if let Some(escaped) = escape_dynamic_route_brackets(normalized_glob)
            && let Ok(route_glob) = Glob::new(&escaped)
        {
            builder.add(route_glob);
        }
        Some(builder.build()?)
    } else {
        None
    };
    if let Some(suffix) = ext_suffix {
        let mut matches: Vec<&'a str> = Vec::with_capacity(request.limit.min(256));
        for candidate in candidates {
            if !crate::query::path_matches_str(candidate, &prefixes) {
                continue;
            }
            if candidate.ends_with(suffix)
                || crate::document::matches_extension_case_insensitive(candidate, suffix)
            {
                matches.push(candidate);
            }
        }
        if !matches.windows(2).all(|w| w[0] < w[1]) {
            matches.sort_unstable();
            matches.dedup();
        }
        let total_matches = matches.len();
        let paths: Vec<String> = matches
            .into_iter()
            .take(request.limit)
            .map(String::from)
            .collect();
        let bound = 64
            + paths
                .iter()
                .map(|p| 2 + crate::context::string_bound(p))
                .sum::<usize>();
        let result = FileResult {
            paths,
            total_matches,
            truncated: total_matches > request.limit,
        };
        if bound > MAX_RESPONSE.saturating_sub(64)
            && serde_json::to_vec(&result)?.len() > MAX_RESPONSE
        {
            return Err(invalid(
                "file result exceeds response limit; narrow glob/paths or lower limit",
            )
            .into());
        }
        return Ok(result);
    }
    let is_fuzzy_eligible = normalized_glob.len() >= 2
        && !normalized_glob.contains(['*', '?', '[', ']', '{', '}', '/', '\\', '.']);
    const MAX_FUZZY_BACKUP: usize = 4_096;
    let mut fuzzy_backup: Vec<&'a str> = Vec::new();
    let mut matches: Vec<&'a str> = Vec::with_capacity(request.limit.min(256));
    for candidate in candidates {
        if !crate::query::path_matches_str(candidate, &prefixes) {
            continue;
        }
        let matched = if let Some(suffix) = ext_suffix {
            candidate.ends_with(suffix)
                || crate::document::matches_extension_case_insensitive(candidate, suffix)
        } else if let Some(suffixes) = &brace_suffixes {
            suffixes.iter().any(|s| {
                candidate.ends_with(s.as_str())
                    || crate::document::matches_extension_case_insensitive(candidate, s.as_str())
            })
        } else if let Some((dir_prefix, suffixes)) = &scoped_ext {
            candidate.starts_with(*dir_prefix)
                && candidate.as_bytes().get(dir_prefix.len()) == Some(&b'/')
                && suffixes.iter().any(|s| {
                    crate::query::ends_with_ignore_ascii_case(
                        &candidate[dir_prefix.len() + 1..],
                        s.as_str(),
                    )
                })
        } else {
            let path = Path::new(candidate);
            glob.as_ref().is_some_and(|g| {
                g.is_match(path) || path.file_name().is_some_and(|name| g.is_match(name))
            })
        };
        if matched {
            if !fuzzy_backup.is_empty() {
                fuzzy_backup.clear();
            }
            matches.push(candidate);
        } else if is_fuzzy_eligible && matches.is_empty() && fuzzy_backup.len() < MAX_FUZZY_BACKUP {
            fuzzy_backup.push(candidate);
        }
    }
    if matches.is_empty() && is_fuzzy_eligible {
        let stem_lower = normalized_glob.to_ascii_lowercase();
        let stem_alnum: String = stem_lower
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let stem_tokens: Vec<&str> = stem_lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect();
        matches = fuzzy_backup
            .into_iter()
            .filter(|candidate| {
                Path::new(candidate)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        let lower = name.to_ascii_lowercase();
                        if lower.contains(&stem_lower) {
                            return true;
                        }
                        if stem_alnum.len() >= 3 {
                            let name_alnum: String = lower
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric())
                                .collect();
                            if name_alnum.contains(&stem_alnum) {
                                return true;
                            }
                            if stem_tokens.len() >= 2 {
                                let mut cursor = name_alnum.as_str();
                                let mut all_found = true;
                                for &tok in &stem_tokens {
                                    if let Some(pos) = cursor.find(tok) {
                                        cursor = &cursor[pos + tok.len()..];
                                    } else {
                                        all_found = false;
                                        break;
                                    }
                                }
                                if all_found {
                                    return true;
                                }
                            }
                        }
                        false
                    })
            })
            .collect();
    }
    if !matches.windows(2).all(|w| w[0] < w[1]) {
        matches.sort_unstable();
        matches.dedup();
    }
    let total_matches = matches.len();
    let paths: Vec<String> = matches
        .into_iter()
        .take(request.limit)
        .map(String::from)
        .collect();
    let bound = 64
        + paths
            .iter()
            .map(|p| 2 + crate::context::string_bound(p))
            .sum::<usize>();
    let result = FileResult {
        paths,
        total_matches,
        truncated: total_matches > request.limit,
    };
    if bound > MAX_RESPONSE.saturating_sub(64) && serde_json::to_vec(&result)?.len() > MAX_RESPONSE
    {
        return Err(invalid(
            "file result exceeds response limit; narrow glob/paths or lower limit",
        )
        .into());
    }
    Ok(result)
}

/// Projects a cached `FileResult` to satisfy a narrower `FileQuery` (tighter `limit` or
/// subset `paths` on the same normalized glob) without rescanning the workspace document list.
#[must_use]
pub fn project_superset(
    cached_glob: &str,
    cached_paths: &[String],
    cached_limit: usize,
    cached: &FileResult,
    request: &FileQuery,
) -> Option<FileResult> {
    if request.glob.is_empty()
        || request.glob.len() > 1024
        || !(1..=1000).contains(&request.limit)
        || trim_leading_dot_slash(cached_glob) != trim_leading_dot_slash(&request.glob)
    {
        return None;
    }
    let cached_prefixes = paths(cached_paths).ok()?;
    let req_prefixes = paths(&request.paths).ok()?;
    let same_paths = cached_prefixes == req_prefixes;
    if same_paths {
        if cached_limit < request.limit && cached.truncated {
            return None;
        }
        let paths: Vec<String> = cached.paths.iter().take(request.limit).cloned().collect();
        let total_matches = cached.total_matches;
        return Some(FileResult {
            truncated: total_matches > request.limit,
            paths,
            total_matches,
        });
    }
    if cached.truncated {
        return None;
    }
    let normalized_glob = trim_leading_dot_slash(&request.glob);
    let is_fuzzy_eligible = normalized_glob.len() >= 2
        && !normalized_glob.contains(['*', '?', '[', ']', '{', '}', '/', '\\', '.']);
    if is_fuzzy_eligible {
        return None;
    }
    let covered = cached_prefixes.is_empty()
        || (!req_prefixes.is_empty()
            && req_prefixes
                .iter()
                .all(|req_p| cached_prefixes.iter().any(|c_p| req_p.starts_with(c_p))));
    if !covered {
        return None;
    }
    let filtered: Vec<&str> = cached
        .paths
        .iter()
        .map(String::as_str)
        .filter(|p| crate::query::path_matches_str(p, &req_prefixes))
        .collect();
    let total_matches = filtered.len();
    let projected_paths: Vec<String> = filtered
        .into_iter()
        .take(request.limit)
        .map(String::from)
        .collect();
    Some(FileResult {
        paths: projected_paths,
        total_matches,
        truncated: total_matches > request.limit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_superset_handles_limit_and_path_narrowing_safely() {
        let full = FileResult {
            paths: vec![
                "src/a.rs".into(),
                "src/sub/b.rs".into(),
                "src_other/d.rs".into(),
                "tests/c.rs".into(),
            ],
            total_matches: 4,
            truncated: false,
        };
        let narrowed = project_superset(
            "*.rs",
            &[],
            100,
            &full,
            &FileQuery {
                glob: "./*.rs".into(),
                paths: vec!["src".into()],
                limit: 1,
            },
        )
        .expect("non-truncated global files result must project to src/");
        assert_eq!(narrowed.paths, vec!["src/a.rs"]);
        assert_eq!(narrowed.total_matches, 2);
        assert!(narrowed.truncated);

        // Sibling directory sharing string prefix (`src_other`) is NOT covered by `src`.
        assert!(project_superset(
            "*.rs",
            &["src".into()],
            100,
            &full,
            &FileQuery {
                glob: "*.rs".into(),
                paths: vec!["src_other".into()],
                limit: 10,
            },
        )
        .is_none());

        // Scoped cache (`paths=["src"]`) must NEVER hijack a global query (`paths=[]`).
        assert!(project_superset(
            "*.rs",
            &["src".into()],
            100,
            &full,
            &FileQuery {
                glob: "*.rs".into(),
                paths: vec![],
                limit: 100,
            },
        )
        .is_none());

        // Plain-stem fuzzy-eligible globs decline path-narrowing projection so fuzzy fallback runs.
        assert!(project_superset(
            "query",
            &[],
            100,
            &full,
            &FileQuery {
                glob: "query".into(),
                paths: vec!["src".into()],
                limit: 10,
            },
        )
        .is_none());

        let truncated_full = FileResult {
            paths: vec!["src/a.rs".into(), "src/b.rs".into()],
            total_matches: 10,
            truncated: true,
        };
        // Narrowing paths on a truncated superset must decline projection.
        assert!(project_superset(
            "*.rs",
            &[],
            2,
            &truncated_full,
            &FileQuery {
                glob: "*.rs".into(),
                paths: vec!["src".into()],
                limit: 2,
            },
        )
        .is_none());
        // Tightening limit on identical paths of a truncated result is exact.
        let tighter = project_superset(
            "*.rs",
            &[],
            2,
            &truncated_full,
            &FileQuery {
                glob: "*.rs".into(),
                paths: vec![],
                limit: 1,
            },
        )
        .expect("tighter limit on identical paths must project");
        assert_eq!(tighter.paths, vec!["src/a.rs"]);
        assert_eq!(tighter.total_matches, 10);
        assert!(tighter.truncated);
    }
}
