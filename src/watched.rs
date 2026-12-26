use crate::catalog::Spec;
use crate::context::{ReadRequest, Snippet, assemble_trusted};
use crate::exclusion_policy;
use crate::incremental::{
    InventorySnapshot, Stamp, enforce_stamp_budget, inventory_snapshot, stamp,
    trim_stamps_to_source_budget,
};
use crate::policy::WORKER_STACK_BYTES;
use crate::query::{Query, QueryCache, search_fast_arc, search_profiled, search_profiled_mode};
use crate::resident::Resident;
use crate::{Result, invalid};
use globset::{Glob, GlobSetBuilder};
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, TrySendError, sync_channel},
};
use std::time::{Duration, Instant};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
const READ_HISTORY_MAX_ENTRIES: usize = 2048;
const READ_HISTORY_TTL: Duration = Duration::from_secs(900);
const READ_ELISION_ESCAPE_TTL: Duration = Duration::from_secs(60);
const INLINE_RECORD_ENVELOPE_RESERVE: usize = 1_000;
const SAFE_DELIVERED_BYTES: usize =
    crate::inline_budget::TARGET_BUDGET - INLINE_RECORD_ENVELOPE_RESERVE;

#[inline]
fn json_escaped_line_cost(line: &str) -> usize {
    let escapes = line
        .bytes()
        .filter(|&b| matches!(b, b'"' | b'\\' | b'\t' | b'\r' | b'\n' | 0..=0x1f))
        .count();
    line.len() + escapes + 4
}

/// Returns how many bytes a snippet consumes from `remaining_record_budget`:
/// only a full-snippet OVERLAP_READ collapses down to the ~420B elision stub;
/// partial overlaps keep their non-overlapping lines on the wire and deduct `item_bytes`.
#[inline]
fn record_budget_deduction(
    notice: Option<&str>,
    path_len: usize,
    start: usize,
    end: usize,
    item_bytes: usize,
) -> usize {
    let full_overlap = notice.is_some_and(|n| {
        n.contains(&format!("OVERLAP_READ: lines {start}..{end} already read"))
    });
    if full_overlap {
        420usize.saturating_add(path_len)
    } else {
        item_bytes
    }
}
const DEGRADED_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const READ_RECOVERY_DELAY: Duration = Duration::from_millis(8);
pub(crate) const IDLE_ROOT_TIMEOUT: Duration = Duration::from_secs(900);

/// Roots with sustained source lookups keep their cache longer, avoiding avoidable CACHE_MISS reloads.
pub(crate) fn lease_multiplier(lookups: u64) -> u32 {
    match lookups {
        0..50 => 1,
        50..200 => 2,
        200..500 => 4,
        _ => 8,
    }
}
const ROOT_RUNTIME_HEADROOM: usize = 160 * 1024 * 1024;
type MaintenanceResult = (u64, Result<InventorySnapshot>);

#[derive(Default, serde::Serialize)]
struct IoProfile {
    full_inventory_scans: u64,
    directory_inventory_scans: u64,
    full_source_verifications: u64,
    source_files_read: u64,
    source_bytes_read: u64,
    read_policy_rejections: u64,
    read_policy_compilations: u64,
    read_policy_cache_hits: u64,
    maintenance_noop_applies: u64,
}

pub struct Watched {
    pub spec: Spec,
    resident: Resident,
    watcher: RecommendedWatcher,
    watched_dirs: BTreeSet<std::path::PathBuf>,
    watched_dir_bytes: usize,
    watch_degraded: bool,
    events: Receiver<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
    stamps: BTreeMap<String, Stamp>,
    extra_files: BTreeMap<String, Stamp>,
    capped_files_count: usize,
    tier_trimmed_active: bool,
    last_reconcile: Instant,
    last_used: Instant,
    source_lookups: u64,
    blocked: Option<String>,
    last_update: Value,
    query_cache: QueryCache,
    last_profile: Value,
    maintenance_tx: std::sync::mpsc::SyncSender<MaintenanceResult>,
    maintenance_rx: Receiver<MaintenanceResult>,
    maintenance_active: Arc<AtomicBool>,
    mutation_epoch: u64,
    transparent_read_recoveries: u64,
    transparent_read_recovery_failures: u64,
    io_profile: IoProfile,
    cached_workspace: Option<(Spec, crate::workspace::Workspace)>,
    watcher_policy: Option<(Spec, crate::workspace::CandidatePolicy)>,
    read_policy: Option<(
        Spec,
        crate::workspace::Workspace,
        crate::workspace::CandidatePolicy,
    )>,
    active_caller_id: u64,
    active_inline_budget: usize,
    file_read_streaks: BTreeMap<(u64, String), (usize, usize, u32, Instant)>,
    recent_read_history: std::collections::VecDeque<(u64, String, String, usize, usize, Instant)>,
    recent_elided_spans: std::collections::VecDeque<(u64, String, String, usize, usize, Instant)>,
    freshness_notified_callers: BTreeSet<(u64, u64)>,
    files_cache: std::collections::VecDeque<FilesCacheEntry>,
    outline_cache: std::collections::VecDeque<OutlineCacheEntry>,
    single_range_read_streaks: BTreeMap<u64, u32>,
    batch_tip_notified_callers: BTreeSet<u64>,
    recent_grep_paths: BTreeMap<u64, (BTreeSet<String>, Instant)>,
    grep_read_tip_notified_callers: BTreeSet<u64>,
    wide_read_tip_notified_callers: BTreeSet<u64>,
    consecutive_noop_reconciles: u32,
}

type FilesCacheEntry = (u64, u64, String, Vec<String>, usize, Arc<crate::files::FileResult>);
type OutlineCacheEntry = (usize, [u8; 32], bool, Arc<Vec<crate::doc_outline::OutlineEntry>>);

impl Watched {
    fn effective_headroom(total_budget: usize) -> usize {
        if total_budget >= 512 * 1024 * 1024 {
            ROOT_RUNTIME_HEADROOM
        } else {
            (total_budget / 4).min(ROOT_RUNTIME_HEADROOM)
        }
    }

    pub(crate) fn budget_for_resident(required_bytes: usize) -> usize {
        if required_bytes == 0 {
            return ROOT_RUNTIME_HEADROOM;
        }
        if required_bytes >= 512 * 1024 * 1024 - ROOT_RUNTIME_HEADROOM {
            required_bytes.saturating_add(ROOT_RUNTIME_HEADROOM)
        } else {
            required_bytes
                .saturating_add(required_bytes.div_ceil(3))
                .max(4 * 1024 * 1024)
        }
    }

    pub fn new(spec: Spec) -> Result<Self> {
        Self::new_with_budget(spec, usize::MAX)
    }

    pub fn new_with_budget(spec: Spec, max_owned_bytes: usize) -> Result<Self> {
        Self::new_with_budget_and_tier_trim(spec, max_owned_bytes, false)
    }

    pub(crate) fn new_with_budget_and_tier_trim(
        spec: Spec,
        max_owned_bytes: usize,
        trim_tiers_for_budget: bool,
    ) -> Result<Self> {
        let workspace = spec.workspace()?;
        let mut inventory = workspace.files_limited_skip_oversized(&spec.policy)?;
        let resident_budget =
            max_owned_bytes.saturating_sub(Self::effective_headroom(max_owned_bytes));
        if trim_tiers_for_budget {
            let safe_source_ceiling = (resident_budget / 3).max(4 * 1024 * 1024) as u64;
            inventory.trim_to_source_budget(safe_source_ceiling);
        }
        let mut stamps = std::mem::take(&mut inventory.stamps);
        let extra_files = std::mem::take(&mut inventory.extra_files);
        let capped_files_count = inventory.capped_count;
        let watched_dirs = workspace.watch_directories_for(
            inventory
                .files
                .iter()
                .map(std::path::PathBuf::as_path)
                .chain(extra_files.keys().map(std::path::Path::new)),
            &spec.policy,
        )?;
        let (tx, events) = sync_channel(4096);
        let (maintenance_tx, maintenance_rx) = sync_channel(1);
        let overflow = Arc::new(AtomicBool::new(false));
        let flag = overflow.clone();
        let mut filter = GlobSetBuilder::new();
        for pattern in &spec.globs {
            filter.add(Glob::new(pattern)?);
        }
        let filter = filter.build()?;
        let mut exclude_filter = GlobSetBuilder::new();
        for pattern in workspace.effective_excludes() {
            exclude_filter.add(Glob::new(&pattern)?);
        }
        let exclude_filter = exclude_filter.build()?;
        let root = workspace.root.clone();
        let scopes_for_watcher = spec.scopes.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                // Do not let our own source reads fill the invalidation queue.
                if event.as_ref().is_ok_and(|event| {
                    matches!(
                        event.kind,
                        notify::EventKind::Access(_)
                            | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
                                notify::event::MetadataKind::AccessTime
                            ))
                    )
                }) {
                    return;
                }
                if let Ok(event) = &event
                    && !event.need_rescan()
                    && !event.paths.is_empty()
                    && !matches!(
                        event.kind,
                        notify::EventKind::Remove(
                            notify::event::RemoveKind::Folder
                                | notify::event::RemoveKind::Any
                                | notify::event::RemoveKind::Other
                        ) | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                    )
                    && !event.paths.iter().any(|path| {
                        path.is_dir()
                            || path
                                .file_name()
                                .is_some_and(|name| name == ".ignore" || name == ".gitignore")
                            || path.strip_prefix(&root).is_ok_and(|relative| {
                                if exclusion_policy::is_profile_marker_for_scopes(
                                    relative,
                                    &scopes_for_watcher,
                                ) {
                                    return true;
                                }
                                let is_excluded = relative
                                    .components()
                                    .any(|c| c.as_os_str().as_encoded_bytes().starts_with(b"."))
                                    || relative
                                        .ancestors()
                                        .filter(|a| !a.as_os_str().is_empty())
                                        .any(|a| {
                                            exclude_filter.is_match(a)
                                                || a.file_name()
                                                    .is_some_and(|n| exclude_filter.is_match(n))
                                        });
                                if is_excluded {
                                    return false;
                                }
                                filter.is_match(relative)
                                    || relative
                                        .file_name()
                                        .is_some_and(|name| filter.is_match(name))
                            })
                    })
                {
                    return;
                }
                if let Err(error) = tx.try_send(event) {
                    match error {
                        TrySendError::Full(_) => {
                            flag.store(true, Ordering::Release);
                        }
                        TrySendError::Disconnected(_) => {}
                    }
                }
            },
            Config::default(),
        )?;
        let mut active_watched_dirs = BTreeSet::new();
        let mut watch_degraded = false;
        for directory in watched_dirs {
            let absolute = workspace.root.join(&directory);
            match watcher.watch(&absolute, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    active_watched_dirs.insert(directory);
                }
                Err(error) if Self::is_missing_watch_target_error(&error, &absolute) => {}
                Err(error) if Self::is_watch_limit_error(&error) => {
                    eprintln!(
                        "CCTX_WATCH_LIMIT_DEGRADED root={}: {error}; falling back to periodic metadata reconciliation",
                        workspace.root.display()
                    );
                    watch_degraded = true;
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let watched_dirs = active_watched_dirs;
        // Install the inventory-derived watch plan before loading source bytes.
        let resident = Resident::load_with_inventory(
            &workspace,
            true,
            1,
            spec.policy.clone(),
            resident_budget,
            inventory,
        )?;
        stamps.retain(|path, _| resident.paths.contains_key(path.as_str()));
        let watcher_policy = crate::workspace::CandidatePolicy::compile(workspace.candidate_policy_key())
            .ok()
            .map(|policy| (spec.clone(), policy));
        let cached_workspace = Some((spec.clone(), workspace.clone()));
        let watched_dir_bytes = watched_dirs
            .iter()
            .map(|path| path.as_os_str().len() + 64)
            .sum::<usize>();
        let mut watched = Self {
            spec,
            resident,
            watcher,
            watched_dirs,
            watched_dir_bytes,
            watch_degraded,
            events,
            overflow,
            stamps,
            extra_files,
            capped_files_count,
            tier_trimmed_active: trim_tiers_for_budget,
            last_reconcile: Instant::now(),
            last_used: Instant::now(),
            source_lookups: 0,
            blocked: None,
            last_update: json!({}),
            query_cache: QueryCache::default(),
            last_profile: json!({}),
            maintenance_tx,
            maintenance_rx,
            maintenance_active: Arc::new(AtomicBool::new(false)),
            mutation_epoch: 0,
            transparent_read_recoveries: 0,
            transparent_read_recovery_failures: 0,
            io_profile: IoProfile {
                full_inventory_scans: 1,
                ..IoProfile::default()
            },
            cached_workspace,
            watcher_policy,
            read_policy: None,
            active_caller_id: 0,
            active_inline_budget: crate::inline_budget::TARGET_BUDGET,
            file_read_streaks: BTreeMap::new(),
            recent_read_history: std::collections::VecDeque::with_capacity(READ_HISTORY_MAX_ENTRIES),
            recent_elided_spans: std::collections::VecDeque::with_capacity(128),
            freshness_notified_callers: BTreeSet::new(),
            files_cache: std::collections::VecDeque::with_capacity(32),
            outline_cache: std::collections::VecDeque::with_capacity(64),
            single_range_read_streaks: BTreeMap::new(),
            batch_tip_notified_callers: BTreeSet::new(),
            recent_grep_paths: BTreeMap::new(),
            grep_read_tip_notified_callers: BTreeSet::new(),
            wide_read_tip_notified_callers: BTreeSet::new(),
            consecutive_noop_reconciles: 0,
        };
        let overflowed = watched.overflow.load(Ordering::Acquire);
        watched.synchronize(overflowed)?;
        Ok(watched)
    }

    pub(crate) fn idle_for(&self, max_age: Duration) -> bool {
        self.last_used.elapsed() > max_age.saturating_mul(lease_multiplier(self.source_lookups))
    }

    /// Headroom-aware idle eviction check: when daemon RAM usage is well below budget
    /// (`abundant_headroom`) and the configured lease is production-length (`>= 60s`),
    /// extends residency via `cache_governance::scaled_idle_lease_secs` up to 4h..8h so
    /// active workspaces are never prematurely evicted every 15m while memory sits idle.
    pub(crate) fn idle_for_with_headroom(&self, max_age: Duration, abundant_headroom: bool) -> bool {
        if !abundant_headroom || max_age < Duration::from_secs(60) {
            return self.idle_for(max_age);
        }
        let base_secs = max_age
            .as_secs()
            .saturating_mul(u64::from(lease_multiplier(self.source_lookups)))
            .max(14_400); // 4h floor under abundant RAM headroom (prevents 1h eviction churn)
        let max_secs = if self.source_lookups >= 50 {
            28_800 // 8h for busy roots under abundant RAM headroom
        } else {
            14_400 // 4h for warm roots under abundant RAM headroom
        };
        let effective_secs =
            crate::cache_governance::scaled_idle_lease_secs(base_secs, self.source_lookups, max_secs);
        self.last_used.elapsed() > Duration::from_secs(effective_secs)
    }

    pub fn idle_age(&self) -> Duration {
        self.last_used.elapsed()
    }

    pub(crate) fn restrict_admission(&mut self, total_budget: usize) -> usize {
        let previous = self.resident.max_owned_bytes;
        if total_budget > 0 {
            self.resident.max_owned_bytes =
                total_budget.saturating_sub(Self::effective_headroom(total_budget));
        } else {
            self.resident.max_owned_bytes = 0;
        }
        previous
    }

    pub(crate) fn restore_admission(&mut self, previous: usize) {
        self.resident.max_owned_bytes = previous;
    }

    pub fn query_cache_totals(&self) -> (u64, u64, u64) {
        self.query_cache.totals()
    }

    pub fn query_cache_active_entries(&self) -> u64 {
        self.query_cache.active_entries()
    }

    pub fn estimated_bytes(&self) -> usize {
        let extra_bytes = self
            .extra_files
            .keys()
            .map(|k| k.len() + std::mem::size_of::<Stamp>() + 64)
            .sum::<usize>();
        let stamp_bytes = self
            .resident
            .stats
            .path_bytes
            .saturating_add(self.stamps.len().saturating_mul(std::mem::size_of::<Stamp>() + 64))
            .saturating_add(extra_bytes);
        let cap_headroom =
            if self.resident.max_owned_bytes >= 512 * 1024 * 1024 - ROOT_RUNTIME_HEADROOM {
                ROOT_RUNTIME_HEADROOM
            } else {
                (self.resident.max_owned_bytes / 3).min(ROOT_RUNTIME_HEADROOM)
            };
        self.resident.stats.estimated_owned_bytes.saturating_add(
            cap_headroom.max(
                stamp_bytes
                    .saturating_add(self.watched_dir_bytes)
                    .saturating_add(self.query_cache.estimated_bytes()),
            ),
        )
    }

    pub fn release_caches(&mut self) {
        self.query_cache.clear_memory();
        self.cached_workspace = None;
        self.watcher_policy = None;
        self.read_policy = None;
        self.file_read_streaks.clear();
        self.recent_read_history.clear();
        self.recent_elided_spans.clear();
        self.files_cache.clear();
        self.outline_cache.clear();
        self.single_range_read_streaks.clear();
        self.batch_tip_notified_callers.clear();
        self.recent_grep_paths.clear();
        self.grep_read_tip_notified_callers.clear();
        self.wide_read_tip_notified_callers.clear();
    }

    fn cached_outline_for_doc(
        &mut self,
        doc_id: usize,
        is_md: bool,
    ) -> Arc<Vec<crate::doc_outline::OutlineEntry>> {
        let sha = self.resident.documents[doc_id].sha256;
        if let Some(hit) = self
            .outline_cache
            .iter()
            .find_map(|(id, h, md, entries)| (*id == doc_id && *h == sha && *md == is_md).then(|| entries.clone()))
        {
            return hit;
        }
        let entries = Arc::new(crate::doc_outline::extract_compact_outline(
            &self.resident.documents[doc_id].text,
            is_md,
            128,
        ));
        if self.outline_cache.len() >= 64 {
            self.outline_cache.pop_front();
        }
        self.outline_cache
            .push_back((doc_id, sha, is_md, entries.clone()));
        entries
    }

    fn is_watcher_candidate(&mut self, name: &str) -> Result<bool> {
        if self
            .watcher_policy
            .as_ref()
            .is_none_or(|(saved_spec, _)| saved_spec != &self.spec)
        {
            let ws = self.workspace()?.into_owned();
            let policy = crate::workspace::CandidatePolicy::compile(ws.candidate_policy_key())?;
            self.cached_workspace = Some((self.spec.clone(), ws));
            self.watcher_policy = Some((self.spec.clone(), policy));
        }
        let (_, policy) = self.watcher_policy.as_ref().expect("watcher policy");
        Ok(policy.candidate_path(name).unwrap_or(false))
    }

    fn profile_exclusions_changed(&mut self) -> Result<bool> {
        let ws = self.workspace()?.into_owned();
        let current_excludes = ws.effective_excludes();
        let changed = self
            .watcher_policy
            .as_ref()
            .is_none_or(|(saved_spec, policy)| {
                saved_spec != &self.spec || policy.key.excludes != current_excludes
            });
        if changed {
            let policy = crate::workspace::CandidatePolicy::compile(ws.candidate_policy_key())?;
            self.cached_workspace = Some((self.spec.clone(), ws));
            self.watcher_policy = Some((self.spec.clone(), policy));
            self.read_policy = None;
        }
        Ok(changed)
    }

    fn workspace(&self) -> Result<std::borrow::Cow<'_, crate::workspace::Workspace>> {
        if let Some((saved_spec, ws)) = &self.cached_workspace
            && saved_spec == &self.spec
        {
            return Ok(std::borrow::Cow::Borrowed(ws));
        }
        if let Some((saved_spec, ws, _)) = &self.read_policy
            && saved_spec == &self.spec
        {
            return Ok(std::borrow::Cow::Borrowed(ws));
        }
        Ok(std::borrow::Cow::Owned(self.spec.workspace()?))
    }

    fn is_missing_watch_target_error(error: &notify::Error, absolute: &Path) -> bool {
        !absolute.is_dir()
            || matches!(
                error.kind,
                notify::ErrorKind::PathNotFound | notify::ErrorKind::WatchNotFound
            )
            || matches!(
                &error.kind,
                notify::ErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound
            )
    }

    fn is_watch_limit_error(error: &notify::Error) -> bool {
        matches!(error.kind, notify::ErrorKind::MaxFilesWatch)
            || matches!(
                &error.kind,
                notify::ErrorKind::Io(io_err) if io_err.raw_os_error() == Some(28)
            )
    }

    fn record_affected_directory(
        root: &Path,
        directories: &mut BTreeMap<PathBuf, bool>,
        parent: &Path,
    ) {
        let mut current = parent;
        let mut missing_ancestor: Option<&Path> = None;
        while !current.as_os_str().is_empty() {
            if !root.join(current).is_dir() {
                missing_ancestor = Some(current);
                current = current.parent().unwrap_or(Path::new(""));
            } else {
                break;
            }
        }
        if let Some(missing) = missing_ancestor {
            directories.insert(missing.to_path_buf(), true);
        } else {
            directories.entry(parent.to_path_buf()).or_insert(false);
        }
    }

    fn unwatch_prefix(&mut self, prefix: &Path) {
        if prefix.as_os_str().is_empty() {
            return;
        }
        let matching: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|dir| !dir.as_os_str().is_empty() && dir.starts_with(prefix))
            .cloned()
            .collect();
        if matching.is_empty() {
            return;
        }
        for directory in matching {
            let _ = self.watcher.unwatch(&self.spec.root.join(&directory));
            self.watched_dirs.remove(&directory);
        }
        self.watched_dir_bytes = self
            .watched_dirs
            .iter()
            .map(|path| path.as_os_str().len() + 64)
            .sum::<usize>();
    }

    fn prune_deleted_watches(&mut self) {
        let missing: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|dir| !self.spec.root.join(dir).is_dir())
            .cloned()
            .collect();
        if missing.is_empty() {
            return;
        }
        for directory in missing {
            let _ = self.watcher.unwatch(&self.spec.root.join(&directory));
            self.watched_dirs.remove(&directory);
        }
        self.watched_dir_bytes = self
            .watched_dirs
            .iter()
            .map(|path| path.as_os_str().len() + 64)
            .sum::<usize>();
    }

    fn needs_watch_refresh(&self, workspace: &crate::workspace::Workspace) -> bool {
        if self.watch_degraded {
            return false;
        }
        self.watched_dirs
            .iter()
            .any(|dir| !workspace.root.join(dir).is_dir())
            || workspace.scopes.iter().any(|scope| {
                let scope_path = if scope == "." {
                    Path::new("")
                } else {
                    Path::new(scope)
                };
                !self.watched_dirs.contains(scope_path) && workspace.root.join(scope_path).is_dir()
            })
    }

    fn refresh_watch_directories<'a>(
        &mut self,
        workspace: &crate::workspace::Workspace,
        paths: impl IntoIterator<Item = &'a std::path::Path>,
    ) -> Result<()> {
        let mut desired = workspace.watch_directories_for(paths, &self.spec.policy)?;
        desired.retain(|directory| workspace.root.join(directory).is_dir());
        let mut added = Vec::new();
        let mut vanished = Vec::new();
        for directory in desired.difference(&self.watched_dirs) {
            let absolute = workspace.root.join(directory);
            match self.watcher.watch(&absolute, RecursiveMode::NonRecursive) {
                Ok(()) => added.push(directory.clone()),
                Err(error) if Self::is_missing_watch_target_error(&error, &absolute) => {
                    vanished.push(directory.clone());
                }
                Err(error) if Self::is_watch_limit_error(&error) => {
                    eprintln!(
                        "CCTX_WATCH_LIMIT_DEGRADED root={}: {error}; retaining {} watches and enabling periodic metadata scan",
                        workspace.root.display(),
                        self.watched_dirs.len() + added.len()
                    );
                    self.watch_degraded = true;
                    let mut retained = self.watched_dirs.clone();
                    for dir in added {
                        retained.insert(dir);
                    }
                    retained.retain(|dir| workspace.root.join(dir).is_dir());
                    self.watched_dir_bytes = retained
                        .iter()
                        .map(|path| path.as_os_str().len() + 64)
                        .sum::<usize>();
                    self.watched_dirs = retained;
                    return Ok(());
                }
                Err(error) => {
                    for added in added {
                        let _ = self.watcher.unwatch(&workspace.root.join(added));
                    }
                    return Err(error.into());
                }
            }
        }
        for directory in vanished {
            desired.remove(&directory);
        }
        let mut removed = Vec::new();
        for directory in self.watched_dirs.difference(&desired) {
            let absolute = workspace.root.join(directory);
            if let Err(error) = self.watcher.unwatch(&absolute)
                && !Self::is_missing_watch_target_error(&error, &absolute)
            {
                for removed in removed {
                    let _ = self
                        .watcher
                        .watch(&workspace.root.join(removed), RecursiveMode::NonRecursive);
                }
                for added in added {
                    let _ = self.watcher.unwatch(&workspace.root.join(added));
                }
                return Err(error.into());
            }
            removed.push(directory.clone());
        }
        self.watched_dir_bytes = desired
            .iter()
            .map(|path| path.as_os_str().len() + 64)
            .sum::<usize>();
        self.watched_dirs = desired;
        Ok(())
    }

    fn synchronize(&mut self, strict: bool) -> Result<()> {
        self.apply_maintenance()?;
        let verify_all =
            strict || self.overflow.swap(false, Ordering::AcqRel) || self.blocked.is_some();
        let mut iter = self.events.try_iter().take(4096).peekable();
        if !verify_all && iter.peek().is_none() {
            return Ok(());
        }
        let drained: Vec<_> = iter.collect();
        let mut changed: BTreeSet<String> = BTreeSet::new();
        let mut raw_file_events: Vec<(String, crate::watcher_coalesce::WatchEventKind)> =
            Vec::new();
        let mut directories = BTreeMap::new();
        let mut removed_watch_prefixes = Vec::new();
        let mut reconcile = verify_all || self.blocked.is_some();
        let mut watcher_rescan = false;
        for event in drained {
            let event = event.map_err(|e| invalid(format!("filesystem watcher failed: {e}")))?;
            if matches!(
                event.kind,
                notify::EventKind::Access(_)
                    | notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
                        notify::event::MetadataKind::AccessTime
                    ))
            ) {
                continue;
            }

            if event.need_rescan() {
                reconcile = true;
                watcher_rescan = true;
            }
            if matches!(
                event.kind,
                notify::EventKind::Modify(notify::event::ModifyKind::Name(
                    notify::event::RenameMode::From | notify::event::RenameMode::Any
                ))
            ) && event.paths.iter().any(|absolute| {
                absolute.strip_prefix(&self.spec.root).is_ok_and(|path| {
                    let normalized = crate::workspace::normalize(path);
                    let path = normalized.as_path();
                    self.watched_dirs.contains(path)
                })
            }) {
                reconcile = true;
            }
            for path in event.paths {
                if let Ok(path) = path.strip_prefix(&self.spec.root) {
                    let normalized = crate::workspace::normalize(path);
                    let path = normalized.as_path();
                    let name = path
                        .to_str()
                        .ok_or_else(|| invalid("non-UTF8 event path"))?;
                    if path
                        .file_name()
                        .is_some_and(|p| p == ".gitignore" || p == ".ignore")
                    {
                        reconcile = true;
                        continue;
                    }
                    if exclusion_policy::is_profile_marker_for_scopes(path, &self.spec.scopes)
                        && (!self.stamps.contains_key(name) || !self.spec.root.join(path).is_file())
                        && self.profile_exclusions_changed()?
                    {
                        reconcile = true;
                    }
                    if self.spec.root.join(path).is_dir() || self.watched_dirs.contains(path)
                    {
                        if matches!(
                            event.kind,
                            notify::EventKind::Remove(_)
                                | notify::EventKind::Modify(notify::event::ModifyKind::Name(
                                    notify::event::RenameMode::From
                                        | notify::event::RenameMode::Any
                                ))
                        ) {
                            removed_watch_prefixes.push(path.to_path_buf());
                        }
                        directories.insert(path.to_path_buf(), true);
                    } else if !self.stamps.contains_key(name) {
                        if crate::watcher_coalesce::is_editor_temp_noise(name)
                            || !self.is_watcher_candidate(name)?
                        {
                            continue;
                        }
                        let wkind = match event.kind {
                            notify::EventKind::Create(_) => {
                                crate::watcher_coalesce::WatchEventKind::Create
                            }
                            notify::EventKind::Remove(_) => {
                                crate::watcher_coalesce::WatchEventKind::Delete
                            }
                            _ => crate::watcher_coalesce::WatchEventKind::Modify,
                        };
                        raw_file_events.push((name.to_owned(), wkind));
                        Self::record_affected_directory(
                            &self.spec.root,
                            &mut directories,
                            path.parent().unwrap_or(Path::new("")),
                        );
                        changed.insert(name.into());
                    } else {
                        let wkind = match event.kind {
                            notify::EventKind::Create(_) => {
                                crate::watcher_coalesce::WatchEventKind::Create
                            }
                            notify::EventKind::Remove(_) => {
                                crate::watcher_coalesce::WatchEventKind::Delete
                            }
                            _ => crate::watcher_coalesce::WatchEventKind::Modify,
                        };
                        raw_file_events.push((name.to_owned(), wkind));
                        if !matches!(
                            event.kind,
                            notify::EventKind::Modify(
                                notify::event::ModifyKind::Data(_)
                                    | notify::event::ModifyKind::Metadata(_)
                            )
                        ) && !self.spec.root.join(path).is_file()
                        {
                            Self::record_affected_directory(
                                &self.spec.root,
                                &mut directories,
                                path.parent().unwrap_or(Path::new("")),
                            );
                        }
                        changed.insert(name.into());
                    }
                } else {
                    reconcile = true;
                }
            }
        }
        if !raw_file_events.is_empty() && !reconcile {
            let borrowed: Vec<(&str, crate::watcher_coalesce::WatchEventKind)> = raw_file_events
                .iter()
                .map(|(p, k)| (p.as_str(), *k))
                .collect();
            let coalesced = crate::watcher_coalesce::coalesce_path_events(&borrowed);
            changed.retain(|p| self.stamps.contains_key(p) || coalesced.contains_key(p));
        }
        if changed.is_empty() && directories.is_empty() && !reconcile {
            return Ok(());
        }
        for prefix in removed_watch_prefixes {
            self.unwatch_prefix(&prefix);
        }
        self.prune_deleted_watches();
        let workspace = self.workspace()?.into_owned();
        if !reconcile && !directories.is_empty() {
            return self.reconcile_directories(&directories, &changed);
        }
        if !reconcile && changed.iter().all(|name| self.stamps.contains_key(name)) {
            let mut previous = Vec::with_capacity(changed.len());
            let mut actual_changed = BTreeSet::new();
            for name in &changed {
                let target_path = workspace.root.join(name);
                let mut current_stamp = stamp(&target_path);
                if current_stamp.as_ref().is_ok_and(|s| s.length == 0)
                    && self.stamps.get(name).is_some_and(|old| old.length > 0)
                {
                    let settle_ms =
                        crate::perf_scheduler::adaptive_debounce_ms(changed.len(), 2, 12);
                    std::thread::sleep(Duration::from_millis(settle_ms));
                    current_stamp = stamp(&target_path);
                }
                match current_stamp {
                    Ok(stamp) => {
                        let old = self
                            .stamps
                            .insert(name.clone(), stamp.clone())
                            .expect("known stamp exists");
                        if verify_all || old != stamp {
                            actual_changed.insert(name.clone());
                        }
                        previous.push((name.clone(), old));
                    }
                    Err(error) => {
                        for (name, old) in previous.drain(..) {
                            self.stamps.insert(name, old);
                        }
                        if workspace.root.join(name).exists() {
                            return Err(error);
                        }
                        for candidate in &changed {
                            if !workspace.root.join(candidate).is_file() {
                                Self::record_affected_directory(
                                    &workspace.root,
                                    &mut directories,
                                    Path::new(candidate).parent().unwrap_or(Path::new("")),
                                );
                            }
                        }
                        return self.reconcile_directories(&directories, &changed);
                    }
                }
            }
            if !reconcile {
                if actual_changed.is_empty() {
                    self.blocked = None;
                    return Ok(());
                }
                match self
                    .resident
                    .update(&workspace, &actual_changed, &self.stamps, verify_all)
                {
                    Ok(update) => {
                        let max_file = self.spec.policy.max_file_bytes as u64;
                        let max_files = self.spec.policy.max_files;
                        for (path, s) in &self.stamps {
                            if !self.resident.paths.contains_key(path.as_str())
                                && s.length > max_file
                                && self.extra_files.len() < max_files
                            {
                                self.extra_files.insert(path.clone(), s.clone());
                            }
                        }
                        self.stamps
                            .retain(|path, _| self.resident.paths.contains_key(path.as_str()));
                        self.record_update(update);
                        self.query_cache.retain_generation_incremental(
                            self.resident.stats.generation,
                            &actual_changed,
                            &self.resident,
                        );
                        self.consecutive_noop_reconciles = 0;
                        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
                        self.blocked = None;
                        return Ok(());
                    }
                    Err(error) => {
                        for (name, old) in previous {
                            self.stamps.insert(name, old);
                        }
                        return Err(error);
                    }
                }
            }
        }
        self.io_profile.full_inventory_scans += 1;
        let snapshot = inventory_snapshot(&workspace, &self.spec.policy)?;
        let mut current = snapshot.stamps;
        self.extra_files = snapshot.extra_files;
        self.capped_files_count = snapshot.capped_count;
        if self.tier_trimmed_active && self.resident.max_owned_bytes < usize::MAX {
            let safe_ceiling = (self.resident.max_owned_bytes / 3).max(4 * 1024 * 1024) as u64;
            let trimmed = trim_stamps_to_source_budget(
                &mut current,
                &mut self.extra_files,
                safe_ceiling,
                self.spec.policy.max_files,
            );
            if trimmed > 0 {
                self.capped_files_count = self.capped_files_count.saturating_add(trimmed);
            } else {
                self.tier_trimmed_active = false;
            }
        }
        if let Some((_, cached_policy)) = &self.watcher_policy
            && workspace.candidate_policy_key() != cached_policy.key
        {
            self.watcher_policy = None;
        }
        if let Some((_, _, cached_policy)) = &self.read_policy
            && workspace.candidate_policy_key() != cached_policy.key
        {
            self.read_policy = None;
        }
        let mut need_watch_refresh = self.needs_watch_refresh(&workspace);
        for (path, stamp) in &current {
            match self.stamps.get(path) {
                Some(old) if old == stamp => {}
                Some(_) => {
                    changed.insert(path.clone());
                }
                None => {
                    if let Some(parent) = Path::new(path).parent()
                        && !self.watched_dirs.contains(parent)
                    {
                        need_watch_refresh = true;
                    }
                    changed.insert(path.clone());
                }
            }
        }
        for path in self.stamps.keys() {
            if !current.contains_key(path) {
                need_watch_refresh = true;
                changed.insert(path.clone());
            }
        }
        if need_watch_refresh {
            let watch_paths: Vec<PathBuf> = current
                .keys()
                .chain(self.extra_files.keys())
                .map(PathBuf::from)
                .collect();
            self.refresh_watch_directories(&workspace, watch_paths.iter().map(PathBuf::as_path))?;
        }
        // Unchanged files are not reopened except for an explicit strict barrier.
        let update = match self
            .resident
            .update(&workspace, &changed, &current, verify_all || watcher_rescan)
        {
            Ok(update) => update,
            Err(error)
                if self.resident.max_owned_bytes < usize::MAX
                    && error
                        .to_string()
                        .contains("staged update exceeds resident admission peak") =>
            {
                let safe_ceiling = (self.resident.max_owned_bytes / 3).max(4 * 1024 * 1024) as u64;
                let trimmed = trim_stamps_to_source_budget(
                    &mut current,
                    &mut self.extra_files,
                    safe_ceiling,
                    self.spec.policy.max_files,
                );
                if trimmed == 0 {
                    return Err(error);
                }
                self.tier_trimmed_active = true;
                self.capped_files_count = self.capped_files_count.saturating_add(trimmed);
                for path in self.stamps.keys() {
                    if !current.contains_key(path) {
                        changed.insert(path.clone());
                    }
                }
                self.resident
                    .update(&workspace, &changed, &current, verify_all || watcher_rescan)?
            }
            Err(error) => return Err(error),
        };
        current.retain(|path, _| self.resident.paths.contains_key(path.as_str()));
        self.record_update(update);
        self.query_cache.retain_generation_incremental(
            self.resident.stats.generation,
            &changed,
            &self.resident,
        );
        self.stamps = current;
        if !changed.is_empty() {
            self.consecutive_noop_reconciles = 0;
            self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        }
        self.last_reconcile = Instant::now();
        self.blocked = None;
        Ok(())
    }

    pub fn maintenance_tick(&mut self) -> Result<()> {
        if self.blocked.is_none() {
            self.synchronize_or_block(false)?;
        } else {
            self.apply_maintenance()?;
        }
        self.schedule_maintenance();
        Ok(())
    }

    fn record_update(&mut self, update: Value) {
        self.io_profile.source_files_read += update["source_files_read"]
            .as_u64()
            .expect("incremental update read count");
        self.io_profile.source_bytes_read += update["source_bytes_read"]
            .as_u64()
            .expect("incremental update read bytes");
        self.io_profile.full_source_verifications +=
            u64::from(update["verified_all_source"] == true);
        self.last_update = update;
    }

    fn reconcile_directories(
        &mut self,
        directories: &BTreeMap<PathBuf, bool>,
        forced: &BTreeSet<String>,
    ) -> Result<()> {
        self.prune_deleted_watches();
        let workspace = self.workspace()?.into_owned();
        let mut current = self.stamps.clone();
        for (directory, recursive) in directories {
            if !directory.as_os_str().is_empty()
                && crate::workspace::safe_relative(directory).is_err()
            {
                continue;
            }
            let directory = crate::workspace::normalize(directory);
            current.retain(|name, _| {
                let path = Path::new(name);
                if *recursive {
                    !path.starts_with(&directory)
                } else {
                    path.parent().unwrap_or(Path::new("")) != directory
                }
            });
            self.extra_files.retain(|name, _| {
                let path = Path::new(name);
                if *recursive {
                    !path.starts_with(&directory)
                } else {
                    path.parent().unwrap_or(Path::new("")) != directory
                }
            });
            if !workspace.root.join(&directory).is_dir() {
                continue;
            }
            let mut targets = BTreeSet::new();
            for scope in &workspace.scopes {
                let scope_path = if scope == "." {
                    Path::new("")
                } else {
                    Path::new(scope)
                };
                if directory.starts_with(scope_path) {
                    targets.insert(if directory.as_os_str().is_empty() {
                        ".".into()
                    } else {
                        directory.to_string_lossy().into_owned()
                    });
                } else if *recursive && scope_path.starts_with(&directory) {
                    targets.insert(scope.clone());
                }
            }
            if targets.is_empty() {
                continue;
            }
            self.io_profile.directory_inventory_scans += 1;
            let inventory = workspace.files_limited_at_skip_oversized(
                &self.spec.policy,
                &targets.into_iter().collect::<Vec<_>>(),
                !recursive,
            )?;
            for (name, metadata) in inventory.stamps {
                current.insert(name, metadata);
            }
            for (name, metadata) in inventory.extra_files {
                self.extra_files.insert(name, metadata);
            }
        }
        let capped_delta = enforce_stamp_budget(&mut current, &mut self.extra_files, &self.spec.policy);
        self.capped_files_count = self
            .extra_files
            .values()
            .filter(|s| s.length <= self.spec.policy.max_file_bytes as u64)
            .count()
            .max(capped_delta);
        if let Some((_, cached_policy)) = &self.watcher_policy
            && workspace.candidate_policy_key() != cached_policy.key
        {
            self.watcher_policy = None;
        }
        if let Some((_, _, cached_policy)) = &self.read_policy
            && workspace.candidate_policy_key() != cached_policy.key
        {
            self.read_policy = None;
        }
        let mut changed = forced.clone();
        let mut need_watch_refresh = self.needs_watch_refresh(&workspace);
        for (name, metadata) in &current {
            match self.stamps.get(name) {
                Some(old) if old == metadata => {}
                Some(_) => {
                    changed.insert(name.clone());
                }
                None => {
                    if let Some(parent) = Path::new(name).parent()
                        && !self.watched_dirs.contains(parent)
                    {
                        need_watch_refresh = true;
                    }
                    changed.insert(name.clone());
                }
            }
        }
        for name in self.stamps.keys() {
            if !current.contains_key(name) {
                need_watch_refresh = true;
                changed.insert(name.clone());
            }
        }
        if need_watch_refresh {
            self.refresh_watch_directories(&workspace, current.keys().map(Path::new))?;
        }
        let update = self
            .resident
            .update(&workspace, &changed, &current, false)?;
        current.retain(|path, _| self.resident.paths.contains_key(path.as_str()));
        self.record_update(update);
        self.query_cache.retain_generation_incremental(
            self.resident.stats.generation,
            &changed,
            &self.resident,
        );
        self.stamps = current;
        if !changed.is_empty() {
            self.consecutive_noop_reconciles = 0;
            self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        }
        self.blocked = None;
        Ok(())
    }

    pub fn schedule_maintenance(&mut self) {
        let interval = if self.watch_degraded {
            DEGRADED_RECONCILE_INTERVAL
        } else {
            // Exponential backoff on consecutive no-op full scans while watcher events stay live.
            // Large repos (>=2,000 files) start at 120s -> 240s -> 480s -> 600s, slashing
            // redundant background disk stat I/O by ~85% without sacrificing freshness.
            let base = if self.resident.documents.len() >= 2_000 {
                RECONCILE_INTERVAL.saturating_mul(2)
            } else {
                RECONCILE_INTERVAL
            };
            let cap = if self.resident.documents.len() >= 2_000 {
                Duration::from_secs(600)
            } else {
                Duration::from_secs(300)
            };
            let shift = self.consecutive_noop_reconciles.min(3);
            base.saturating_mul(1u32 << shift).min(cap)
        };
        if self.last_reconcile.elapsed() < interval
            || self.maintenance_active.swap(true, Ordering::AcqRel)
        {
            return;
        }
        self.last_reconcile = Instant::now();
        self.io_profile.full_inventory_scans += 1;
        let spec = self.spec.clone();
        let cached_ws = self.workspace().ok().map(std::borrow::Cow::into_owned);
        let sender = self.maintenance_tx.clone();
        let active = self.maintenance_active.clone();
        let epoch = self.mutation_epoch;
        if let Err(error) = std::thread::Builder::new()
            .name("cctx-maintenance".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let policy = spec.policy.clone();
                let result = match cached_ws {
                    Some(workspace) => Ok(workspace),
                    None => spec.workspace(),
                }
                .and_then(|workspace| inventory_snapshot(&workspace, &policy));
                let _ = sender.try_send((epoch, result));
                active.store(false, Ordering::Release);
            })
        {
            self.maintenance_active.store(false, Ordering::Release);
            self.blocked = Some(format!("failed to spawn maintenance worker: {error}"));
        }
    }

    fn apply_maintenance(&mut self) -> Result<()> {
        while let Ok((epoch, result)) = self.maintenance_rx.try_recv() {
            let started=Instant::now();
            if epoch != self.mutation_epoch {
                continue;
            }
            let snapshot = match result {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.prune_deleted_watches();
                    self.blocked = Some(error.to_string());
                    return Err(error);
                }
            };
            let mut current = snapshot.stamps;
            self.extra_files = snapshot.extra_files;
            self.capped_files_count = snapshot.capped_count;
            if self.tier_trimmed_active && self.resident.max_owned_bytes < usize::MAX {
                let safe_ceiling = (self.resident.max_owned_bytes / 3).max(4 * 1024 * 1024) as u64;
                let trimmed = trim_stamps_to_source_budget(
                    &mut current,
                    &mut self.extra_files,
                    safe_ceiling,
                    self.spec.policy.max_files,
                );
                if trimmed > 0 {
                    self.capped_files_count = self.capped_files_count.saturating_add(trimmed);
                } else {
                    self.tier_trimmed_active = false;
                }
            }
            self.prune_deleted_watches();
            if current==self.stamps {
                let workspace = self.workspace()?.into_owned();
                if self.needs_watch_refresh(&workspace) {
                    self.refresh_watch_directories(
                        &workspace,
                        current.keys().map(std::path::Path::new),
                    )?;
                }
                self.io_profile.maintenance_noop_applies+=1;
                self.consecutive_noop_reconciles = self.consecutive_noop_reconciles.saturating_add(1);
                self.record_update(self.resident.unchanged_update(started));
                self.blocked=None;
                continue;
            }
            let workspace = self.workspace()?.into_owned();
            let mut changed = BTreeSet::new();
            let mut need_watch_refresh = self.needs_watch_refresh(&workspace);
            for (path, stamp) in &current {
                match self.stamps.get(path) {
                    Some(old) if old == stamp => {}
                    Some(_) => {
                        changed.insert(path.clone());
                    }
                    None => {
                        if let Some(parent) = Path::new(path).parent()
                            && !self.watched_dirs.contains(parent)
                        {
                            need_watch_refresh = true;
                        }
                        changed.insert(path.clone());
                    }
                }
            }
            for path in self.stamps.keys() {
                if !current.contains_key(path) {
                    need_watch_refresh = true;
                    changed.insert(path.clone());
                }
            }
            if need_watch_refresh {
                let watch_paths: Vec<PathBuf> = current
                    .keys()
                    .chain(self.extra_files.keys())
                    .map(PathBuf::from)
                    .collect();
                self.refresh_watch_directories(
                    &workspace,
                    watch_paths.iter().map(PathBuf::as_path),
                )?;
            }
            let update = match self
                .resident
                .update(&workspace, &changed, &current, false)
            {
                Ok(update) => update,
                Err(error)
                    if self.resident.max_owned_bytes < usize::MAX
                        && error
                            .to_string()
                            .contains("staged update exceeds resident admission peak") =>
                {
                    let safe_ceiling =
                        (self.resident.max_owned_bytes / 3).max(4 * 1024 * 1024) as u64;
                    let trimmed = trim_stamps_to_source_budget(
                        &mut current,
                        &mut self.extra_files,
                        safe_ceiling,
                        self.spec.policy.max_files,
                    );
                    if trimmed == 0 {
                        return Err(error);
                    }
                    self.tier_trimmed_active = true;
                    self.capped_files_count = self.capped_files_count.saturating_add(trimmed);
                    for path in self.stamps.keys() {
                        if !current.contains_key(path) {
                            changed.insert(path.clone());
                        }
                    }
                    self.resident.update(&workspace, &changed, &current, false)?
                }
                Err(error) => return Err(error),
            };
            current.retain(|path, _| self.resident.paths.contains_key(path.as_str()));
            self.record_update(update);
            self.query_cache.retain_generation_incremental(
                self.resident.stats.generation,
                &changed,
                &self.resident,
            );
            self.stamps = current;
            if !changed.is_empty() {
                self.consecutive_noop_reconciles = 0;
                self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
            }
            self.blocked = None;
        }
        Ok(())
    }

    pub fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.call_with_mode(name, arguments, false)
    }

    fn freshness_ref<'a>(&self, returned_file_check: &'a str, regex_hint: bool) -> FreshnessRef<'a> {
        const BASE_NOTICE: &str = "Verify recent edits with code_read or a host policy-aware live disk read; use code_sync before claiming absence.";
        const REGEX_NOTICE: &str = "Verify recent edits with code_read or a host policy-aware live disk read; use code_sync before claiming absence. (Pattern contains regex syntax with regex=false; set regex=true if a regular expression was intended.)";
        const CAPPED_NOTICE: &str = "Verify recent edits with code_read or a host policy-aware live disk read; lower-priority data/doc files were capped by inventory budget (code_files and code_read still cover them; do not claim workspace-wide absence across capped files).";
        FreshnessRef {
            basis: "watcher_snapshot",
            generation: self.resident.stats.generation,
            returned_file_check,
            full_disk_verified: false,
            notice: if regex_hint {
                REGEX_NOTICE
            } else if self.capped_files_count > 0 {
                CAPPED_NOTICE
            } else {
                BASE_NOTICE
            },
            inventory_capped_files: self.capped_files_count,
        }
    }

    /// Emits the full `BASE_NOTICE` on a caller's first compact call per snapshot generation
    /// (preserving all contract expectations) and shortens subsequent repeat calls in the
    /// same session to `"ok"` (~30 tokens saved per call × history re-reads).
    fn freshness_ref_compact<'a>(
        &mut self,
        returned_file_check: &'a str,
        regex_hint: bool,
        compact: bool,
    ) -> FreshnessRef<'a> {
        const COMPACT_BASE_NOTICE: &str =
            "Verify edits w/ live disk read; code_sync before absence.";
        let mut f = self.freshness_ref(returned_file_check, regex_hint);
        if compact && !regex_hint && self.capped_files_count == 0 {
            if self.active_caller_id != 0 {
                let key = (self.active_caller_id, self.resident.stats.generation);
                if self.freshness_notified_callers.contains(&key) {
                    f.notice = "ok";
                } else {
                    if self.freshness_notified_callers.len() >= 256 {
                        self.freshness_notified_callers.clear();
                    }
                    self.freshness_notified_callers.insert(key);
                    f.notice = COMPACT_BASE_NOTICE;
                }
            } else {
                f.notice = COMPACT_BASE_NOTICE;
            }
        }
        f
    }

    pub(crate) fn set_caller_id(&mut self, caller_id: u64) {
        self.active_caller_id = caller_id;
    }

    pub(crate) fn set_inline_budget(&mut self, budget: Option<usize>) {
        self.active_inline_budget = budget
            .unwrap_or(crate::inline_budget::TARGET_BUDGET)
            .min(crate::inline_budget::MAX_CLIENT_INLINE_BUDGET);
    }

    #[inline]
    fn safe_inline_record_budget(&self) -> usize {
        self.active_inline_budget
            .saturating_sub(INLINE_RECORD_ENVELOPE_RESERVE)
            .clamp(512, SAFE_DELIVERED_BYTES)
    }

    pub(crate) fn call_raw_json(
        &mut self,
        name: &str,
        arguments: &mut Value,
        compact: bool,
        envelope_root: Option<&Path>,
    ) -> Result<Option<Box<serde_json::value::RawValue>>> {
        if !matches!(name, "code_files" | "code_grep" | "code_context" | "code_read") {
            return Ok(None);
        }
        self.last_used = Instant::now();
        self.source_lookups = self.source_lookups.saturating_add(1);
        self.synchronize_or_block(false)?;
        self.normalize_root_prefixed_arguments(arguments);
        match name {
            "code_files" => {
                let mut request: crate::files::FileQuery =
                    serde::Deserialize::deserialize(&*arguments)?;
                if compact {
                    request.limit = request.limit.clamp(1, 1000);
                }
                self.filter_multi_search_paths(&mut request.paths);
                self.check_explicit_search_targets(&request.paths, Some(&request.glob))?;
                let snap_gen = self.resident.stats.generation;
                let mut_epoch = self.mutation_epoch;
                let cached_files = self
                    .files_cache
                    .iter()
                    .find_map(|(g, ep, glob, paths, lim, res)| {
                        (*g == snap_gen
                            && *ep == mut_epoch
                            && *glob == request.glob
                            && *paths == request.paths
                            && *lim == request.limit)
                            .then(|| res.clone())
                    })
                    .or_else(|| {
                        self.files_cache
                            .iter()
                            .rev()
                            .find_map(|(g, ep, glob, paths, lim, res)| {
                                (*g == snap_gen && *ep == mut_epoch)
                                    .then(|| {
                                        crate::files::project_superset(
                                            glob, paths, *lim, res, &request,
                                        )
                                        .map(Arc::new)
                                    })
                                    .flatten()
                            })
                    });
                let result = if let Some(hit) = cached_files {
                    hit
                } else {
                    let computed = Arc::new(
                        if self.extra_files.is_empty() && self.resident.ids_are_path_sorted {
                            crate::files::find(
                                self.resident.documents.iter().map(|d| d.path.as_ref()),
                                &request,
                            )?
                        } else {
                            crate::files::find(
                                self.resident
                                    .paths
                                    .keys()
                                    .map(|p| p.as_ref())
                                    .chain(self.extra_files.keys().map(String::as_str)),
                                &request,
                            )?
                        },
                    );
                    if self.files_cache.len() >= 64 {
                        self.files_cache.pop_front();
                    }
                    self.files_cache.push_back((
                        snap_gen,
                        mut_epoch,
                        request.glob.clone(),
                        request.paths.clone(),
                        request.limit,
                        computed.clone(),
                    ));
                    computed
                };
                self.check_search_paths(result.paths.iter().map(String::as_str))?;
                #[derive(serde::Serialize)]
                struct WireFiles<'a> {
                    paths: &'a [String],
                    total_matches: usize,
                    truncated: bool,
                    freshness: FreshnessRef<'a>,
                }
                let freshness = self.freshness_ref_compact("metadata", false, compact);
                let payload = WireFiles {
                    paths: &result.paths,
                    total_matches: result.total_matches,
                    truncated: result.truncated,
                    freshness,
                };
                Ok(Some(serialize_wire_json(
                    &payload,
                    envelope_root,
                    256 + result.paths.len() * 48,
                )?))
            }
            "code_grep" => {
                let mut query: Query = serde::Deserialize::deserialize(&*arguments)?;
                if compact {
                    query.limit = query.limit.clamp(1, 1000);
                    if let Some(m) = query.max_matches_per_file {
                        query.max_matches_per_file = Some(m.clamp(1, 64));
                    }
                }
                self.filter_multi_search_paths(&mut query.paths);
                self.check_explicit_search_targets(&query.paths, query.glob.as_deref())?;
                let mut budget_narrowed = false;
                let result = match search_fast_arc(&self.resident, &query, &mut self.query_cache) {
                    Ok(res) => res,
                    Err(err) if compact && crate::context::is_response_budget(err.as_ref()) => {
                        budget_narrowed = true;
                        let mut narrowed = query.clone();
                        narrowed.limit = narrowed.limit.min(40);
                        narrowed.max_matches_per_file =
                            Some(narrowed.max_matches_per_file.unwrap_or(2).min(2));
                        match search_fast_arc(&self.resident, &narrowed, &mut self.query_cache) {
                            Ok(res) => res,
                            Err(err2) if crate::context::is_response_budget(err2.as_ref()) => {
                                narrowed.limit = narrowed.limit.min(16);
                                narrowed.max_matches_per_file = Some(1);
                                match search_fast_arc(&self.resident, &narrowed, &mut self.query_cache) {
                                    Ok(res) => res,
                                    Err(err3) if crate::context::is_response_budget(err3.as_ref()) => {
                                        narrowed.limit = narrowed.limit.min(6);
                                        narrowed.max_matches_per_file = Some(1);
                                        search_fast_arc(&self.resident, &narrowed, &mut self.query_cache)?
                                    }
                                    Err(err3) => return Err(err3),
                                }
                            }
                            Err(err2) => return Err(err2),
                        }
                    }
                    Err(err) => return Err(err),
                };
                self.check_search_paths(result.matches.iter().map(|hit| hit.path.as_str()))?;
                self.record_grep_paths(result.matches.iter().map(|hit| hit.path.as_str()));
                let regex_hint = result.total_matches == 0
                    && looks_like_unintended_literal_regex(&query.pattern, query.regex);
                let freshness = self.freshness_ref_compact("metadata", regex_hint, compact);
                if compact {
                    #[derive(serde::Serialize)]
                    struct WireCompactGrepHit<'a> {
                        path: &'a str,
                        line: usize,
                        text: std::borrow::Cow<'a, str>,
                    }
                    #[derive(serde::Serialize)]
                    struct WireCompactGrep<'a> {
                        matches: Vec<WireCompactGrepHit<'a>>,
                        total_matches: usize,
                        truncated: bool,
                        freshness: FreshnessRef<'a>,
                    }
                    let matches = result
                        .matches
                        .iter()
                        .map(|hit| {
                            let text = truncate_grep_line_centered(
                                hit.text.as_str(),
                                &query.pattern,
                                query.regex,
                                query.ignore_case,
                                240,
                            );
                            WireCompactGrepHit {
                                path: hit.path.as_str(),
                                line: hit.line,
                                text,
                            }
                        })
                        .collect();
                    let payload = WireCompactGrep {
                        matches,
                        total_matches: result.total_matches,
                        truncated: result.truncated || budget_narrowed,
                        freshness,
                    };
                    return Ok(Some(serialize_wire_json(
                        &payload,
                        envelope_root,
                        384 + result.matches.len() * 128,
                    )?));
                }
                #[derive(serde::Serialize)]
                struct WireFullGrep<'a> {
                    matches: &'a [crate::search::Hit],
                    total_matches: usize,
                    truncated: bool,
                    consistency: &'a str,
                    freshness: FreshnessRef<'a>,
                }
                let payload = WireFullGrep {
                    matches: &result.matches,
                    total_matches: result.total_matches,
                    truncated: result.truncated,
                    consistency: &result.consistency,
                    freshness,
                };
                Ok(Some(serialize_wire_json(
                    &payload,
                    envelope_root,
                    384 + result.matches.len() * 128,
                )?))
            }
            "code_context" => {
                if !arguments.is_object() {
                    return Err(invalid("arguments must be an object").into());
                }
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ContextWireArgs {
                    #[serde(default)]
                    pattern: String,
                    #[serde(default)]
                    patterns: Vec<String>,
                    #[serde(default)]
                    regex: bool,
                    #[serde(default)]
                    ignore_case: bool,
                    #[serde(default)]
                    paths: Vec<String>,
                    #[serde(default)]
                    glob: Option<String>,
                    limit: Option<usize>,
                    max_matches_per_file: Option<usize>,
                    radius: Option<usize>,
                }
                let parsed: ContextWireArgs = serde::Deserialize::deserialize(&*arguments)?;
                let mut batch_patterns: Vec<String> = Vec::new();
                if !parsed.pattern.is_empty() {
                    batch_patterns.push(parsed.pattern);
                }
                for p in parsed.patterns {
                    if !p.is_empty() && !batch_patterns.contains(&p) {
                        batch_patterns.push(p);
                    }
                    if batch_patterns.len() >= 8 {
                        break;
                    }
                }
                if batch_patterns.is_empty() {
                    return Err(invalid("pattern or patterns must be non-empty").into());
                }
                let mut radius = parsed.radius.unwrap_or(3);
                let (limit, max_matches_per_file) = match parsed.limit {
                    Some(explicit_limit) => (explicit_limit, parsed.max_matches_per_file),
                    None => (20, Some(parsed.max_matches_per_file.unwrap_or(5))),
                };
                let mut query = Query {
                    pattern: batch_patterns[0].clone(),
                    regex: parsed.regex,
                    ignore_case: parsed.ignore_case,
                    paths: parsed.paths,
                    glob: parsed.glob,
                    limit,
                    max_matches_per_file,
                };
                if compact {
                    radius = radius.min(100);
                    query.limit = query.limit.clamp(1, 64);
                    if let Some(m) = query.max_matches_per_file {
                        query.max_matches_per_file = Some(m.clamp(1, 64));
                    }
                } else if radius > 100 || query.limit > 64 {
                    return Err(invalid("radius 0..100, context limit 1..64 required; use code_read for larger ranges").into());
                }
                self.filter_multi_search_paths(&mut query.paths);
                self.check_explicit_search_targets(&query.paths, query.glob.as_deref())?;
                let regex_hint_needed = batch_patterns.len() == 1
                    && !query.regex
                    && looks_like_unintended_literal_regex(&query.pattern, query.regex);
                let build_single_context = |this: &mut Self,
                                            q: &Query,
                                            r: usize|
                 -> Result<Arc<crate::context::ContextResult>> {
                    if let Some(cached) =
                        this.query_cache
                            .get_context(this.resident.stats.generation, q, r)
                    {
                        return Ok(cached);
                    }
                    let build = |inner: &mut Self,
                                 iq: &Query,
                                 ir: usize|
                     -> Result<Arc<crate::context::ContextResult>> {
                        let search_arc =
                            search_fast_arc(&inner.resident, iq, &mut inner.query_cache)?;
                        let search_owned =
                            Arc::try_unwrap(search_arc).unwrap_or_else(|shared| (*shared).clone());
                        Ok(Arc::new(assemble_trusted(search_owned, ir, |ranges| {
                            inner.resident.read_many(ranges)
                        })?))
                    };
                    match build(this, q, r) {
                        Ok(res) => {
                            this.query_cache.put_context(
                                this.resident.stats.generation,
                                q.clone(),
                                r,
                                res.clone(),
                            );
                            Ok(res)
                        }
                        Err(err) if compact && crate::context::is_response_budget(err.as_ref()) => {
                            let mut narrowed = q.clone();
                            narrowed.limit = narrowed.limit.min(10);
                            narrowed.max_matches_per_file =
                                Some(narrowed.max_matches_per_file.unwrap_or(2).min(2));
                            let narrowed_radius = r.min(4);
                            build(this, &narrowed, narrowed_radius)
                        }
                        Err(err) => Err(err),
                    }
                };
                let result = if batch_patterns.len() == 1 {
                    build_single_context(self, &query, radius)?
                } else {
                    let mut cache_key_q = query.clone();
                    cache_key_q.pattern = batch_patterns.join("\x1f");
                    if let Some(cached) = self.query_cache.get_context(
                        self.resident.stats.generation,
                        &cache_key_q,
                        radius,
                    ) {
                        cached
                    } else {
                        let per_pat_limit = (query.limit / batch_patterns.len()).clamp(2, 16);
                        let mut merged_matches = Vec::new();
                        let mut seen_hits = BTreeSet::new();
                        let mut total_matches = 0usize;
                        let mut any_truncated = false;
                        let mut consistency = String::new();
                        for pat in &batch_patterns {
                            let mut sub_q = query.clone();
                            sub_q.pattern = pat.clone();
                            sub_q.limit = per_pat_limit;
                            let search_arc =
                                search_fast_arc(&self.resident, &sub_q, &mut self.query_cache)?;
                            if consistency.is_empty() {
                                consistency = search_arc.consistency.clone();
                            }
                            total_matches = total_matches.saturating_add(search_arc.total_matches);
                            any_truncated |= search_arc.truncated;
                            for hit in &search_arc.matches {
                                if seen_hits.insert((hit.path.clone(), hit.line))
                                    && merged_matches.len() < query.limit
                                {
                                    merged_matches.push(hit.clone());
                                }
                            }
                        }
                        merged_matches
                            .sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.line.cmp(&b.line)));
                        let merged_search = crate::search::SearchResult {
                            matches: merged_matches,
                            total_matches,
                            truncated: any_truncated,
                            consistency,
                        };
                        let assembled =
                            Arc::new(assemble_trusted(merged_search, radius, |ranges| {
                                self.resident.read_many(ranges)
                            })?);
                        self.query_cache.put_context(
                            self.resident.stats.generation,
                            cache_key_q,
                            radius,
                            assembled.clone(),
                        );
                        assembled
                    }
                };
                let ws = self.workspace()?;
                if let Some(path) =
                    self.stale_snippet_path_with_workspace(ws.as_ref(), &result.snippets)?
                {
                    return Err(self.stale_search_error(&path).into());
                }
                drop(ws);
                let regex_hint = result.search.total_matches == 0 && regex_hint_needed;
                let freshness = self.freshness_ref_compact("sha256", regex_hint, compact);
                if compact {
                    // Check cross-call OVERLAP_READ on each snippet so unchanged code already in
                    // the caller's context window is elided downstream, while recording fresh spans.
                    let mut snippet_notices = Vec::with_capacity(result.snippets.len());
                    for s in &result.snippets {
                        snippet_notices.push(
                            self.find_overlap_notice(&s.path, &s.sha256, s.start, s.end),
                        );
                    }
                    let search_overhead: usize = result
                        .search
                        .matches
                        .iter()
                        .map(|h| h.path.len() + 28)
                        .sum();
                    let mut approx_bytes = 384usize.saturating_add(search_overhead);
                    for (s, notice) in result.snippets.iter().zip(snippet_notices.iter()) {
                        let line_bytes: usize =
                            s.lines.iter().map(|l| json_escaped_line_cost(l)).sum();
                        let item_bytes = 96 + s.path.len() + line_bytes;
                        let effective_bytes = record_budget_deduction(
                            notice.as_deref(),
                            s.path.len(),
                            s.start,
                            s.end,
                            item_bytes,
                        );
                        approx_bytes = approx_bytes.saturating_add(effective_bytes);
                        if notice.is_none()
                            && approx_bytes <= self.safe_inline_record_budget()
                            && s.lines.len() >= 8
                        {
                            self.record_read_history(&s.path, &s.sha256, s.start, s.end);
                        }
                    }
                    #[derive(serde::Serialize)]
                    struct WireCompactHit<'a> {
                        path: &'a str,
                        line: usize,
                    }
                    #[derive(serde::Serialize)]
                    struct WireCompactSearch<'a> {
                        matches: Vec<WireCompactHit<'a>>,
                        total_matches: usize,
                        truncated: bool,
                    }
                    #[derive(serde::Serialize)]
                    struct WireCompactSnippet<'a> {
                        path: &'a str,
                        start: usize,
                        end: usize,
                        sha256: &'a str,
                        lines: &'a [String],
                        #[serde(skip_serializing_if = "Option::is_none")]
                        notice: Option<&'a str>,
                    }
                    #[derive(serde::Serialize)]
                    struct WireCompactContext<'a> {
                        search: WireCompactSearch<'a>,
                        snippets: Vec<WireCompactSnippet<'a>>,
                        freshness: FreshnessRef<'a>,
                    }
                    let matches = result
                        .search
                        .matches
                        .iter()
                        .map(|hit| WireCompactHit {
                            path: hit.path.as_str(),
                            line: hit.line,
                        })
                        .collect();
                    let snippets = result
                        .snippets
                        .iter()
                        .zip(snippet_notices.iter())
                        .map(|(s, n)| WireCompactSnippet {
                            path: s.path.as_str(),
                            start: s.start,
                            end: s.end,
                            sha256: compact_sha(&s.sha256),
                            lines: &s.lines,
                            notice: n.as_deref(),
                        })
                        .collect();
                    let payload = WireCompactContext {
                        search: WireCompactSearch {
                            matches,
                            total_matches: result.search.total_matches,
                            truncated: result.search.truncated,
                        },
                        snippets,
                        freshness,
                    };
                    return Ok(Some(serialize_wire_json(
                        &payload,
                        envelope_root,
                        512 + result.snippets.len() * 512,
                    )?));
                }
                #[derive(serde::Serialize)]
                struct WireFullContext<'a> {
                    search: &'a crate::search::SearchResult,
                    snippets: &'a [Snippet],
                    freshness: FreshnessRef<'a>,
                }
                let payload = WireFullContext {
                    search: &result.search,
                    snippets: &result.snippets,
                    freshness,
                };
                Ok(Some(serialize_wire_json(
                    &payload,
                    envelope_root,
                    512 + result.snippets.len() * 512,
                )?))
            }
            "code_read" => {
                if let Some(fast) =
                    self.try_serialize_borrowed_read(arguments, compact, envelope_root)
                {
                    return fast.map(Some);
                }
                if arguments.get("page").and_then(Value::as_bool) == Some(true) {
                    let request: ReadRequest = serde::Deserialize::deserialize(&*arguments)?;
                    let val = self.read_page(&request, compact)?;
                    return Ok(Some(serialize_wire_json(&val, envelope_root, 1024)?));
                }
                let mut request: ReadRequest = serde::Deserialize::deserialize(&*arguments)?;
                if request.outline {
                    return Ok(Some(
                        self.build_outline_read_json(&request, envelope_root)?,
                    ));
                }
                if let Some(sym) = request.symbol.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    && let Some(first_range) = request.ranges.first()
                {
                    let norm = crate::workspace::normalize(Path::new(&first_range.path));
                    if crate::workspace::safe_relative(&norm).is_ok() {
                        let key = norm.to_string_lossy().into_owned();
                        if let Some(&doc_id) = self.resident.paths.get(key.as_str()) {
                            let is_md = key.ends_with(".md")
                                || key.ends_with(".markdown")
                                || key.ends_with(".mdx");
                            let entries = self.cached_outline_for_doc(doc_id, is_md);
                            let total_doc_lines = self.resident.documents[doc_id].starts.len();
                            let sym_low = sym.to_ascii_lowercase();
                            let found_idx = entries
                                .iter()
                                .position(|e| e.label.to_ascii_lowercase().contains(&sym_low));
                            if let Some(idx) = found_idx {
                                let start_line = entries[idx].line.max(1);
                                let next_line = entries
                                    .get(idx + 1)
                                    .map(|e| e.line.saturating_sub(1))
                                    .unwrap_or(total_doc_lines);
                                let end_line = next_line
                                    .max(start_line)
                                    .min(start_line.saturating_add(119))
                                    .min(total_doc_lines.max(1));
                                request.ranges = vec![crate::context::ReadRange {
                                    path: first_range.path.clone(),
                                    start: start_line,
                                    end: end_line,
                                }];
                            }
                        }
                    }
                }
                if !compact {
                    let mut snippets = self.read_verified_with_recovery(&request)?;
                    if request.compress {
                        for s in &mut snippets {
                            let joined = s.lines.join("\n");
                            s.lines = crate::token_compressor::collapse_consecutive_duplicate_lines(&joined)
                                .lines()
                                .map(str::to_owned)
                                .collect();
                        }
                    }
                    return Ok(Some(serialize_wire_json(
                        &snippets,
                        envelope_root,
                        256 + snippets.len() * 512,
                    )?));
                }
                // Compact mode may attach EOF/OVERLAP/PARTIAL/SEQUENTIAL_SLICE notices or clamp OOB ranges.
                match self.read_verified_with_recovery(&request) {
                    Ok(mut snippets) => {
                        let notices = self.compute_read_snippet_notices(&snippets, None);
                        if request.compress {
                            for s in &mut snippets {
                                let joined = s.lines.join("\n");
                                s.lines = crate::token_compressor::collapse_consecutive_duplicate_lines(&joined)
                                    .lines()
                                    .map(str::to_owned)
                                    .collect();
                            }
                        }
                        #[derive(serde::Serialize)]
                        struct AnnotatedSnippetRef<'a> {
                            path: &'a str,
                            start: usize,
                            end: usize,
                            sha256: &'a str,
                            lines: &'a [String],
                            #[serde(skip_serializing_if = "Option::is_none")]
                            notice: Option<&'a str>,
                        }
                        let annotated: Vec<AnnotatedSnippetRef<'_>> = snippets
                            .iter()
                            .zip(notices.iter())
                            .map(|(s, n)| AnnotatedSnippetRef {
                                path: &s.path,
                                start: s.start,
                                end: s.end,
                                sha256: &s.sha256,
                                lines: &s.lines,
                                notice: n.as_deref(),
                            })
                            .collect();
                        Ok(Some(serialize_wire_json(
                            &annotated,
                            envelope_root,
                            256 + annotated.len() * 512,
                        )?))
                    }
                    Err(err) => {
                        let fallback_args = arguments.clone();
                        // Undo duplicate lookup increment before delegating rare compact error recovery
                        self.source_lookups = self.source_lookups.saturating_sub(1);
                        match self.call_with_mode("code_read", fallback_args, true) {
                            Ok(val) => Ok(Some(serialize_wire_json(&val, envelope_root, 512)?)),
                            Err(_) => Err(err),
                        }
                    }
                }
            }
            _ => Ok(None),
        }
    }

    fn try_serialize_borrowed_read(
        &mut self,
        arguments: &Value,
        compact: bool,
        envelope_root: Option<&Path>,
    ) -> Option<Result<Box<serde_json::value::RawValue>>> {
        let obj = arguments.as_object()?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "ranges" | "split_ranges" | "page" | "outline" | "compress" | "symbol"
            ) {
                return None;
            }
        }
        if let Some(page_val) = obj.get("page")
            && page_val.as_bool() != Some(false)
        {
            return None;
        }
        if let Some(outline_val) = obj.get("outline")
            && outline_val.as_bool() != Some(false)
        {
            return None;
        }
        if let Some(compress_val) = obj.get("compress")
            && compress_val.as_bool() != Some(false)
        {
            return None;
        }
        if let Some(sym_val) = obj.get("symbol")
            && !sym_val.is_null()
            && sym_val.as_str().is_none_or(|s| !s.trim().is_empty())
        {
            return None;
        }
        if let Some(split_val) = obj.get("split_ranges")
            && !split_val.is_boolean()
        {
            return None;
        }
        let ranges_arr = obj.get("ranges")?.as_array()?;
        if ranges_arr.is_empty() || ranges_arr.len() > 64 {
            return None;
        }
        let (saved_spec, workspace, _) = self.read_policy.as_ref()?;
        if saved_spec != &self.spec {
            return None;
        }

        let mut planned: Vec<(usize, usize, usize)> = Vec::with_capacity(ranges_arr.len());
        let mut unique_docs: Vec<usize> = Vec::with_capacity(ranges_arr.len());
        for item in ranges_arr {
            let r_obj = item.as_object()?;
            if r_obj.len() != 3 {
                return None;
            }
            let path_str = r_obj.get("path")?.as_str()?;
            let start = usize::try_from(r_obj.get("start")?.as_u64()?).ok()?;
            let end = usize::try_from(r_obj.get("end")?.as_u64()?).ok()?;
            if start == 0 || end < start {
                return None;
            }
            let &doc_id = self.resident.paths.get(path_str)?;
            let doc = &self.resident.documents[doc_id];
            let doc_lines = doc.starts.len();
            if start > doc_lines {
                return None;
            }
            let clamped_end = end.min(doc_lines);
            if clamped_end - start >= 500 {
                return None;
            }
            planned.push((doc_id, start, clamped_end));
            if !unique_docs.contains(&doc_id) {
                unique_docs.push(doc_id);
            }
        }

        let max_file_bytes = self.spec.policy.max_file_bytes as u64;
        let mut checked_dirs: std::collections::HashSet<&Path> =
            std::collections::HashSet::with_capacity(unique_docs.len() * 2);
        let mut abs_buf = PathBuf::with_capacity(workspace.root.as_os_str().len() + 128);

        for &doc_id in &unique_docs {
            let doc = &self.resident.documents[doc_id];
            let rel_str = doc.path.as_ref();
            let expected_stamp = self.stamps.get(rel_str)?;
            let rel_path = Path::new(rel_str);
            if let Some(parent) = rel_path.parent()
                && !parent.as_os_str().is_empty()
            {
                for ancestor in parent.ancestors() {
                    if ancestor.as_os_str().is_empty() || !checked_dirs.insert(ancestor) {
                        break;
                    }
                    abs_buf.clear();
                    abs_buf.push(&workspace.root);
                    abs_buf.push(ancestor);
                    let dir_meta = match std::fs::symlink_metadata(&abs_buf) {
                        Ok(meta) => meta,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
                        Err(err) => return Some(Err(err.into())),
                    };
                    if dir_meta.file_type().is_symlink() {
                        return Some(Err(
                            invalid("symlinks are unsupported in this local experiment").into()
                        ));
                    }
                }
            }
            abs_buf.clear();
            abs_buf.push(&workspace.root);
            abs_buf.push(rel_path);
            let meta = match std::fs::symlink_metadata(&abs_buf) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
                Err(err) => return Some(Err(err.into())),
            };
            if meta.file_type().is_symlink() {
                return Some(Err(
                    invalid("symlinks are unsupported in this local experiment").into(),
                ));
            }
            if meta.len() > max_file_bytes || meta.len() != expected_stamp.length {
                return None;
            }
            if !crate::document::is_container_or_rich_document(rel_path)
                && meta.len() as usize != doc.text.len()
                && meta.len() % 2 != 0
            {
                return None;
            }
            if !(meta.len() > 64 || crate::document::is_binary_container_document(rel_path)) {
                return None;
            }
            let Ok(current_stamp) = crate::incremental::stamp_from_metadata(&meta) else {
                return None;
            };
            if &current_stamp != expected_stamp {
                return None;
            }
        }

        // Check response budget and compute per-snippet inline byte estimates in a single pass.
        let mut total_bound = 64usize;
        let mut est_wire_bytes = 256usize;
        let mut per_item_bytes = Vec::with_capacity(planned.len());
        for &(doc_id, start, clamped_end) in &planned {
            let doc = &self.resident.documents[doc_id];
            let mut lines_bound = 0usize;
            let mut item_bytes = 80 + doc.path.len();
            for line_idx in (start - 1)..clamped_end {
                let line = doc.line(line_idx);
                lines_bound += 2 + crate::context::string_bound(line);
                item_bytes = item_bytes.saturating_add(json_escaped_line_cost(line));
            }
            total_bound += 192
                + crate::context::string_bound(&doc.path)
                + crate::context::string_bound(&doc.sha256_hex)
                + lines_bound;
            est_wire_bytes = est_wire_bytes.saturating_add(item_bytes + if compact { 16 } else { 64 });
            per_item_bytes.push(item_bytes);
            if total_bound > crate::workspace::MAX_RESPONSE {
                return None;
            }
        }

        self.io_profile.read_policy_cache_hits += 1;

        #[derive(serde::Serialize)]
        struct BorrowedSnippet<'a> {
            path: &'a str,
            start: usize,
            end: usize,
            sha256: &'a str,
            lines: Vec<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            notice: Option<&'a str>,
        }

        if !compact {
            let borrowed: Vec<BorrowedSnippet<'_>> = planned
                .iter()
                .map(|&(doc_id, start, clamped_end)| {
                    let doc = &self.resident.documents[doc_id];
                    let mut lines = Vec::with_capacity(clamped_end - start + 1);
                    for line_idx in (start - 1)..clamped_end {
                        lines.push(doc.line(line_idx));
                    }
                    BorrowedSnippet {
                        path: &doc.path,
                        start,
                        end: clamped_end,
                        sha256: &doc.sha256_hex,
                        lines,
                        notice: None,
                    }
                })
                .collect();
            return Some(serialize_wire_json(&borrowed, envelope_root, est_wire_bytes));
        }

        let is_batch_call = planned.len() > 1;
        let caller = self.active_caller_id;
        if is_batch_call {
            self.single_range_read_streaks.remove(&caller);
        } else if planned.len() == 1 {
            if self.single_range_read_streaks.len() >= 128 {
                self.single_range_read_streaks.clear();
            }
            *self.single_range_read_streaks.entry(caller).or_insert(0) += 1;
        }
        let mut seen_in_call: std::collections::HashSet<usize> =
            std::collections::HashSet::with_capacity(planned.len());
        let mut notices: Vec<Option<String>> = Vec::with_capacity(planned.len());
        let mut remaining_record_budget = self.safe_inline_record_budget();
        for (idx, (&(doc_id, start, clamped_end), item_bytes)) in
            planned.iter().zip(per_item_bytes).enumerate()
        {
            let first_in_call = seen_in_call.insert(doc_id);
            let doc_ref = &self.resident.documents[doc_id];
            let record_budget = if idx == 0 || item_bytes <= remaining_record_budget {
                remaining_record_budget
            } else {
                0
            };
            let path_rc = doc_ref.path.clone();
            let sha_rc = doc_ref.sha256_hex.clone();
            let mut notice = self.compute_single_snippet_notice(
                &path_rc,
                &sha_rc,
                (start, clamped_end, item_bytes),
                (is_batch_call, first_in_call, record_budget),
                None,
            );
            remaining_record_budget = remaining_record_budget.saturating_sub(
                record_budget_deduction(
                    notice.as_deref(),
                    path_rc.len(),
                    start,
                    clamped_end,
                    item_bytes,
                ),
            );
            if idx == 0
                && !is_batch_call
                && notice.is_none()
                && self.single_range_read_streaks.get(&caller).copied().unwrap_or(0) >= 3
                && !self.batch_tip_notified_callers.contains(&caller)
            {
                if self.batch_tip_notified_callers.len() >= 128 {
                    self.batch_tip_notified_callers.clear();
                }
                self.batch_tip_notified_callers.insert(caller);
                self.single_range_read_streaks.remove(&caller);
                notice = Some(
                    "TIP: 3 consecutive 1-range reads — batch multi-ranges in 1 code_read, or use outline=true / symbol=\"...\" / code_context(patterns:[..<=8])."
                        .to_owned(),
                );
            }
            if idx == 0
                && !notice
                    .as_deref()
                    .is_some_and(|n| n.contains("OVERLAP_READ:"))
            {
                let span = clamped_end.saturating_sub(start).saturating_add(1);
                if let Some(tip) = self.maybe_read_efficiency_tip(&path_rc, span, is_batch_call) {
                    notice = Some(match notice {
                        Some(existing) => format!("{existing} | {tip}"),
                        None => tip,
                    });
                }
            }
            notices.push(notice);
        }
        let borrowed: Vec<BorrowedSnippet<'_>> = planned
            .iter()
            .zip(notices.iter())
            .map(|(&(doc_id, start, clamped_end), notice)| {
                let doc = &self.resident.documents[doc_id];
                let mut lines = Vec::with_capacity(clamped_end - start + 1);
                for line_idx in (start - 1)..clamped_end {
                    lines.push(doc.line(line_idx));
                }
                BorrowedSnippet {
                    path: &doc.path,
                    start,
                    end: clamped_end,
                    sha256: compact_sha(&doc.sha256_hex),
                    lines,
                    notice: notice.as_deref(),
                }
            })
            .collect();
        Some(serialize_wire_json(&borrowed, envelope_root, est_wire_bytes))
    }

    pub fn call_with_mode(&mut self, name: &str, mut arguments: Value, compact: bool) -> Result<Value> {
        self.last_used = Instant::now();
        if matches!(name, "code_files" | "code_grep" | "code_read" | "code_context") {
            self.source_lookups = self.source_lookups.saturating_add(1);
        }
        self.synchronize_or_block(name == "code_sync")?;
        self.normalize_root_prefixed_arguments(&mut arguments);
        match name {
            "code_files" => {
                let mut request: crate::files::FileQuery = serde_json::from_value(arguments)?;
                if compact {
                    request.limit = request.limit.clamp(1, 1000);
                }
                self.filter_multi_search_paths(&mut request.paths);
                self.check_explicit_search_targets(&request.paths, Some(&request.glob))?;
                let result = if self.extra_files.is_empty() && self.resident.ids_are_path_sorted {
                    crate::files::find(
                        self.resident.documents.iter().map(|d| d.path.as_ref()),
                        &request,
                    )?
                } else {
                    crate::files::find(
                        self.resident
                            .paths
                            .keys()
                            .map(|p| p.as_ref())
                            .chain(self.extra_files.keys().map(String::as_str)),
                        &request,
                    )?
                };
                self.check_search_paths(result.paths.iter().map(String::as_str))?;
                if compact {
                    #[derive(serde::Serialize)]
                    struct CompactFiles<'a> {
                        paths: &'a [String],
                        total_matches: usize,
                        truncated: bool,
                        freshness: Value,
                    }
                    return Ok(serde_json::to_value(CompactFiles {
                        paths: &result.paths,
                        total_matches: result.total_matches,
                        truncated: result.truncated,
                        freshness: self.search_freshness("metadata"),
                    })?);
                }
                let mut value = serde_json::to_value(result)?;
                value["freshness"] = self.search_freshness("metadata");
                Ok(value)
            }
            "code_grep" => {
                let mut query: Query = serde_json::from_value(arguments)?;
                if compact {
                    query.limit = query.limit.clamp(1, 1000);
                    if let Some(m) = query.max_matches_per_file {
                        query.max_matches_per_file = Some(m.clamp(1, 64));
                    }
                }
                self.filter_multi_search_paths(&mut query.paths);
                self.check_explicit_search_targets(&query.paths, query.glob.as_deref())?;
                let mut budget_narrowed = false;
                let result = match search_fast_arc(&self.resident, &query, &mut self.query_cache) {
                    Ok(res) => res,
                    Err(err) if compact && crate::context::is_response_budget(err.as_ref()) => {
                        budget_narrowed = true;
                        let mut narrowed = query.clone();
                        narrowed.limit = narrowed.limit.min(40);
                        narrowed.max_matches_per_file =
                            Some(narrowed.max_matches_per_file.unwrap_or(2).min(2));
                        search_fast_arc(&self.resident, &narrowed, &mut self.query_cache)?
                    }
                    Err(err) => return Err(err),
                };
                self.check_search_paths(result.matches.iter().map(|hit| hit.path.as_str()))?;
                self.record_grep_paths(result.matches.iter().map(|hit| hit.path.as_str()));
                let mut freshness = self.search_freshness("metadata");
                if result.total_matches == 0 && looks_like_unintended_literal_regex(&query.pattern, query.regex) {
                    append_regex_hint(&mut freshness);
                }
                if compact {
                    #[derive(serde::Serialize)]
                    struct CompactGrepHit<'a> {
                        path: &'a str,
                        line: usize,
                        text: std::borrow::Cow<'a, str>,
                    }
                    #[derive(serde::Serialize)]
                    struct CompactGrep<'a> {
                        matches: Vec<CompactGrepHit<'a>>,
                        total_matches: usize,
                        truncated: bool,
                        freshness: Value,
                    }
                    let matches = result
                        .matches
                        .iter()
                        .map(|hit| {
                            let text = truncate_grep_line_centered(
                                hit.text.as_str(),
                                &query.pattern,
                                query.regex,
                                query.ignore_case,
                                240,
                            );
                            CompactGrepHit {
                                path: hit.path.as_str(),
                                line: hit.line,
                                text,
                            }
                        })
                        .collect();
                    return Ok(serde_json::to_value(CompactGrep {
                        matches,
                        total_matches: result.total_matches,
                        truncated: result.truncated || budget_narrowed,
                        freshness,
                    })?);
                }
                let mut value = serde_json::to_value(&*result)?;
                value["freshness"] = freshness;
                Ok(value)
            }
            "code_profile" => {
                let profiled = search_profiled(
                    &self.resident,
                    &serde_json::from_value::<Query>(arguments)?,
                    &mut self.query_cache,
                )?;
                self.last_profile = serde_json::to_value(&profiled.profile)?;
                Ok(serde_json::to_value(profiled)?)
            }
            "code_profile_full" => {
                let profiled = search_profiled_mode(
                    &self.resident,
                    &serde_json::from_value::<Query>(arguments)?,
                    &mut self.query_cache,
                    false,
                )?;
                Ok(serde_json::to_value(profiled)?)
            }
            "code_context" => {
                let mut args = arguments;
                let mut radius = args
                    .as_object_mut()
                    .ok_or_else(|| invalid("arguments must be an object"))?
                    .remove("radius")
                    .map(serde_json::from_value::<usize>)
                    .transpose()?
                    .unwrap_or(3);
                if args.get("limit").is_none() {
                    args["limit"] = json!(20);
                    if args.get("max_matches_per_file").is_none() {
                        args["max_matches_per_file"] = json!(5);
                    }
                }
                let mut query: Query = serde_json::from_value(args)?;
                if compact {
                    radius = radius.min(100);
                    query.limit = query.limit.clamp(1, 64);
                    if let Some(m) = query.max_matches_per_file {
                        query.max_matches_per_file = Some(m.clamp(1, 64));
                    }
                } else if radius > 100 || query.limit > 64 {
                    return Err(invalid("radius 0..100, context limit 1..64 required; use code_read for larger ranges").into());
                }
                self.filter_multi_search_paths(&mut query.paths);
                self.check_explicit_search_targets(&query.paths, query.glob.as_deref())?;
                let regex_hint_needed = !query.regex
                    && looks_like_unintended_literal_regex(&query.pattern, query.regex);
                if let Some(result) =
                    self.query_cache
                        .get_context(self.resident.stats.generation, &query, radius)
                {
                    let mut val = self.verified_context(&result, compact)?;
                    if result.search.total_matches == 0 && regex_hint_needed {
                        append_regex_hint(&mut val["freshness"]);
                    }
                    return Ok(val);
                }
                let build_context = |this: &mut Self, q: &Query, r: usize| -> Result<Arc<crate::context::ContextResult>> {
                    let search_arc = search_fast_arc(&this.resident, q, &mut this.query_cache)?;
                    let search_owned =
                        Arc::try_unwrap(search_arc).unwrap_or_else(|shared| (*shared).clone());
                    Ok(Arc::new(assemble_trusted(search_owned, r, |ranges| {
                        this.resident.read_many(ranges)
                    })?))
                };
                let result = match build_context(self, &query, radius) {
                    Ok(res) => {
                        self.query_cache.put_context(
                            self.resident.stats.generation,
                            query,
                            radius,
                            res.clone(),
                        );
                        res
                    }
                    Err(err) if compact && crate::context::is_response_budget(err.as_ref()) => {
                        let mut narrowed = query.clone();
                        narrowed.limit = narrowed.limit.min(10);
                        narrowed.max_matches_per_file =
                            Some(narrowed.max_matches_per_file.unwrap_or(2).min(2));
                        let narrowed_radius = radius.min(4);
                        build_context(self, &narrowed, narrowed_radius)?
                    }
                    Err(err) => return Err(err),
                };
                let mut val = self.verified_context(&result, compact)?;
                if result.search.total_matches == 0 && regex_hint_needed {
                    append_regex_hint(&mut val["freshness"]);
                }
                Ok(val)
            }
            "code_read" => {
                let request: ReadRequest = serde_json::from_value(arguments)?;
                if request.page {
                    return self.read_page(&request, compact);
                }
                match self.read_verified_with_recovery(&request) {
                    Ok(snippets) => {
                        let mut val = serde_json::to_value(snippets)?;
                        if compact {
                            self.annotate_read_snippets_value(&mut val, None);
                        }
                        Ok(val)
                    }
                    Err(single_error)
                        if compact
                            && request.ranges.len() == 1
                            && single_error
                                .to_string()
                                .contains("READ_RANGE_OUT_OF_BOUNDS") =>
                    {
                        let range = &request.ranges[0];
                        let norm = crate::workspace::normalize(Path::new(&range.path));
                        let key = norm.to_string_lossy().into_owned();
                        let doc_info = self.resident.paths.get(key.as_str()).map(|id| {
                            let doc = &self.resident.documents[*id];
                            (doc.starts.len(), doc.sha256_hex.to_string())
                        });
                        if let Some((0, ref sha)) = doc_info
                            && range.start == 1
                        {
                            return Ok(json!([{
                                "path": key,
                                "start": 1,
                                "end": 1,
                                "sha256": sha,
                                "lines": [""],
                                "notice": "EMPTY_FILE: total_lines=0 (0 bytes)"
                            }]));
                        }
                        if let Some((lines, _)) = doc_info
                            && lines > 0
                            && range.start > lines
                        {
                            let tail_start = lines.saturating_sub(79).max(1);
                            let clamped = ReadRequest {
                                ranges: vec![crate::context::ReadRange {
                                    path: range.path.clone(),
                                    start: tail_start,
                                    end: lines,
                                }],
                                split_ranges: false,
                                page: false,
                                outline: false,
                                compress: false,
                                symbol: None,
                            };
                            if let Ok(snippets) = self.read_verified_with_recovery(&clamped) {
                                let mut val = serde_json::to_value(snippets)?;
                                self.annotate_read_snippets_value(
                                    &mut val,
                                    Some((range.start, range.end, lines)),
                                );
                                return Ok(val);
                            }
                        }
                        Err(single_error)
                    }
                    Err(batch_error)
                        if compact
                            && request.ranges.len() > 1
                            && !crate::context::is_response_budget(batch_error.as_ref()) =>
                    {
                        let mut partial = Vec::with_capacity(request.ranges.len());
                        let mut any_valid = false;
                        for range in &request.ranges {
                            let single = ReadRequest {
                                ranges: vec![range.clone()],
                                split_ranges: request.split_ranges,
                                page: false,
                                outline: false,
                                compress: false,
                                symbol: None,
                            };
                            match self.read_verified_with_recovery(&single) {
                                Ok(mut snippets) => {
                                    any_valid = true;
                                    partial.append(&mut snippets);
                                }
                                Err(err) => {
                                    let norm = crate::workspace::normalize(Path::new(&range.path));
                                    let key = norm.to_string_lossy().into_owned();
                                    let is_empty_doc =
                                        self.resident.paths.get(key.as_str()).map(|id| {
                                            let doc = &self.resident.documents[*id];
                                            (doc.starts.len(), doc.sha256_hex.to_string())
                                        });
                                    if let Some((0, sha)) = is_empty_doc
                                        && range.start == 1
                                    {
                                        any_valid = true;
                                        partial.push(Snippet {
                                            path: key,
                                            start: 1,
                                            end: 1,
                                            sha256: sha,
                                            lines: vec![String::new()],
                                        });
                                    } else {
                                        let line_no = range.start.max(1);
                                        partial.push(Snippet {
                                            path: range.path.clone(),
                                            start: line_no,
                                            end: line_no,
                                            sha256: "READ_UNAVAILABLE".into(),
                                            lines: vec![format!(
                                                "[CCTX_READ_UNAVAILABLE: {}]",
                                                err.to_string().replace('\n', " ")
                                            )],
                                        });
                                    }
                                }
                            }
                        }
                        if any_valid && crate::context::check_snippets_size(&partial).is_ok() {
                            let mut val = serde_json::to_value(partial)?;
                            self.annotate_read_snippets_value(&mut val, None);
                            Ok(val)
                        } else {
                            Err(batch_error)
                        }
                    }
                    Err(error) => Err(error),
                }
            }
            "code_sync" | "code_status" => {
                if arguments != json!({}) {
                    return Err(invalid("sync/status take empty arguments").into());
                }
                self.status_snapshot()
            }
            _ => Err(invalid(format!("unknown tool {name}")).into()),
        }
    }

    fn normalize_root_prefixed_arguments(&self, arguments: &mut Value) {
        let has_paths = arguments.get("paths").is_some_and(|v| {
            v.as_array().is_some_and(|arr| {
                !arr.is_empty()
                    && !arr
                        .iter()
                        .all(|item| item.as_str().is_some_and(|s| self.stamps.contains_key(s)))
            })
        });
        let has_ranges = arguments.get("ranges").is_some_and(|v| {
            v.as_array().is_some_and(|arr| {
                !arr.is_empty()
                    && !arr.iter().all(|item| {
                        item.get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|s| self.stamps.contains_key(s))
                    })
            })
        });
        if !has_paths && !has_ranges {
            return;
        }
        let Some(root_str) = self.spec.root.to_str() else {
            return;
        };
        let root_prefix = format!("{}/", root_str.trim_end_matches('/'));
        let root_basename_prefix = self
            .spec
            .root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(|n| format!("{n}/"));
        let strip_one = |raw: &mut String| {
            let trimmed = raw.trim();
            if trimmed.len() >= 2
                && ((trimmed.starts_with('`') && trimmed.ends_with('`'))
                    || (trimmed.starts_with('"') && trimmed.ends_with('"'))
                    || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
            {
                *raw = trimmed[1..trimmed.len() - 1].trim().to_owned();
            }
            if raw.starts_with('[')
                && let Some((_, rest)) = raw.split_once("](")
                && let Some(target) = rest.strip_suffix(')')
            {
                let mut target = target.trim();
                if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
                    target = target[1..target.len() - 1].trim();
                }
                *raw = target.to_owned();
            }
            if let Some(rest) = raw.strip_prefix("-->") {
                *raw = rest.trim().to_owned();
            }
            if (raw.starts_with("https://github.com/") || raw.starts_with("https://gitlab.com/"))
                && let Some((_, after_blob)) = raw.split_once("/blob/")
                && let Some((_, repo_rel)) = after_blob.split_once('/')
                && !repo_rel.is_empty()
            {
                *raw = repo_rel.to_owned();
            }
            if let Some(rest) = raw.strip_prefix("File \"")
                && let Some((file_part, _)) = rest.split_once('"')
            {
                *raw = file_part.to_owned();
            }
            if let Some(rest) = raw.strip_prefix("file://") {
                *raw = rest.to_owned();
            } else if let Some(scheme_end) = raw.find("://")
                && matches!(
                    &raw[..scheme_end],
                    "vscode-remote"
                        | "vscode-file"
                        | "vscode-userdata"
                        | "vscode-insiders"
                        | "cursor"
                        | "windsurf"
                        | "vscodium"
                        | "git"
                )
                && let Some(slash) = raw[scheme_end + 3..].find('/')
            {
                *raw = raw[scheme_end + 3 + slash..].to_owned();
            }
            if raw.contains("%20") {
                *raw = raw.replace("%20", " ");
            }
            if !raw.starts_with('/') && !raw.starts_with("\\\\") && raw.contains('\\') {
                *raw = raw.replace('\\', "/");
            }
            if raw == root_str {
                *raw = ".".into();
                return;
            }
            if let Some(rest) = raw.strip_prefix(&root_prefix)
                && !rest.is_empty()
            {
                *raw = rest.to_owned();
            }
            while let Some(rest) = raw.strip_prefix("./") {
                if !rest.is_empty() {
                    *raw = rest.to_owned();
                } else {
                    break;
                }
            }
            let candidate_exists = |path_candidate: &str| -> bool {
                if self.stamps.contains_key(path_candidate)
                    || self.spec.root.join(path_candidate).exists()
                {
                    return true;
                }
                if let Some(rest) = path_candidate
                    .strip_prefix("@/")
                    .or_else(|| path_candidate.strip_prefix("~/"))
                    && !rest.is_empty()
                {
                    let aliased = format!("src/{rest}");
                    return self.stamps.contains_key(aliased.as_str())
                        || self.spec.root.join(&aliased).exists();
                }
                false
            };
            if !self.stamps.contains_key(raw.as_str())
                && let Some((base, query)) = raw.split_once('?')
                && !base.is_empty()
                && [
                    "raw",
                    "url",
                    "worker",
                    "sharedworker",
                    "inline",
                    "inline-css",
                    "no-inline",
                    "react",
                    "component",
                    "used",
                ]
                .iter()
                .any(|tag| query == *tag || query.starts_with(&format!("{tag}&")))
            {
                *raw = base.to_owned();
            }
            if !self.stamps.contains_key(raw.as_str()) {
                if let Some((base, suffix)) = raw.rsplit_once('#')
                    && !base.is_empty()
                    && !suffix.is_empty()
                    && candidate_exists(base)
                {
                    *raw = base.to_owned();
                } else if let Some((base, suffix)) = raw.split_once(':')
                    && !base.is_empty()
                    && !suffix.is_empty()
                    && suffix.as_bytes()[0].is_ascii_digit()
                    && candidate_exists(base)
                {
                    *raw = base.to_owned();
                } else if let Some(open) = raw.rfind('(')
                    && open > 0
                    && raw.ends_with(')')
                    && raw[open + 1..raw.len() - 1]
                        .bytes()
                        .all(|b| b.is_ascii_digit() || b == b',' || b == b' ')
                {
                    let base = &raw[..open];
                    if candidate_exists(base) {
                        *raw = base.to_owned();
                    }
                }
            }
            if !self.stamps.contains_key(raw.as_str())
                && !self.spec.root.join(raw.as_str()).exists()
            {
                if let Some(ref b_prefix) = root_basename_prefix
                    && let Some(rest) = raw.strip_prefix(b_prefix.as_str())
                    && !rest.is_empty()
                    && (self.stamps.contains_key(rest) || self.spec.root.join(rest).exists())
                {
                    *raw = rest.to_owned();
                } else if let Some(rest) = raw
                    .strip_prefix("@/")
                    .or_else(|| raw.strip_prefix("~/"))
                    .or_else(|| raw.strip_prefix('#'))
                    && !rest.is_empty()
                {
                    let candidate = format!("src/{rest}");
                    if self.stamps.contains_key(candidate.as_str())
                        || self.spec.root.join(&candidate).exists()
                    {
                        *raw = candidate;
                    }
                } else if let Some(rest) = raw
                    .strip_prefix("a/")
                    .or_else(|| raw.strip_prefix("b/"))
                    && !rest.is_empty()
                    && (self.stamps.contains_key(rest) || self.extra_files.contains_key(rest))
                {
                    *raw = rest.to_owned();
                }
            }
        };
        if let Some(paths) = arguments.get_mut("paths").and_then(Value::as_array_mut) {
            let mut expanded = Vec::with_capacity(paths.len());
            for item in paths.drain(..) {
                if let Some(text) = item.as_str() {
                    if text.contains(',') && !text.contains('{') {
                        for part in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                            let mut owned = part.to_owned();
                            strip_one(&mut owned);
                            expanded.push(Value::String(owned));
                        }
                    } else {
                        let mut owned = text.to_owned();
                        strip_one(&mut owned);
                        expanded.push(Value::String(owned));
                    }
                } else {
                    expanded.push(item);
                }
            }
            *paths = expanded;
        }
        if let Some(ranges) = arguments.get_mut("ranges").and_then(Value::as_array_mut) {
            let initial_len = ranges.len();
            let mut expanded_ranges = Vec::with_capacity(initial_len);
            for (idx, mut range) in ranges.drain(..).enumerate() {
                let mut md_anchor: Option<String> = None;
                if let Some(path_val) = range.get_mut("path")
                    && let Some(text) = path_val.as_str()
                {
                    let mut owned = text.to_owned();
                    if let Some((base, frag)) = owned.rsplit_once('#') {
                        let frag = frag.trim_end_matches(')').trim_end_matches('>');
                        if !base.is_empty()
                            && !frag.is_empty()
                            && !frag.contains('/')
                            && !frag
                                .bytes()
                                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'L' | b'C'))
                        {
                            md_anchor = Some(frag.to_owned());
                        }
                    }
                    strip_one(&mut owned);
                    if owned != text {
                        *path_val = Value::String(owned);
                    }
                }
                if let Some(anchor) = md_anchor
                    && let Some(path_str) =
                        range.get("path").and_then(Value::as_str).map(str::to_owned)
                    && crate::document::is_document_path(&path_str)
                    && range.get("start").and_then(Value::as_u64).unwrap_or(1) == 1
                {
                    let doc_text: Option<std::borrow::Cow<'_, str>> = if let Some(&doc_id) =
                        self.resident.paths.get(path_str.as_str())
                    {
                        Some(std::borrow::Cow::Borrowed(
                            &self.resident.documents[doc_id].text,
                        ))
                    } else if self
                        .extra_files
                        .get(path_str.as_str())
                        .is_some_and(|s| s.length <= self.spec.policy.max_file_bytes as u64)
                    {
                        self.workspace()
                            .ok()
                            .and_then(|ws| {
                                ws.read_known_with_limit(
                                    Path::new(&path_str),
                                    self.spec.policy.max_file_bytes,
                                )
                                .ok()
                            })
                            .and_then(|b| String::from_utf8(b).ok())
                            .map(std::borrow::Cow::Owned)
                    } else {
                        None
                    };
                    if let Some(text_ref) = doc_text {
                        if anchor.eq_ignore_ascii_case("toc")
                            || anchor.eq_ignore_ascii_case("outline")
                        {
                            let remaining_after = initial_len.saturating_sub(idx + 1);
                            let budget = 64usize
                                .saturating_sub(expanded_ranges.len() + remaining_after)
                                .max(1);
                            let toc_ranges =
                                crate::document::resolve_toc_ranges(text_ref.as_ref(), budget);
                            if !toc_ranges.is_empty() {
                                for (s, e) in toc_ranges {
                                    expanded_ranges.push(json!({
                                        "path": path_str,
                                        "start": s,
                                        "end": e,
                                    }));
                                }
                                continue;
                            }
                        } else if let Some((sec_start, sec_end)) =
                            crate::document::resolve_markdown_anchor_range(
                                text_ref.as_ref(),
                                &anchor,
                            )
                            && let Some(obj) = range.as_object_mut()
                        {
                            obj.insert("start".into(), json!(sec_start));
                            obj.insert("end".into(), json!(sec_end));
                        }
                    }
                }
                expanded_ranges.push(range);
            }
            *ranges = expanded_ranges;
        }
    }

    pub(crate) fn status_snapshot(&self) -> Result<Value> {
        let workspace = self.workspace()?;
        let exclusion_summary = workspace.exclusion_summary();
        Ok(json!({"root":self.spec.root,"index_state":"loaded",
                    "status_freshness":"observational snapshot; status does not load, reconcile, or hash source",
                    "stats":self.resident.stats,"last_update":self.last_update,
                    "freshness":"watcher events reconcile changed directories before query; full background metadata reconciliation runs every 60s; code_sync hashes all permitted source; no atomic filesystem transaction",
                    "blocked":self.blocked,"last_query_profile":self.last_profile,
                    "query_cache":self.query_cache.stats(),
                    "watched_directories":self.watched_dirs.len(),
                    "watch_degraded":self.watch_degraded,
                    "root_admission_estimated_bytes":self.estimated_bytes(),
                    "runtime_headroom_bytes":ROOT_RUNTIME_HEADROOM,
                    "transparent_read_recoveries":self.transparent_read_recoveries,
                    "transparent_read_recovery_failures":self.transparent_read_recovery_failures,
                    "io_profile":self.io_profile,
                    "reconcile_interval_seconds":RECONCILE_INTERVAL.as_secs(),
                    "detected_profiles":exclusion_summary.profiles,
                    "effective_exclude_count":workspace.excludes.len()+exclusion_summary.patterns.len(),
                    "inventory_complete":self.capped_files_count == 0
                        && self.resident.stats.skipped_unreadable_files == 0
                        && self.extra_files.is_empty(),
                    "inventory_capped_files":self.capped_files_count,
                    "unindexed_extra_files":self.extra_files.len(),
                    "idle_timeout_seconds":IDLE_ROOT_TIMEOUT.as_secs()}))
    }

    pub(crate) fn recover_stale_search(&mut self, error_message: &str) -> Result<bool> {
        let rest = if let Some(rest) = error_message.strip_prefix("STALE_INDEX ") {
            rest
        } else if let Some(rest) = error_message.strip_prefix("TARGET_NOT_INDEXED ")
            && error_message.contains("reason=not_yet_indexed")
        {
            rest
        } else {
            return Ok(false);
        };
        let Some(path_part) = rest
            .split_whitespace()
            .find_map(|token| token.strip_prefix("path="))
        else {
            return Ok(false);
        };
        let relative_str = path_part.trim_end_matches(':');
        if crate::workspace::safe_relative(Path::new(relative_str)).is_err() {
            return Ok(false);
        }
        let relative = crate::workspace::normalize(Path::new(relative_str));
        let mut directories = BTreeMap::new();
        Self::record_affected_directory(
            &self.spec.root,
            &mut directories,
            relative.parent().unwrap_or(Path::new("")),
        );
        let mut forced = BTreeSet::new();
        forced.insert(relative.to_string_lossy().into_owned());
        self.reconcile_directories(&directories, &forced)?;
        self.transparent_read_recoveries = self.transparent_read_recoveries.saturating_add(1);
        Ok(true)
    }

    fn stale_search_error(&self, path: &str) -> std::io::Error {
        invalid(format!(
            "STALE_INDEX root={} path={path}: the saved disk file differs from the indexed snapshot or was removed; stale search/context was not returned. Use code_read with this root/path to refresh known ranges, or a host policy-aware live disk read. Use code_sync before exhaustive absence claims; do not bypass exclusions.",
            self.spec.root.display()
        ))
    }

    fn check_search_paths<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let mut checked: std::collections::HashSet<&'a str> =
            std::collections::HashSet::with_capacity(16);
        let mut checked_dirs: std::collections::HashSet<&'a Path> =
            std::collections::HashSet::with_capacity(16);
        let mut last_path: Option<&'a str> = None;
        let mut abs_buf = PathBuf::with_capacity(self.spec.root.as_os_str().len() + 128);
        for path in paths {
            if last_path == Some(path) || !checked.insert(path) {
                continue;
            }
            last_path = Some(path);
            let rel_path = Path::new(path);
            let Some(expected) = self
                .stamps
                .get(path)
                .or_else(|| self.extra_files.get(path))
            else {
                crate::workspace::safe_relative(rel_path)?;
                return Err(self.stale_search_error(path).into());
            };
            if let Some(parent) = rel_path.parent()
                && !parent.as_os_str().is_empty()
            {
                for ancestor in parent.ancestors() {
                    if ancestor.as_os_str().is_empty() || !checked_dirs.insert(ancestor) {
                        break;
                    }
                    abs_buf.clear();
                    abs_buf.push(&self.spec.root);
                    abs_buf.push(ancestor);
                    let dir_meta = match std::fs::symlink_metadata(&abs_buf) {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Err(self.stale_search_error(path).into());
                        }
                        Err(error) => return Err(error.into()),
                    };
                    if dir_meta.file_type().is_symlink() {
                        return Err(
                            invalid("symlinks are unsupported in this local experiment").into(),
                        );
                    }
                }
            }
            abs_buf.clear();
            abs_buf.push(&self.spec.root);
            abs_buf.push(rel_path);
            let meta = match std::fs::symlink_metadata(&abs_buf) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(self.stale_search_error(path).into());
                }
                Err(error) => return Err(error.into()),
            };
            if meta.file_type().is_symlink() {
                return Err(invalid("symlinks are unsupported in this local experiment").into());
            }
            let current = crate::incremental::stamp_from_metadata(&meta)?;
            if &current != expected {
                return Err(self.stale_search_error(path).into());
            }
        }
        Ok(())
    }

    fn filter_multi_search_paths(&self, paths: &mut Vec<String>) {
        if paths.len() < 2 {
            return;
        }
        let is_admitted_search_target = |raw: &str| -> bool {
            let p = Path::new(raw);
            if crate::workspace::safe_relative(p).is_err() {
                return false;
            }
            let norm = crate::workspace::normalize(p);
            let norm_str = norm.to_string_lossy();
            if norm_str == "." || self.stamps.contains_key(norm_str.as_ref()) {
                return true;
            }
            let prefix = format!("{}/", norm_str.trim_end_matches('/'));
            if self.stamps.keys().any(|k| k.starts_with(&prefix)) {
                return true;
            }
            // If it is an existing file on disk that is not in stamps, it would fail check_explicit_search_targets
            if let Ok(meta) = std::fs::symlink_metadata(self.spec.root.join(&norm))
                && (meta.is_file() || meta.file_type().is_symlink())
            {
                return false;
            }
            true
        };
        let filtered: Vec<String> = paths
            .iter()
            .filter(|item| is_admitted_search_target(item.as_str()))
            .cloned()
            .collect();
        if !filtered.is_empty() && filtered.len() < paths.len() {
            *paths = filtered;
        }
    }

    fn check_explicit_search_targets(&self, paths: &[String], glob: Option<&str>) -> Result<()> {
        if paths.is_empty() && glob.is_none() {
            return Ok(());
        }
        for path in crate::query::paths(paths)? {
            let name = path.to_string_lossy();
            if self.stamps.contains_key(name.as_ref()) {
                self.check_search_paths([name.as_ref()])?;
            } else {
                match std::fs::symlink_metadata(self.spec.root.join(&path)) {
                    Ok(metadata) if metadata.is_file() || metadata.file_type().is_symlink() => {
                        let reason = if let Some(extra) = self.extra_files.get(name.as_ref()) {
                            if extra.length > self.spec.policy.max_file_bytes as u64 {
                                "exceeds_max_file_bytes"
                            } else {
                                "inventory_tier_capped"
                            }
                        } else {
                            self.workspace()?.unindexed_reason(&name, &self.spec.policy)?
                        };
                        let action = if reason == "not_yet_indexed" {
                            "Use code_read for known saved ranges or a permitted host read; do not interpret this as absence.".into()
                        } else if reason == "inventory_tier_capped" {
                            "Use code_read directly for this file (supported even when tier-capped) or pctx json/table/log for structured data; do not interpret this as absence.".into()
                        } else if reason == "unsupported_glob" {
                            format!(
                                "Do not retry this target with code_context/code_grep/code_read or switch CCTX transports. Use a policy-aware host read only if allowed; do not widen access automatically. (To admit standard source/config globs on a legacy registration, run: cctx --root {} migrate --apply)",
                                self.spec.root.display()
                            )
                        } else {
                            "Do not retry this target with code_context/code_grep/code_read or switch CCTX transports. Use a policy-aware host read only if allowed; do not widen access automatically.".into()
                        };
                        return Err(invalid(format!(
                            "TARGET_NOT_INDEXED root={} path={name} reason={reason}: no indexed version. {action}",
                            self.spec.root.display()
                        )).into());
                    }
                    Ok(_) => {}
                    // Search prefixes may be valid filters without being valid filesystem names.
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound
                                | std::io::ErrorKind::NotADirectory
                                | std::io::ErrorKind::InvalidFilename
                        ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if let Some(glob) = glob
            && !glob.contains(['*', '?', '[', ']', '{', '}', '\\'])
            && self.stamps.contains_key(glob)
        {
            self.check_search_paths([glob])?;
        }
        Ok(())
    }

    fn search_freshness(&self, returned_file_check: &str) -> Value {
        if self.capped_files_count > 0 {
            json!({
                "basis":"watcher_snapshot", "generation":self.resident.stats.generation,
                "returned_file_check":returned_file_check, "full_disk_verified":false,
                "inventory_capped_files":self.capped_files_count,
                "notice":"Verify recent edits with code_read or a host policy-aware live disk read; lower-priority data/doc files were capped by inventory budget (code_files and code_read still cover them; do not claim workspace-wide absence across capped files)."
            })
        } else {
            json!({
                "basis":"watcher_snapshot", "generation":self.resident.stats.generation,
                "returned_file_check":returned_file_check, "full_disk_verified":false,
                "notice":"Verify recent edits with code_read or a host policy-aware live disk read; use code_sync before claiming absence."
            })
        }
    }

    fn verified_context(
        &mut self,
        result: &crate::context::ContextResult,
        compact: bool,
    ) -> Result<Value> {
        let ws = self.workspace()?;
        if let Some(path) = self.stale_snippet_path_with_workspace(ws.as_ref(), &result.snippets)? {
            return Err(self.stale_search_error(&path).into());
        }
        drop(ws);
        if compact {
            let mut snippet_notices = Vec::with_capacity(result.snippets.len());
            for s in &result.snippets {
                snippet_notices.push(self.find_overlap_notice(&s.path, &s.sha256, s.start, s.end));
            }
            let search_overhead: usize = result
                .search
                .matches
                .iter()
                .map(|h| h.path.len() + 28)
                .sum();
            let mut approx_bytes = 384usize.saturating_add(search_overhead);
            for (s, notice) in result.snippets.iter().zip(snippet_notices.iter()) {
                let line_bytes: usize = s.lines.iter().map(|l| json_escaped_line_cost(l)).sum();
                let item_bytes = 96 + s.path.len() + line_bytes;
                let effective_bytes = record_budget_deduction(
                    notice.as_deref(),
                    s.path.len(),
                    s.start,
                    s.end,
                    item_bytes,
                );
                approx_bytes = approx_bytes.saturating_add(effective_bytes);
                if notice.is_none()
                    && approx_bytes <= self.safe_inline_record_budget()
                    && s.lines.len() >= 8
                {
                    self.record_read_history(&s.path, &s.sha256, s.start, s.end);
                }
            }
            let matches: Vec<Value> = result
                .search
                .matches
                .iter()
                .map(|hit| json!({"path": hit.path, "line": hit.line}))
                .collect();
            let snippets: Vec<Value> = result
                .snippets
                .iter()
                .zip(snippet_notices.iter())
                .map(|(s, notice)| {
                    let mut obj = json!({
                        "path": s.path,
                        "start": s.start,
                        "end": s.end,
                        "sha256": compact_sha(&s.sha256),
                        "lines": s.lines,
                    });
                    if let Some(n) = notice.as_deref() {
                        obj["notice"] = Value::String(n.to_owned());
                    }
                    obj
                })
                .collect();
            return Ok(json!({
                "search": {
                    "matches": matches,
                    "total_matches": result.search.total_matches,
                    "truncated": result.search.truncated,
                },
                "snippets": snippets,
                "freshness": self.search_freshness("sha256"),
            }));
        }
        let mut value = serde_json::to_value(result)?;
        value["freshness"] = self.search_freshness("sha256");
        Ok(value)
    }

    fn read_verified_with_recovery(&mut self, request: &ReadRequest) -> Result<Vec<Snippet>> {
        if request.split_ranges {
            if request.ranges.is_empty()
                || request.ranges.len() > 64
                || request
                    .ranges
                    .iter()
                    .any(|range| range.start == 0 || range.end < range.start)
            {
                return Err(invalid(
                    "READ_RANGE_LIMIT: provide1..64 valid1-based inclusive ranges",
                )
                .into());
            }
        } else {
            crate::context::validate_ranges(&request.ranges)?;
        }
        let needs_compile = self
            .read_policy
            .as_ref()
            .is_none_or(|(saved_spec, _, _)| saved_spec != &self.spec);
        if needs_compile {
            let workspace = self.workspace()?.into_owned();
            let key = workspace.candidate_policy_key();
            if self
                .read_policy
                .as_ref()
                .is_none_or(|(_, _, policy)| policy.key != key)
            {
                let policy = if let Some((saved_spec, watcher_pol)) = &self.watcher_policy
                    && saved_spec == &self.spec
                    && watcher_pol.key == key
                {
                    watcher_pol.clone()
                } else {
                    match crate::workspace::CandidatePolicy::compile(key) {
                        Ok(policy) => policy,
                        Err(error) => {
                            self.io_profile.read_policy_rejections += 1;
                            return Err(error);
                        }
                    }
                };
                self.cached_workspace = Some((self.spec.clone(), workspace.clone()));
                self.watcher_policy = Some((self.spec.clone(), policy.clone()));
                self.read_policy = Some((self.spec.clone(), workspace, policy));
                self.io_profile.read_policy_compilations += 1;
            } else {
                let (_, _, policy) = self.read_policy.take().expect("cached policy");
                self.cached_workspace = Some((self.spec.clone(), workspace.clone()));
                self.read_policy = Some((self.spec.clone(), workspace, policy));
                self.io_profile.read_policy_cache_hits += 1;
            }
        } else {
            self.io_profile.read_policy_cache_hits += 1;
        }
        if !needs_compile
            && request
                .ranges
                .iter()
                .all(|range| self.stamps.contains_key(&range.path))
            && let Ok(ranges) = self.plan_read_ranges(request)
            && let Ok(snippets) = self.resident.read_many(&ranges)
        {
            let (_, workspace, _) = self.read_policy.as_ref().expect("compiled read policy");
            if self
                .stale_snippet_path_with_workspace(workspace, &snippets)?
                .is_none()
            {
                return Ok(snippets);
            }
        }
        let mut requested = BTreeSet::new();
        let mut directories = BTreeMap::new();
        for range in &request.ranges {
            let (_, _, policy) = self.read_policy.as_ref().expect("compiled read policy");
            match policy.candidate_path(&range.path) {
                Ok(true) => {}
                Ok(false) => {
                    let reason = policy
                        .rejection_reason(&range.path)?
                        .unwrap_or("not_admitted");
                    self.io_profile.read_policy_rejections += 1;
                    self.transparent_read_recovery_failures += 1;
                    if reason == "unsupported_glob" {
                        let rel = crate::workspace::normalize(Path::new(&range.path));
                        if std::fs::symlink_metadata(self.spec.root.join(&rel))
                            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                        {
                            let dir_glob = if rel.as_os_str().is_empty() || rel == Path::new(".") {
                                "*".to_owned()
                            } else {
                                format!("{}/**", rel.display())
                            };
                            return Err(invalid(format!(
                                "READ_TARGET_IS_DIRECTORY root={} path={}: code_read reads files, not directories. Use code_files(glob=\"{dir_glob}\") to list files under this directory.",
                                self.spec.root.display(),
                                range.path,
                            ))
                            .into());
                        }
                    }
                    let suggestions = self.suggest_similar_paths(&range.path);
                    let suggest_hint = if suggestions.is_empty() {
                        String::new()
                    } else {
                        format!(" did_you_mean=[{}].", suggestions.join(", "))
                    };
                    let migrate_hint = if reason == "unsupported_glob" {
                        format!(" (To admit standard source/config globs on a legacy registration, run: cctx --root {} migrate --apply)", self.spec.root.display())
                    } else {
                        String::new()
                    };
                    return Err(invalid(format!(
                        "READ_POLICY_DENIED root={} path={} reason={reason}: no source was read.{suggest_hint} Do not retry this target with context/search/read or switch CCTX transports. Use a host policy-aware read only if allowed; do not widen access automatically.{migrate_hint}",
                        self.spec.root.display(), range.path,
                    )).into());
                }
                Err(error) => {
                    self.io_profile.read_policy_rejections += 1;
                    return Err(error);
                }
            }
            let path = crate::workspace::normalize(Path::new(&range.path));
            Self::record_affected_directory(
                &self.spec.root,
                &mut directories,
                path.parent().unwrap_or(Path::new("")),
            );
            requested.insert(path.to_string_lossy().into_owned());
        }
        let workspace = self
            .read_policy
            .as_ref()
            .expect("compiled read policy")
            .1
            .clone();
        let mut recovering = false;
        let mut unstable_paths = BTreeSet::new();
        let indexed_before_recovery: BTreeSet<_> = requested
            .iter()
            .filter(|path| self.stamps.contains_key(path.as_str()))
            .cloned()
            .collect();
        for attempt in 0..3 {
            let ranges = self.plan_read_ranges(request)?;
            match self
                .resident
                .read_many_with_fallback(&workspace, &ranges, &self.extra_files)
            {
                Ok(snippets) => {
                    match self.stale_snippet_path_with_workspace(&workspace, &snippets)? {
                        None => {
                            if recovering {
                                self.transparent_read_recoveries =
                                    self.transparent_read_recoveries.saturating_add(1);
                            }
                            return Ok(snippets);
                        }
                        Some(path) => {
                            unstable_paths.insert(path);
                        }
                    }
                }
                Err(error) if crate::resident::is_snapshot_miss(error.as_ref()) => {}
                Err(error)
                    if crate::resident::is_snapshot_range_error(error.as_ref()) && attempt == 0 => {
                }
                Err(error) if crate::context::is_response_budget(error.as_ref()) => {
                    return Err(error);
                }
                Err(error) => {
                    return Err(
                        invalid(format!("root={}: {error}", self.spec.root.display())).into(),
                    );
                }
            }
            if attempt == 2 {
                break;
            }
            recovering = true;
            if attempt > 0 {
                std::thread::sleep(READ_RECOVERY_DELAY);
            }
            // A file appearing during inventory is not proof of a permanent exclusion.
            let present_before_reconcile:BTreeSet<_>=requested.iter()
                .filter(|path|workspace.root.join(path).exists()).cloned().collect();
            if let Err(error) = self.reconcile_directories(&directories, &requested) {
                self.blocked = Some(error.to_string());
                return Err(error);
            }
            if requested
                .iter()
                .any(|path| !indexed_before_recovery.contains(path)
                    && present_before_reconcile.contains(path)
                    && !self.stamps.contains_key(path) && workspace.root.join(path).exists())
            {
                self.io_profile.read_policy_rejections += 1;
                break;
            }
        }
        self.transparent_read_recovery_failures =
            self.transparent_read_recovery_failures.saturating_add(1);
        let mut reasons = Vec::new();
        for path in &requested {
            let reason = if self.stamps.contains_key(path) {
                if !unstable_paths.contains(path) {
                    continue;
                }
                "unstable_saved_version"
            } else {
                match std::fs::symlink_metadata(workspace.root.join(path)) {
                    Ok(_) => workspace.unindexed_reason(path, &self.spec.policy)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing_on_disk",
                    Err(error) => return Err(error.into()),
                }
            };
            let suggestion = if reason == "missing_on_disk" {
                let suggestions = self.suggest_similar_paths(path);
                if suggestions.is_empty() {
                    String::new()
                } else {
                    format!(" (did_you_mean=[{}])", suggestions.join(", "))
                }
            } else {
                String::new()
            };
            reasons.push(format!("path={path} reason={reason}{suggestion}"));
            if reasons.len() == 8 {
                break;
            }
        }
        let valid_indexed: Vec<&str> = requested
            .iter()
            .filter(|path| self.stamps.contains_key(path.as_str()) && !unstable_paths.contains(path.as_str()))
            .take(8)
            .map(String::as_str)
            .collect();
        let valid_hint = if valid_indexed.is_empty() {
            String::new()
        } else {
            format!(" Valid indexed members in this batch: [{}].", valid_indexed.join(", "))
        };
        Err(invalid(format!(
            "READ_UNAVAILABLE root={}: file is unavailable after automatic recovery; {}. Batch failed atomically; no partial success. Discover actual paths with code_files/code_context; use a host policy-aware read for permitted non-indexed files. Do not repeat missing/excluded paths.{}{}",
            self.spec.root.display(), reasons.join("; "), valid_hint,
            if requested.len() > 8 { " Additional requested paths omitted from this diagnostic." } else { "" }
        )).into())
    }

    fn stale_snippet_path(&self, snippets: &[Snippet]) -> Result<Option<String>> {
        let ws = self.workspace()?;
        self.stale_snippet_path_with_workspace(ws.as_ref(), snippets)
    }

    fn stale_snippet_path_with_workspace(
        &self,
        workspace: &crate::workspace::Workspace,
        snippets: &[Snippet],
    ) -> Result<Option<String>> {
        let mut unique: Vec<&Snippet> = Vec::with_capacity(snippets.len());
        let mut seen: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(snippets.len());
        for snippet in snippets {
            if snippet.sha256 == "READ_UNAVAILABLE" {
                continue;
            }
            if seen.insert(snippet.path.as_str()) {
                if !self.stamps.contains_key(&snippet.path)
                    && !self.extra_files.contains_key(&snippet.path)
                {
                    return Err(invalid(
                        "file is outside configured scope, ignored, or excluded by glob",
                    )
                    .into());
                }
                unique.push(snippet);
            }
        }
        if unique.is_empty() {
            return Ok(None);
        }
        let resident = &self.resident;
        let stamps = &self.stamps;
        let max_file_bytes = self.spec.policy.max_file_bytes;
        let mut checked_dirs: std::collections::HashSet<&Path> =
            std::collections::HashSet::with_capacity(unique.len() * 2);
        let mut abs_buf = PathBuf::with_capacity(workspace.root.as_os_str().len() + 128);
        let mut needs_hash: Vec<(&Snippet, Option<&crate::resident::Document>, u64)> = Vec::new();
        let mut total_hash_bytes = 0usize;

        for &snippet in &unique {
            let rel_path = Path::new(&snippet.path);
            if let Some(parent) = rel_path.parent()
                && !parent.as_os_str().is_empty()
            {
                for ancestor in parent.ancestors() {
                    if ancestor.as_os_str().is_empty() || !checked_dirs.insert(ancestor) {
                        break;
                    }
                    abs_buf.clear();
                    abs_buf.push(&workspace.root);
                    abs_buf.push(ancestor);
                    let dir_meta = match std::fs::symlink_metadata(&abs_buf) {
                        Ok(meta) => meta,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(Some(snippet.path.clone()));
                        }
                        Err(error) => return Err(error.into()),
                    };
                    if dir_meta.file_type().is_symlink() {
                        return Err(
                            invalid("symlinks are unsupported in this local experiment").into(),
                        );
                    }
                }
            }
            abs_buf.clear();
            abs_buf.push(&workspace.root);
            abs_buf.push(rel_path);
            let meta = match std::fs::symlink_metadata(&abs_buf) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some(snippet.path.clone()));
                }
                Err(error) => return Err(error.into()),
            };
            if meta.file_type().is_symlink() {
                return Err(invalid("symlinks are unsupported in this local experiment").into());
            }
            if meta.len() > max_file_bytes as u64 {
                return Err(invalid(format!(
                    "binary file or file larger than configured limit is unsupported: {}",
                    rel_path.display()
                ))
                .into());
            }
            let known_doc = resident
                .paths
                .get(snippet.path.as_str())
                .map(|&id| &resident.documents[id])
                .filter(|doc| doc.sha256_hex.as_ref() == snippet.sha256);
            if let Some(doc) = known_doc {
                if stamps
                    .get(&snippet.path)
                    .is_some_and(|s| s.length != meta.len())
                {
                    return Ok(Some(snippet.path.clone()));
                }
                if !crate::document::is_container_or_rich_document(rel_path)
                    && meta.len() as usize != doc.text.len()
                    && !matches!(meta.len() % 2, 0)
                {
                    return Ok(Some(snippet.path.clone()));
                }
                if (meta.len() > 64 || crate::document::is_binary_container_document(rel_path))
                    && let Ok(current_stamp) = crate::incremental::stamp_from_metadata(&meta)
                    && stamps.get(&snippet.path) == Some(&current_stamp)
                {
                    continue;
                }
            }
            total_hash_bytes = total_hash_bytes.saturating_add(meta.len() as usize);
            needs_hash.push((snippet, known_doc, meta.len()));
        }

        if needs_hash.is_empty() {
            return Ok(None);
        }

        let hash_file_with_buf = |snippet: &Snippet,
                                  known_doc: Option<&crate::resident::Document>,
                                  expected_len: u64,
                                  buf: &mut Vec<u8>|
         -> Result<bool> {
            let rel_path = Path::new(&snippet.path);
            let absolute = workspace.root.join(rel_path);
            buf.clear();
            let needed = (expected_len as usize).min(max_file_bytes).saturating_add(1);
            if buf.capacity() < needed {
                buf.reserve(needed - buf.len());
            }
            use std::io::Read;
            match std::fs::File::open(&absolute) {
                Ok(file) => {
                    file.take(max_file_bytes as u64 + 1).read_to_end(buf)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(error) => return Err(error.into()),
            }
            if buf.len() > max_file_bytes {
                return Err(invalid(format!(
                    "binary file or file larger than configured limit is unsupported: {}",
                    rel_path.display()
                ))
                .into());
            }
            use sha2::{Digest, Sha256};
            let digest: [u8; 32] =
                if let Some(extracted) = crate::document::extract_document_bytes(rel_path, buf)? {
                    Sha256::digest(extracted.as_bytes()).into()
                } else {
                    if memchr::memchr(0, buf).is_some() {
                        return Err(invalid(format!(
                            "binary file or file larger than configured limit is unsupported: {}",
                            rel_path.display()
                        ))
                        .into());
                    }
                    Sha256::digest(&*buf).into()
                };
            if let Some(doc) = known_doc {
                return Ok(digest != doc.sha256);
            }
            Ok(crate::resident::digest_hex(&digest) != snippet.sha256)
        };

        if needs_hash.len() >= 4 && total_hash_bytes >= 64 * 1024 {
            let workers = needs_hash.len().min(4);
            let chunk_size = needs_hash.len().div_ceil(workers);
            let outcomes = std::thread::scope(|scope| {
                let handles: Vec<_> = needs_hash
                    .chunks(chunk_size)
                    .map(|chunk| {
                        std::thread::Builder::new()
                            .name("cctx-verify".into())
                            .stack_size(WORKER_STACK_BYTES)
                            .spawn_scoped(scope, move || {
                                let mut buf = Vec::new();
                                let mut results = Vec::with_capacity(chunk.len());
                                for &(snippet, known_doc, len) in chunk {
                                    results.push((
                                        snippet.path.as_str(),
                                        hash_file_with_buf(snippet, known_doc, len, &mut buf)?,
                                    ));
                                }
                                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(results)
                            })
                    })
                    .collect::<std::io::Result<Vec<_>>>()?;
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| invalid("snippet verification worker panicked").into())
                            .and_then(|r| r)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for group in outcomes {
                for (path, is_stale) in group {
                    if is_stale {
                        return Ok(Some(path.to_owned()));
                    }
                }
            }
            return Ok(None);
        }
        let mut buf = Vec::new();
        for (snippet, known_doc, len) in needs_hash {
            if hash_file_with_buf(snippet, known_doc, len, &mut buf)? {
                return Ok(Some(snippet.path.clone()));
            }
        }
        Ok(None)
    }

    fn read_page(&mut self, request: &ReadRequest, compact: bool) -> Result<Value> {
        crate::context::validate_ranges(
            &request
                .ranges
                .iter()
                .map(|range| crate::context::ReadRange {
                    path: range.path.clone(),
                    start: range.start,
                    end: range.start,
                })
                .collect::<Vec<_>>(),
        )?;
        let mut valid_ranges = Vec::with_capacity(request.ranges.len());
        let mut unavailable_snippets = Vec::new();
        let mut first_err: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        for range in &request.ranges {
            if range.end < range.start {
                return Err(invalid("read range end precedes start").into());
            }
            match self.read_verified_with_recovery(&ReadRequest {
                ranges: vec![crate::context::ReadRange {
                    path: range.path.clone(),
                    start: range.start,
                    end: range.start,
                }],
                split_ranges: false,
                page: false,
                outline: false,
                compress: false,
                symbol: None,
            }) {
                Ok(_) => valid_ranges.push(range.clone()),
                Err(err) if compact => {
                    let norm = crate::workspace::normalize(Path::new(&range.path));
                    let key = norm.to_string_lossy().into_owned();
                    let is_empty_doc = self
                        .resident
                        .paths
                        .get(key.as_str())
                        .map(|id| {
                            let doc = &self.resident.documents[*id];
                            (doc.starts.len(), doc.sha256_hex.to_string())
                        });
                    if let Some((0, sha)) = is_empty_doc
                        && range.start == 1
                    {
                        unavailable_snippets.push(Snippet {
                            path: key,
                            start: 1,
                            end: 1,
                            sha256: sha,
                            lines: vec![String::new()],
                        });
                    } else if request.ranges.len() > 1 {
                        let line_no = range.start.max(1);
                        unavailable_snippets.push(Snippet {
                            path: range.path.clone(),
                            start: line_no,
                            end: line_no,
                            sha256: "READ_UNAVAILABLE".into(),
                            lines: vec![format!(
                                "[CCTX_READ_UNAVAILABLE: {}]",
                                err.to_string().replace('\n', " ")
                            )],
                        });
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    } else {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        if valid_ranges.is_empty()
            && !unavailable_snippets
                .iter()
                .any(|s| s.sha256 != "READ_UNAVAILABLE")
        {
            return Err(first_err.expect("at least one error recorded"));
        }
        let filtered_request = ReadRequest {
            ranges: valid_ranges,
            split_ranges: request.split_ranges,
            page: request.page,
            outline: false,
            compress: false,
            symbol: None,
        };
        let mut pending: std::collections::VecDeque<_> =
            self.plan_read_ranges(&filtered_request)?.into();
        let mut snippets = Vec::new();
        let mut splits = 0;
        while let Some(range) = pending.pop_front() {
            let single = ReadRequest {
                ranges: vec![range.clone()],
                split_ranges: false,
                page: false,
                outline: false,
                compress: false,
                symbol: None,
            };
            let mut read = match self.read_verified_with_recovery(&single) {
                Ok(read) => read,
                Err(error)
                    if crate::context::is_response_budget(error.as_ref())
                        && range.end > range.start =>
                {
                    splits += 1;
                    if splits > 64 {
                        return Err(invalid(
                            "READ_PAGE_LIMIT: too many page splits; request fewer lines",
                        )
                        .into());
                    }
                    let middle = range.start + (range.end - range.start) / 2;
                    pending.push_front(crate::context::ReadRange {
                        path: range.path.clone(),
                        start: middle + 1,
                        end: range.end,
                    });
                    pending.push_front(crate::context::ReadRange {
                        path: range.path,
                        start: range.start,
                        end: middle,
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            snippets.append(&mut read);
            if let Err(error) = crate::context::check_snippets_size(&snippets) {
                if !crate::context::is_response_budget(error.as_ref()) {
                    return Err(error);
                }
                snippets.pop();
                pending.push_front(range);
                break;
            }
        }
        for diag in unavailable_snippets {
            snippets.push(diag);
            if crate::context::check_snippets_size(&snippets).is_err() {
                snippets.pop();
                break;
            }
        }
        let mut hashes = BTreeMap::new();
        for snippet in &snippets {
            if snippet.sha256 == "READ_UNAVAILABLE" {
                continue;
            }
            if let Some(previous) = hashes.insert(&snippet.path, &snippet.sha256)
                && previous != &snippet.sha256
            {
                return Err(self.stale_search_error(&snippet.path).into());
            }
        }
        if let Some(path) = self.stale_snippet_path(&snippets)? {
            return Err(self.stale_search_error(&path).into());
        }
        let mut snippets_value = serde_json::to_value(&snippets)?;
        if compact {
            self.annotate_read_snippets_value(&mut snippets_value, None);
        }
        let value = json!({"root":self.spec.root,"snippets":snippets_value,"complete":pending.is_empty(),
            "next_ranges":pending,"page":true,
            "notice":"Explicit read page, not an implicit complete batch. Continue with page=true and next_ranges. Compare whole-file hashes across pages; if they differ restart the read. No atomic multi-page filesystem view."});
        if serde_json::to_vec(&value)?.len() > crate::workspace::MAX_RESPONSE {
            return Err(invalid(
                "READ_PAGE_LIMIT: page metadata exceeds256KiB; request fewer ranges",
            )
            .into());
        }
        Ok(value)
    }

    fn suggest_similar_paths(&self, missing: &str) -> Vec<&str> {
        let req_path = Path::new(missing);
        let Some(file_name) = req_path.file_name().and_then(|n| n.to_str()) else {
            return Vec::new();
        };
        let stem = req_path.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
        let parent_str = req_path.parent().and_then(|p| p.to_str()).unwrap_or("");
        let mut same_dir_stem = Vec::new();
        let mut same_filename = Vec::new();
        let mut same_dir_siblings = Vec::new();
        for indexed in self.resident.paths.keys() {
            let p = Path::new(indexed.as_ref());
            let idx_parent = p.parent().and_then(|pr| pr.to_str()).unwrap_or("");
            let idx_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let idx_stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !parent_str.is_empty() && idx_parent == parent_str && idx_stem == stem {
                same_dir_stem.push(indexed.as_ref());
            } else if idx_name == file_name {
                same_filename.push(indexed.as_ref());
            } else if !parent_str.is_empty()
                && idx_parent == parent_str
                && idx_name != "__init__.py"
                && same_dir_siblings.len() < 3
            {
                same_dir_siblings.push(indexed.as_ref());
            }
        }
        same_dir_stem.extend(same_filename);
        if same_dir_stem.is_empty() {
            same_dir_stem.extend(same_dir_siblings);
        }
        same_dir_stem.truncate(3);
        same_dir_stem
    }

    fn plan_read_ranges(&self, request: &ReadRequest) -> Result<Vec<crate::context::ReadRange>> {
        plan_read_ranges_for_resident(&self.resident, request)
    }

    fn synchronize_or_block(&mut self, strict: bool) -> Result<()> {
        if let Err(error) = self.synchronize(strict) {
            self.blocked = Some(error.to_string());
            return Err(error);
        }
        Ok(())
    }

    fn record_read_history(&mut self, path: &str, sha256: &str, start: usize, end: usize) {
        if sha256 == "READ_UNAVAILABLE" {
            return;
        }
        let now = Instant::now();
        let caller = self.active_caller_id;
        let short_sha = compact_sha(sha256);
        if let Some(existing) = self
            .recent_read_history
            .iter_mut()
            .find(|(cid, p, h, pst, pen, _)| {
                *cid == caller
                    && p == path
                    && compact_sha(h) == short_sha
                    && *pst == start
                    && *pen == end
            })
        {
            existing.5 = now;
            return;
        }
        if self.recent_read_history.len() >= READ_HISTORY_MAX_ENTRIES {
            self.recent_read_history
                .retain(|entry| entry.5.elapsed() <= READ_HISTORY_TTL);
            while self.recent_read_history.len() >= READ_HISTORY_MAX_ENTRIES {
                self.recent_read_history.pop_front();
            }
        }
        self.recent_read_history
            .push_back((caller, path.to_owned(), short_sha.to_owned(), start, end, now));
    }

    fn find_overlap_notice(
        &mut self,
        path: &str,
        sha256: &str,
        start: usize,
        end: usize,
    ) -> Option<String> {
        if sha256 == "READ_UNAVAILABLE" {
            return None;
        }
        let now = Instant::now();
        let caller = self.active_caller_id;
        let req_sha = compact_sha(sha256);
        self.recent_elided_spans
            .retain(|entry| entry.5.elapsed() <= READ_ELISION_ESCAPE_TTL);
        if let Some(elided_pos) = self
            .recent_elided_spans
            .iter()
            .position(|(cid, p, h, est, een, _)| {
                *cid == caller
                    && p == path
                    && compact_sha(h) == req_sha
                    && *est <= end
                    && *een >= start
            })
        {
            self.recent_elided_spans.remove(elided_pos);
            return None;
        }
        let req_len = end.saturating_sub(start).saturating_add(1);
        let mut overlap_found: Option<(usize, usize, usize, usize, usize)> = None;
        for (cid, p, h, pst, pen, recorded_at) in &self.recent_read_history {
            if recorded_at.elapsed() > READ_HISTORY_TTL {
                continue;
            }
            if *cid == caller && p == path && compact_sha(h) == req_sha {
                let ov_s = start.max(*pst);
                let ov_e = end.min(*pen);
                if ov_e >= ov_s {
                    let ov_len = ov_e - ov_s + 1;
                    let full_subset = ov_s == start && ov_e == end;
                    let heavy_partial =
                        ov_len >= 10 || (ov_len >= 8 && ov_len * 3 >= req_len * 2);
                    if (full_subset && ov_len >= 8) || heavy_partial {
                        let is_better = overlap_found
                            .is_none_or(|(_, _, _, _, best_len)| ov_len > best_len);
                        if is_better {
                            overlap_found = Some((ov_s, ov_e, *pst, *pen, ov_len));
                        }
                    }
                }
            }
        }
        overlap_found.map(|(ov_s, ov_e, pst, pen, _)| {
            if self.recent_elided_spans.len() >= 128 {
                self.recent_elided_spans.pop_front();
            }
            self.recent_elided_spans.push_back((
                caller,
                path.to_owned(),
                req_sha.to_owned(),
                start,
                end,
                now,
            ));
            format!(
                "OVERLAP_READ: lines {ov_s}..{ov_e} already read in {pst}..{pen} (sha256 unchanged); reuse context"
            )
        })
    }

    fn build_outline_read_json(
        &mut self,
        request: &ReadRequest,
        envelope_root: Option<&Path>,
    ) -> Result<Box<serde_json::value::RawValue>> {
        if request.ranges.is_empty() || request.ranges.len() > 64 {
            return Err(invalid("provide 1..64 ranges").into());
        }
        let ws = self.workspace()?.into_owned();
        #[derive(serde::Serialize)]
        struct OutlineSnippet {
            path: String,
            start: usize,
            end: usize,
            sha256: String,
            lines: Vec<String>,
            notice: String,
        }
        let mut seen_paths = BTreeSet::new();
        let mut out = Vec::new();
        for range in &request.ranges {
            let norm = crate::workspace::normalize(Path::new(&range.path));
            crate::workspace::safe_relative(&norm)?;
            let key = norm.to_string_lossy().into_owned();
            if !seen_paths.insert(key.clone()) {
                continue;
            }
            let is_md = key.ends_with(".md")
                || key.ends_with(".markdown")
                || key.ends_with(".mdx")
                || key.ends_with(".adoc");
            let (entries, sha256, total_lines, raw_bytes) =
                if let Some(&doc_id) = self.resident.paths.get(key.as_str()) {
                    let entries = self.cached_outline_for_doc(doc_id, is_md);
                    let doc = &self.resident.documents[doc_id];
                    (
                        entries,
                        doc.sha256_hex.to_string(),
                        doc.starts.len(),
                        doc.text.len().max(1),
                    )
                } else {
                    let clamped_fallback = crate::context::ReadRange {
                        path: key.clone(),
                        start: 1,
                        end: 500,
                    };
                    let snippets =
                        crate::context::read_many(&ws, std::slice::from_ref(&clamped_fallback))?;
                    let s = snippets
                        .into_iter()
                        .next()
                        .ok_or_else(|| invalid(format!("missing file: {key}")))?;
                    let n = s.lines.len();
                    let text = s.lines.join("\n");
                    let raw_len = text.len().max(1);
                    let entries = Arc::new(crate::doc_outline::extract_compact_outline(
                        &text, is_md, 128,
                    ));
                    (entries, s.sha256, n, raw_len)
                };
            let lines: Vec<String> = entries
                .iter()
                .map(|e| format!("L{}:{}", e.line, e.label))
                .collect();
            let out_bytes: usize = lines.iter().map(|l| l.len() + 4).sum();
            let saved_pct = (100.0 * (1.0 - (out_bytes as f64 / raw_bytes as f64))).clamp(0.0, 99.9);
            let notice = format!(
                "OUTLINE_MODE: {} symbols/headings extracted from {} lines (~{:.1}% bytes saved); jump via symbol=\"<name>\" or narrow ranges (<=150L).",
                entries.len(),
                total_lines,
                saved_pct
            );
            out.push(OutlineSnippet {
                path: key,
                start: 1,
                end: total_lines.max(1),
                sha256: compact_sha(&sha256).to_owned(),
                lines,
                notice,
            });
        }
        serialize_wire_json(&out, envelope_root, 256 + out.len() * 256)
    }

    fn compute_single_snippet_notice(
        &mut self,
        path: &str,
        sha256: &str,
        bounds: (usize, usize, usize),
        flags: (bool, bool, usize),
        clamped_req: Option<(usize, usize, usize)>,
    ) -> Option<String> {
        let (start, end, item_bytes) = bounds;
        let (is_batch_call, first_in_call, record_budget) = flags;
        if sha256 == "READ_UNAVAILABLE" {
            return None;
        }
        let doc_id = self.resident.paths.get(path).copied();
        let total_lines = doc_id.map_or(end, |id| self.resident.documents[id].starts.len());
        let mut notes = Vec::new();
        if let Some((req_s, req_e, tot)) = clamped_req {
            notes.push(format!(
                "EOF_CLAMPED: requested {req_s}..{req_e} exceeds total_lines={tot}; returned valid_tail {start}..{end} (EOF)"
            ));
        } else if end >= total_lines && total_lines > 1 {
            notes.push(format!(
                "EOF: total_lines={total_lines} (no lines beyond {total_lines})"
            ));
        }
        let caller = self.active_caller_id;
        if record_budget > 0 {
            if let Some(ov_notice) = self.find_overlap_notice(path, sha256, start, end) {
                notes.push(ov_notice);
            }
            // Only record up to the lines guaranteed to fit inside the per-call remaining
            // recording budget (capped below the tightest dynamic inline budget of 3.6KiB),
            // so lines deferred into `next_ranges` are never falsely elided as OVERLAP_READ.
            let delivered_end = if let Some(id) = doc_id {
                let doc = &self.resident.documents[id];
                let max_line = end.min(doc.starts.len());
                if start >= 1 && start <= max_line {
                    let mut acc = 256usize.saturating_add(path.len());
                    let mut last_fit: Option<usize> = None;
                    for line_no in start..=max_line {
                        let line_cost = json_escaped_line_cost(doc.line(line_no - 1));
                        if acc.saturating_add(line_cost) > record_budget {
                            break;
                        }
                        acc = acc.saturating_add(line_cost);
                        last_fit = Some(line_no);
                    }
                    last_fit
                } else {
                    None
                }
            } else {
                (item_bytes <= record_budget).then_some(end)
            };
            if let Some(del_end) = delivered_end {
                self.record_read_history(path, sha256, start, del_end);
            }
        }

        let streak_key = (caller, path.to_owned());
        if self.file_read_streaks.len() >= 256 && !self.file_read_streaks.contains_key(&streak_key)
        {
            self.file_read_streaks
                .retain(|_, (_, _, _, last_at)| last_at.elapsed() <= Duration::from_secs(300));
            if self.file_read_streaks.len() >= 256 {
                let mut oldest: Vec<((u64, String), Instant)> = self
                    .file_read_streaks
                    .iter()
                    .map(|(k, v)| (k.clone(), v.3))
                    .collect();
                oldest.sort_unstable_by_key(|(_, ts)| *ts);
                for (k, _) in oldest.into_iter().take(128) {
                    self.file_read_streaks.remove(&k);
                }
            }
        }
        let now_inst = Instant::now();
        let streak = if is_batch_call {
            self.file_read_streaks
                .insert(streak_key, (start, end, 1, now_inst));
            1
        } else if !first_in_call {
            1
        } else {
            let next_streak = match self.file_read_streaks.get(&streak_key) {
                Some(&(prev_s, prev_e, prev_streak, last_at))
                    if last_at.elapsed() <= Duration::from_secs(300)
                        && start <= prev_e.saturating_add(25)
                        && end > prev_s =>
                {
                    prev_streak.saturating_add(1)
                }
                _ => 1,
            };
            self.file_read_streaks
                .insert(streak_key, (start, end, next_streak, now_inst));
            next_streak
        };
        let span = end.saturating_sub(start).saturating_add(1);
        if streak >= 2
            && end < total_lines
            && total_lines > 120
            && let Some(id) = doc_id
        {
            let doc = &self.resident.documents[id];
            let max_syms = if streak >= 3 { 12 } else { 8 };
            let outline = extract_unread_outline(doc, end, max_syms);
            if !outline.is_empty() {
                let stop_cue = if streak >= 3 {
                    "STOP_SLICING => outline=true|symbol|code_context"
                } else {
                    "use outline=true/symbol/code_context"
                };
                notes.push(format!(
                    "SEQUENTIAL_SLICE #{streak} ({start}..{end} of {total_lines}): unread_outline=[{}] — {stop_cue}",
                    outline.join(", ")
                ));
            }
        } else if streak == 1
            && !is_batch_call
            && end < total_lines
            && total_lines > 120
            && (start == 1 || span > 80)
            && let Some(id) = doc_id
        {
            let doc = &self.resident.documents[id];
            let outline = extract_unread_outline(doc, end, 5);
            if !outline.is_empty() {
                notes.push(format!(
                    "PARTIAL_READ ({start}..{end} of {total_lines}): unread_outline=[{}] — outline=true/symbol",
                    outline.join(", ")
                ));
            }
        }
        (!notes.is_empty()).then(|| notes.join(" | "))
    }

    fn compute_read_snippet_notices(
        &mut self,
        snippets: &[Snippet],
        clamped_req: Option<(usize, usize, usize)>,
    ) -> Vec<Option<String>> {
        let is_batch_call = snippets.len() > 1;
        let caller = self.active_caller_id;
        if is_batch_call {
            self.single_range_read_streaks.remove(&caller);
        } else if snippets.len() == 1 && clamped_req.is_none() {
            if self.single_range_read_streaks.len() >= 128 {
                self.single_range_read_streaks.clear();
            }
            *self.single_range_read_streaks.entry(caller).or_insert(0) += 1;
        }
        let mut seen_in_call: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(snippets.len());
        let mut out = Vec::with_capacity(snippets.len());
        let mut remaining_record_budget = self.safe_inline_record_budget();
        for (idx, s) in snippets.iter().enumerate() {
            let item_bytes = 96
                + s.path.len()
                + s.lines.iter().map(|l| json_escaped_line_cost(l)).sum::<usize>();
            // idx=0 records only lines fitting inside remaining_record_budget; later snippets
            // only record when the whole snippet fits so tail ranges deferred to `next_ranges`
            // are never pre-recorded as delivered.
            let record_budget = if idx == 0 || item_bytes <= remaining_record_budget {
                remaining_record_budget
            } else {
                0
            };
            let first_in_call = seen_in_call.insert(s.path.as_str());
            let mut notice = self.compute_single_snippet_notice(
                &s.path,
                &s.sha256,
                (s.start, s.end, item_bytes),
                (is_batch_call, first_in_call, record_budget),
                clamped_req,
            );
            remaining_record_budget = remaining_record_budget.saturating_sub(
                record_budget_deduction(
                    notice.as_deref(),
                    s.path.len(),
                    s.start,
                    s.end,
                    item_bytes,
                ),
            );
            if idx == 0
                && !is_batch_call
                && notice.is_none()
                && self.single_range_read_streaks.get(&caller).copied().unwrap_or(0) >= 3
                && !self.batch_tip_notified_callers.contains(&caller)
            {
                if self.batch_tip_notified_callers.len() >= 128 {
                    self.batch_tip_notified_callers.clear();
                }
                self.batch_tip_notified_callers.insert(caller);
                self.single_range_read_streaks.remove(&caller);
                notice = Some(
                    "TIP: 3 consecutive 1-range reads — batch multi-ranges in 1 code_read, or use outline=true / symbol=\"...\" / code_context(patterns:[..<=8])."
                        .to_owned(),
                );
            }
            if idx == 0
                && !notice
                    .as_deref()
                    .is_some_and(|n| n.contains("OVERLAP_READ:"))
            {
                let span = s.end.saturating_sub(s.start).saturating_add(1);
                if let Some(tip) = self.maybe_read_efficiency_tip(&s.path, span, is_batch_call) {
                    notice = Some(match notice {
                        Some(existing) => format!("{existing} | {tip}"),
                        None => tip,
                    });
                }
            }
            out.push(notice);
        }
        out
    }

    fn record_grep_paths<'a>(&mut self, paths: impl Iterator<Item = &'a str>) {
        let caller = self.active_caller_id;
        let mut set = BTreeSet::new();
        for p in paths {
            set.insert(p.to_owned());
            if set.len() >= 16 {
                break;
            }
        }
        if set.is_empty() {
            return;
        }
        if self.recent_grep_paths.len() >= 128 && !self.recent_grep_paths.contains_key(&caller) {
            self.recent_grep_paths
                .retain(|_, (_, ts)| ts.elapsed() <= Duration::from_secs(30));
            if self.recent_grep_paths.len() >= 128 {
                let oldest: Vec<u64> = self.recent_grep_paths.keys().take(64).copied().collect();
                for k in oldest {
                    self.recent_grep_paths.remove(&k);
                }
            }
        }
        self.recent_grep_paths.insert(caller, (set, Instant::now()));
    }

    fn maybe_read_efficiency_tip(
        &mut self,
        path: &str,
        span: usize,
        is_batch_call: bool,
    ) -> Option<String> {
        let caller = self.active_caller_id;
        let grep_hit = self
            .recent_grep_paths
            .get(&caller)
            .is_some_and(|(paths, ts)| {
                ts.elapsed() <= Duration::from_secs(30) && paths.contains(path)
            });
        if grep_hit && !self.grep_read_tip_notified_callers.contains(&caller) {
            if self.grep_read_tip_notified_callers.len() >= 128 {
                let oldest: Vec<u64> = self
                    .grep_read_tip_notified_callers
                    .iter()
                    .take(64)
                    .copied()
                    .collect();
                for k in oldest {
                    self.grep_read_tip_notified_callers.remove(&k);
                }
            }
            self.grep_read_tip_notified_callers.insert(caller);
            self.recent_grep_paths.remove(&caller);
            return Some(
                "TIP: grep+read on same file => 1-turn code_context(paths=[..],radius=25)."
                    .to_owned(),
            );
        }
        if !is_batch_call
            && span >= 120
            && !self.wide_read_tip_notified_callers.contains(&caller)
        {
            if self.wide_read_tip_notified_callers.len() >= 128 {
                let oldest: Vec<u64> = self
                    .wide_read_tip_notified_callers
                    .iter()
                    .take(64)
                    .copied()
                    .collect();
                for k in oldest {
                    self.wide_read_tip_notified_callers.remove(&k);
                }
            }
            self.wide_read_tip_notified_callers.insert(caller);
            return Some(
                "TIP: wide range read => outline=true|symbol|compress=true (<8KiB).".to_owned(),
            );
        }
        None
    }

    fn annotate_read_snippets_value(
        &mut self,
        snippets_val: &mut Value,
        clamped_req: Option<(usize, usize, usize)>,
    ) {
        let Some(items) = snippets_val.as_array_mut() else {
            return;
        };
        let is_batch_call = items.len() > 1;
        let mut seen_in_call: BTreeSet<String> = BTreeSet::new();
        let mut remaining_record_budget = self.safe_inline_record_budget();
        for (idx, item) in items.iter_mut().enumerate() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let Some(path) = obj.get("path").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let Some(sha256) = obj.get("sha256").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let start = obj.get("start").and_then(Value::as_u64).unwrap_or(1) as usize;
            let end = obj
                .get("end")
                .and_then(Value::as_u64)
                .unwrap_or(start as u64) as usize;
            let line_bytes: usize = obj
                .get("lines")
                .and_then(Value::as_array)
                .map_or(0, |arr| {
                    arr.iter()
                        .map(|v| v.as_str().map_or(4, json_escaped_line_cost))
                        .sum()
                });
            let item_bytes = 96 + path.len() + line_bytes;
            let record_budget = if idx == 0 || item_bytes <= remaining_record_budget {
                remaining_record_budget
            } else {
                0
            };
            let first_in_call = seen_in_call.insert(path.clone());
            let joined = self.compute_single_snippet_notice(
                &path,
                &sha256,
                (start, end, item_bytes),
                (is_batch_call, first_in_call, record_budget),
                clamped_req,
            );
            remaining_record_budget = remaining_record_budget.saturating_sub(
                record_budget_deduction(
                    joined.as_deref(),
                    path.len(),
                    start,
                    end,
                    item_bytes,
                ),
            );
            if let Some(joined) = joined {
                obj.insert("notice".into(), Value::String(joined));
            }
            if sha256.len() == 64 {
                obj.insert("sha256".into(), Value::String(compact_sha(&sha256).to_owned()));
            }
        }
    }
}

#[inline]
fn compact_sha(sha: &str) -> &str {
    if sha.len() == 64 { &sha[..12] } else { sha }
}

/// Truncates oversized compact `code_grep` lines to `max_bytes` centered around the matched
/// literal when located beyond the leading window, preserving match visibility while slashing
/// long/minified-line token bloat by >50%.
fn truncate_grep_line_centered<'a>(
    line: &'a str,
    pattern: &str,
    regex: bool,
    ignore_case: bool,
    max_bytes: usize,
) -> std::borrow::Cow<'a, str> {
    if line.len() <= max_bytes {
        return std::borrow::Cow::Borrowed(line);
    }
    let hit_pos = if !regex && !pattern.is_empty() {
        if ignore_case {
            line.to_ascii_lowercase()
                .find(&pattern.to_ascii_lowercase())
        } else {
            line.find(pattern)
        }
    } else {
        None
    };
    if let Some(pos) = hit_pos
        && pos > max_bytes / 2
    {
        let half = max_bytes / 2;
        let raw_start = pos.saturating_sub(half);
        let mut start = line.floor_char_boundary(raw_start);
        while start < line.len() && !line.is_char_boundary(start) {
            start += 1;
        }
        let raw_end = (start + max_bytes).min(line.len());
        let end = line.floor_char_boundary(raw_end);
        let prefix = if start > 0 { "..." } else { "" };
        let suffix = if end < line.len() { "..." } else { "" };
        return std::borrow::Cow::Owned(format!("{prefix}{}{suffix}", &line[start..end]));
    }
    let end = line.floor_char_boundary(max_bytes);
    std::borrow::Cow::Owned(format!("{}...", &line[..end]))
}

fn is_zero_capped(value: &usize) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
struct FreshnessRef<'a> {
    basis: &'static str,
    generation: u64,
    returned_file_check: &'a str,
    full_disk_verified: bool,
    notice: &'static str,
    #[serde(skip_serializing_if = "is_zero_capped")]
    inventory_capped_files: usize,
}

fn serialize_wire_json<T: serde::Serialize>(
    data: &T,
    envelope_root: Option<&Path>,
    capacity: usize,
) -> Result<Box<serde_json::value::RawValue>> {
    let mut buf = Vec::with_capacity(capacity);
    if let Some(root) = envelope_root {
        #[derive(serde::Serialize)]
        struct RootEnvelope<'a, D: serde::Serialize + ?Sized> {
            root: &'a Path,
            data: &'a D,
        }
        serde_json::to_writer(&mut buf, &RootEnvelope { root, data })?;
    } else {
        serde_json::to_writer(&mut buf, data)?;
    }
    let json_str = String::from_utf8(buf)?;
    Ok(serde_json::value::RawValue::from_string(json_str)?)
}

fn extract_unread_outline(
    doc: &crate::resident::Document,
    from_line_1based: usize,
    max_items: usize,
) -> Vec<String> {
    const PREFIXES: &[&str] = &[
        "pub fn ",
        "pub(crate) fn ",
        "pub async fn ",
        "async fn ",
        "fn ",
        "def ",
        "async def ",
        "class ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub trait ",
        "trait ",
        "impl ",
        "export function ",
        "export async function ",
        "export class ",
        "export interface ",
        "interface ",
        "## ",
    ];
    let mut entries = Vec::new();
    let total = doc.starts.len();
    for idx in from_line_1based..total {
        let trimmed = doc.line(idx).trim_start();
        if PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
            let head = trimmed
                .split(['{', '(', ':'])
                .next()
                .unwrap_or(trimmed)
                .trim();
            let compact_head: String = head.chars().take(48).collect();
            if !compact_head.is_empty() {
                entries.push(crate::doc_outline::OutlineEntry {
                    line: idx + 1,
                    label: compact_head,
                });
                if entries.len() >= max_items {
                    break;
                }
            }
        }
    }
    let formatted = crate::doc_outline::format_compact_outline(&entries, 512);
    if formatted.is_empty() {
        return Vec::new();
    }
    formatted
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(", ")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn looks_like_unintended_literal_regex(pattern: &str, regex: bool) -> bool {
    if regex || pattern.len() < 3 {
        return false;
    }
    pattern.contains("\\s")
        || pattern.contains("\\b")
        || pattern.contains("\\w")
        || pattern.contains("\\d")
        || pattern.contains(".*")
        || pattern.contains(".+")
        || pattern.contains("(?:")
        || (pattern.contains('|')
            && !pattern.contains("||")
            && !pattern.contains("| ")
            && !pattern.contains(" |"))
}

fn append_regex_hint(freshness: &mut Value) {
    if let Some(notice) = freshness.get("notice").and_then(Value::as_str) {
        let updated = format!(
            "{notice} (Pattern contains regex syntax with regex=false; set regex=true if a regular expression was intended.)"
        );
        freshness["notice"] = Value::String(updated);
    }
}

fn plan_read_ranges_for_resident(
    resident: &Resident,
    request: &ReadRequest,
) -> Result<Vec<crate::context::ReadRange>> {
    if !request.split_ranges {
        return Ok(request.ranges.clone());
    }
    let mut planned: Vec<crate::context::ReadRange> = Vec::new();
    let mut reached_eof_paths: BTreeSet<String> = BTreeSet::new();
    for range in &request.ranges {
        let path = crate::workspace::normalize(std::path::Path::new(&range.path));
        let path_key = path.to_string_lossy().into_owned();
        let doc_lines = resident
            .paths
            .get(path_key.as_str())
            .map(|id| resident.documents[*id].starts.len());
        if doc_lines == Some(0) && range.start == 1 {
            if reached_eof_paths.insert(path_key) {
                if planned.len() >= 64 {
                    return Err(invalid(format!("READ_PLAN_TOO_LARGE path={}: more than64segments required; split the request into fewer ranges. No partial result returned.", range.path)).into());
                }
                planned.push(crate::context::ReadRange {
                    path: range.path.clone(),
                    start: 1,
                    end: 1,
                });
            }
            continue;
        }
        if let Some(lines) = doc_lines
            && range.start > lines
            && reached_eof_paths.contains(&path_key)
        {
            continue;
        }
        let end = doc_lines
            .filter(|lines| *lines >= range.start)
            .map_or(range.end.min(range.start.saturating_add(499)), |lines| {
                if range.end >= lines {
                    reached_eof_paths.insert(path_key);
                }
                range.end.min(lines)
            });
        let mut start = range.start;
        while start <= end {
            if planned.len() >= 64 {
                return Err(invalid(format!("READ_PLAN_TOO_LARGE path={}: more than64segments required; split the request into fewer ranges. No partial result returned.", range.path)).into());
            }
            let stop = end.min(start.saturating_add(499));
            planned.push(crate::context::ReadRange {
                path: range.path.clone(),
                start,
                end: stop,
            });
            if stop == usize::MAX {
                break;
            }
            start = stop + 1;
        }
    }
    Ok(planned)
}

pub(crate) type ColdReadPolicyCache = BTreeMap<
    PathBuf,
    (
        Spec,
        crate::workspace::Workspace,
        crate::workspace::CandidatePolicy,
    ),
>;

struct ColdReadLoader<'a> {
    spec: &'a Spec,
    workspace: &'a crate::workspace::Workspace,
    policy: &'a crate::workspace::CandidatePolicy,
    dir_admitted: BTreeMap<String, std::collections::HashSet<PathBuf>>,
    checked_dirs: std::collections::HashSet<PathBuf>,
    docs: BTreeMap<String, crate::resident::Document>,
}

impl<'a> ColdReadLoader<'a> {
    fn new(
        spec: &'a Spec,
        workspace: &'a crate::workspace::Workspace,
        policy: &'a crate::workspace::CandidatePolicy,
    ) -> Self {
        Self {
            spec,
            workspace,
            policy,
            dir_admitted: BTreeMap::new(),
            checked_dirs: std::collections::HashSet::new(),
            docs: BTreeMap::new(),
        }
    }

    fn is_admitted_in_parent(&mut self, rel: &Path) -> Result<bool> {
        let parent = rel.parent().unwrap_or(Path::new(""));
        let target = if parent.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            parent.to_string_lossy().into_owned()
        };
        if !self.dir_admitted.contains_key(&target) {
            let inventory = self.workspace.files_limited_at_skip_oversized(
                &self.spec.policy,
                std::slice::from_ref(&target),
                true,
            )?;
            self.dir_admitted.insert(target.clone(), inventory.files);
        }
        Ok(self.dir_admitted[&target].contains(rel))
    }

    fn ensure_loaded_or_reason(&mut self, raw_path: &str) -> Result<Option<&'static str>> {
        match self.policy.candidate_path(raw_path) {
            Ok(true) => {}
            Ok(false) => {
                let reason = self
                    .policy
                    .rejection_reason(raw_path)?
                    .unwrap_or("not_admitted");
                if reason == "unsupported_glob" {
                    let rel = crate::workspace::normalize(Path::new(raw_path));
                    if std::fs::symlink_metadata(self.spec.root.join(&rel))
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    {
                        let dir_glob = if rel.as_os_str().is_empty() || rel == Path::new(".") {
                            "*".to_owned()
                        } else {
                            format!("{}/**", rel.display())
                        };
                        return Err(invalid(format!(
                            "READ_TARGET_IS_DIRECTORY root={} path={raw_path}: code_read reads files, not directories. Use code_files(glob=\"{dir_glob}\") to list files under this directory.",
                            self.spec.root.display(),
                        ))
                        .into());
                    }
                }
                let migrate_hint = if reason == "unsupported_glob" {
                    format!(
                        " (To admit standard source/config globs on a legacy registration, run: cctx --root {} migrate --apply)",
                        self.spec.root.display()
                    )
                } else {
                    String::new()
                };
                return Err(invalid(format!(
                    "READ_POLICY_DENIED root={} path={raw_path} reason={reason}: no source was read. Do not retry this target with context/search/read or switch CCTX transports. Use a host policy-aware read only if allowed; do not widen access automatically.{migrate_hint}",
                    self.spec.root.display(),
                ))
                .into());
            }
            Err(error) => return Err(error),
        }
        let rel = crate::workspace::normalize(Path::new(raw_path));
        let key = rel
            .to_str()
            .ok_or_else(|| invalid("non-UTF8 path"))?
            .to_owned();
        if self.docs.contains_key(&key) {
            return Ok(None);
        }
        match std::fs::symlink_metadata(self.workspace.root.join(&rel)) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(Some("symlink_not_allowed")),
            Ok(meta)
                if !crate::cold_start_planner::should_serve_cold_direct_read(
                    meta.len(),
                    self.spec.policy.max_file_bytes as u64,
                ) =>
            {
                return Ok(Some("exceeds_max_file_bytes"));
            }
            Ok(meta) if !meta.is_file() => return Ok(Some("ignored_by_discovery")),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some("missing_on_disk"));
            }
            Err(error) => return Err(error.into()),
        }
        if let Err(err) = self
            .workspace
            .check_parent_symlinks_cached(&rel, &mut self.checked_dirs)
        {
            if err.to_string().contains("symlinks are unsupported") {
                return Ok(Some("symlink_not_allowed"));
            }
            return Err(err);
        }
        if !self.is_admitted_in_parent(&rel)? {
            return Ok(Some("ignored_by_discovery"));
        }
        let bytes = match self
            .workspace
            .read_known_with_limit(&rel, self.spec.policy.max_file_bytes)
        {
            Ok(bytes) => bytes,
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("max_file_bytes") {
                    return Ok(Some("exceeds_max_file_bytes"));
                }
                if msg.contains("binary file") {
                    return Err(err);
                }
                return Ok(Some("missing_on_disk"));
            }
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return Err(invalid(format!(
                "binary file or file larger than configured limit is unsupported: {}",
                rel.display()
            ))
            .into());
        };
        use sha2::{Digest, Sha256};
        let sha256: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        let sha256_hex = crate::resident::digest_hex_arc(&sha256);
        let starts = crate::resident::build_line_starts(&text)?;
        self.docs.insert(
            key.clone(),
            crate::resident::Document {
                path: Arc::from(key.as_str()),
                text,
                starts,
                sha256,
                sha256_hex,
            },
        );
        Ok(None)
    }

    fn read_verified_ranges(
        &mut self,
        ranges: &[crate::context::ReadRange],
        split_ranges: bool,
    ) -> Result<Vec<Snippet>> {
        if split_ranges {
            if ranges.is_empty()
                || ranges.len() > 64
                || ranges.iter().any(|r| r.start == 0 || r.end < r.start)
            {
                return Err(invalid(
                    "READ_RANGE_LIMIT: provide1..64 valid1-based inclusive ranges",
                )
                .into());
            }
        } else {
            crate::context::validate_ranges(ranges)?;
        }
        let mut requested = BTreeSet::new();
        for range in ranges {
            if !self.policy.candidate_path(&range.path)? {
                let _ = self.ensure_loaded_or_reason(&range.path)?;
            }
            let norm = crate::workspace::normalize(Path::new(&range.path));
            requested.insert(norm.to_string_lossy().into_owned());
        }
        let mut reasons = Vec::new();
        for path in &requested {
            if let Some(reason) = self.ensure_loaded_or_reason(path)?
                && reasons.len() < 8
            {
                reasons.push(format!("path={path} reason={reason}"));
            }
        }
        if !reasons.is_empty() {
            let valid_loaded: Vec<&str> = requested
                .iter()
                .filter(|p| self.docs.contains_key(p.as_str()))
                .take(8)
                .map(String::as_str)
                .collect();
            let valid_hint = if valid_loaded.is_empty() {
                String::new()
            } else {
                format!(" Valid indexed members in this batch: [{}].", valid_loaded.join(", "))
            };
            return Err(invalid(format!(
                "READ_UNAVAILABLE root={}: file is unavailable after automatic recovery; {}. Batch failed atomically; no partial success. Discover actual paths with code_files/code_context; use a host policy-aware read for permitted non-indexed files. Do not repeat missing/excluded paths.{}{}",
                self.spec.root.display(),
                reasons.join("; "),
                valid_hint,
                if requested.len() > 8 {
                    " Additional requested paths omitted from this diagnostic."
                } else {
                    ""
                }
            ))
            .into());
        }
        let docs: Vec<crate::resident::Document> = requested
            .iter()
            .filter_map(|p| self.docs.get(p).cloned())
            .collect();
        let temp_resident = Resident::from_admitted_documents(self.spec.policy.clone(), docs);
        let planned = plan_read_ranges_for_resident(
            &temp_resident,
            &ReadRequest {
                ranges: ranges.to_vec(),
                split_ranges,
                page: false,
                outline: false,
                compress: false,
                symbol: None,
            },
        )?;
        temp_resident.read_many(&planned)
    }

    fn annotate_cold_snippets(
        &self,
        snippets_val: &mut Value,
        clamped_req: Option<(usize, usize, usize)>,
    ) {
        let Some(items) = snippets_val.as_array_mut() else {
            return;
        };
        let is_batch_call = items.len() > 1;
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let Some(path) = obj.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(sha256) = obj.get("sha256").and_then(Value::as_str) else {
                continue;
            };
            if sha256 == "READ_UNAVAILABLE" {
                continue;
            }
            let start = obj.get("start").and_then(Value::as_u64).unwrap_or(1) as usize;
            let end = obj
                .get("end")
                .and_then(Value::as_u64)
                .unwrap_or(start as u64) as usize;
            let doc = self.docs.get(path);
            let total_lines = doc.map_or(end, |d| d.starts.len());
            let mut notes = Vec::new();
            if let Some((req_s, req_e, tot)) = clamped_req {
                notes.push(format!(
                    "EOF_CLAMPED: requested {req_s}..{req_e} exceeds total_lines={tot}; returned valid_tail {start}..{end} (EOF)"
                ));
            } else if end >= total_lines && total_lines > 1 {
                notes.push(format!(
                    "EOF: total_lines={total_lines} (no lines beyond {total_lines})"
                ));
            } else if !is_batch_call
                && end < total_lines
                && total_lines > 120
                && (start == 1 || end.saturating_sub(start).saturating_add(1) > 80)
                && let Some(doc) = doc
            {
                let outline = extract_unread_outline(doc, end, 5);
                if !outline.is_empty() {
                    notes.push(format!(
                        "PARTIAL_READ ({start}..{end} of {total_lines}): unread_outline=[{}] — outline=true/symbol",
                        outline.join(", ")
                    ));
                }
            }
            if !notes.is_empty() {
                obj.insert("notice".into(), Value::String(notes.join(" | ")));
            }
        }
    }
}

fn normalize_cold_read_arguments(loader: &mut ColdReadLoader<'_>, arguments: &mut Value) {
    let Some(root_str) = loader.spec.root.to_str().map(str::to_owned) else {
        return;
    };
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));
    let root_basename_prefix = loader
        .spec
        .root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(|n| format!("{n}/"));
    let root_path = loader.spec.root.clone();
    let strip_one = |raw: &mut String| {
        let trimmed = raw.trim();
        if trimmed.len() >= 2
            && ((trimmed.starts_with('`') && trimmed.ends_with('`'))
                || (trimmed.starts_with('"') && trimmed.ends_with('"'))
                || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
        {
            *raw = trimmed[1..trimmed.len() - 1].trim().to_owned();
        }
        if raw.starts_with('[')
            && let Some((_, rest)) = raw.split_once("](")
            && let Some(target) = rest.strip_suffix(')')
        {
            let mut target = target.trim();
            if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
                target = target[1..target.len() - 1].trim();
            }
            *raw = target.to_owned();
        }
        if let Some(rest) = raw.strip_prefix("file://") {
            *raw = rest.to_owned();
        }
        if raw.contains("%20") {
            *raw = raw.replace("%20", " ");
        }
        if !raw.starts_with('/') && !raw.starts_with("\\\\") && raw.contains('\\') {
            *raw = raw.replace('\\', "/");
        }
        if *raw == root_str {
            *raw = ".".into();
            return;
        }
        if let Some(rest) = raw.strip_prefix(&root_prefix)
            && !rest.is_empty()
        {
            *raw = rest.to_owned();
        }
        while let Some(rest) = raw.strip_prefix("./") {
            if !rest.is_empty() {
                *raw = rest.to_owned();
            } else {
                break;
            }
        }
        if !root_path.join(raw.as_str()).exists() {
            if let Some(ref b_prefix) = root_basename_prefix
                && let Some(rest) = raw.strip_prefix(b_prefix.as_str())
                && !rest.is_empty()
                && root_path.join(rest).exists()
            {
                *raw = rest.to_owned();
            } else if let Some(rest) = raw
                .strip_prefix("@/")
                .or_else(|| raw.strip_prefix("~/"))
                .or_else(|| raw.strip_prefix('#'))
                && !rest.is_empty()
            {
                let candidate = format!("src/{rest}");
                if root_path.join(&candidate).exists() {
                    *raw = candidate;
                }
            } else if let Some(rest) = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/"))
                && !rest.is_empty()
                && root_path.join(rest).exists()
            {
                *raw = rest.to_owned();
            }
        }
    };
    let Some(ranges) = arguments.get_mut("ranges").and_then(Value::as_array_mut) else {
        return;
    };
    let initial_len = ranges.len();
    let mut expanded_ranges = Vec::with_capacity(initial_len);
    for (idx, mut range) in ranges.drain(..).enumerate() {
        let mut md_anchor: Option<String> = None;
        if let Some(path_val) = range.get_mut("path")
            && let Some(text) = path_val.as_str()
        {
            let mut owned = text.to_owned();
            if let Some((base, frag)) = owned.rsplit_once('#') {
                let frag = frag.trim_end_matches(')').trim_end_matches('>');
                if !base.is_empty()
                    && !frag.is_empty()
                    && !frag.contains('/')
                    && !frag
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'L' | b'C'))
                {
                    md_anchor = Some(frag.to_owned());
                    owned = base.to_owned();
                }
            }
            strip_one(&mut owned);
            if owned != text {
                *path_val = Value::String(owned);
            }
        }
        if let Some(anchor) = md_anchor
            && let Some(path_str) = range.get("path").and_then(Value::as_str).map(str::to_owned)
            && crate::document::is_document_path(&path_str)
            && range.get("start").and_then(Value::as_u64).unwrap_or(1) == 1
            && loader.ensure_loaded_or_reason(&path_str).ok() == Some(None)
        {
            let norm_key = crate::workspace::normalize(Path::new(&path_str))
                .to_string_lossy()
                .into_owned();
            if let Some(doc) = loader.docs.get(&norm_key) {
                if anchor.eq_ignore_ascii_case("toc") || anchor.eq_ignore_ascii_case("outline") {
                    let remaining_after = initial_len.saturating_sub(idx + 1);
                    let budget = 64usize
                        .saturating_sub(expanded_ranges.len() + remaining_after)
                        .max(1);
                    let toc_ranges = crate::document::resolve_toc_ranges(&doc.text, budget);
                    if !toc_ranges.is_empty() {
                        for (s, e) in toc_ranges {
                            expanded_ranges.push(json!({
                                "path": path_str,
                                "start": s,
                                "end": e,
                            }));
                        }
                        continue;
                    }
                } else if let Some((sec_start, sec_end)) =
                    crate::document::resolve_markdown_anchor_range(&doc.text, &anchor)
                    && let Some(obj) = range.as_object_mut()
                {
                    obj.insert("start".into(), json!(sec_start));
                    obj.insert("end".into(), json!(sec_end));
                }
            }
        }
        expanded_ranges.push(range);
    }
    *ranges = expanded_ranges;
}

/// Serves `code_read` directly from verified live disk for a registered cold root while
/// background index loading proceeds asynchronously, preserving identical scope, glob,
/// exclusion, `.gitignore`, symlink, size, UTF-8/document, and paging contracts.
pub(crate) fn call_cold_direct_read(
    spec: &Spec,
    cache: &mut ColdReadPolicyCache,
    arguments: &mut Value,
    compact: bool,
    envelope_root: Option<&Path>,
) -> Result<Box<serde_json::value::RawValue>> {
    let needs_compile = cache
        .get(&spec.root)
        .is_none_or(|(saved_spec, _, _)| saved_spec != spec);
    if needs_compile {
        let workspace = spec.workspace()?;
        let policy = crate::workspace::CandidatePolicy::compile(workspace.candidate_policy_key())?;
        if cache.len() >= 16 && !cache.contains_key(&spec.root)
            && let Some(first_key) = cache.keys().next().cloned()
        {
            cache.remove(&first_key);
        }
        cache.insert(spec.root.clone(), (spec.clone(), workspace, policy));
    }
    let (_, workspace, policy) = cache.get(&spec.root).expect("compiled cold read policy");
    let mut loader = ColdReadLoader::new(spec, workspace, policy);
    normalize_cold_read_arguments(&mut loader, arguments);
    let request: ReadRequest = serde::Deserialize::deserialize(&*arguments)?;
    if request.page {
        crate::context::validate_ranges(
            &request
                .ranges
                .iter()
                .map(|r| crate::context::ReadRange {
                    path: r.path.clone(),
                    start: r.start,
                    end: r.start,
                })
                .collect::<Vec<_>>(),
        )?;
        let mut valid_ranges = Vec::with_capacity(request.ranges.len());
        let mut unavailable_snippets = Vec::new();
        let mut first_err: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        for range in &request.ranges {
            if range.end < range.start {
                return Err(invalid("read range end precedes start").into());
            }
            let probe = [crate::context::ReadRange {
                path: range.path.clone(),
                start: range.start,
                end: range.start,
            }];
            match loader.read_verified_ranges(&probe, false) {
                Ok(_) => valid_ranges.push(range.clone()),
                Err(err) if compact => {
                    let norm = crate::workspace::normalize(Path::new(&range.path));
                    let key = norm.to_string_lossy().into_owned();
                    let empty_sha = loader
                        .docs
                        .get(&key)
                        .filter(|d| d.starts.is_empty())
                        .map(|d| d.sha256_hex.to_string());
                    if let Some(sha) = empty_sha
                        && range.start == 1
                    {
                        unavailable_snippets.push(Snippet {
                            path: key,
                            start: 1,
                            end: 1,
                            sha256: sha,
                            lines: vec![String::new()],
                        });
                    } else if request.ranges.len() > 1 {
                        let line_no = range.start.max(1);
                        unavailable_snippets.push(Snippet {
                            path: range.path.clone(),
                            start: line_no,
                            end: line_no,
                            sha256: "READ_UNAVAILABLE".into(),
                            lines: vec![format!(
                                "[CCTX_READ_UNAVAILABLE: {}]",
                                err.to_string().replace('\n', " ")
                            )],
                        });
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    } else {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        if valid_ranges.is_empty()
            && !unavailable_snippets
                .iter()
                .any(|s| s.sha256 != "READ_UNAVAILABLE")
        {
            return Err(first_err.expect("at least one error recorded"));
        }
        let docs: Vec<crate::resident::Document> = loader.docs.values().cloned().collect();
        let temp_resident = Resident::from_admitted_documents(spec.policy.clone(), docs);
        let mut pending: std::collections::VecDeque<_> = plan_read_ranges_for_resident(
            &temp_resident,
            &ReadRequest {
                ranges: valid_ranges,
                split_ranges: request.split_ranges,
                page: request.page,
                outline: false,
                compress: false,
                symbol: None,
            },
        )?
        .into();
        let mut snippets = Vec::new();
        let mut splits = 0;
        while let Some(range) = pending.pop_front() {
            let mut read = match temp_resident.read_many(std::slice::from_ref(&range)) {
                Ok(read) => read,
                Err(error)
                    if crate::context::is_response_budget(error.as_ref())
                        && range.end > range.start =>
                {
                    splits += 1;
                    if splits > 64 {
                        return Err(invalid(
                            "READ_PAGE_LIMIT: too many page splits; request fewer lines",
                        )
                        .into());
                    }
                    let middle = range.start + (range.end - range.start) / 2;
                    pending.push_front(crate::context::ReadRange {
                        path: range.path.clone(),
                        start: middle + 1,
                        end: range.end,
                    });
                    pending.push_front(crate::context::ReadRange {
                        path: range.path,
                        start: range.start,
                        end: middle,
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            snippets.append(&mut read);
            if let Err(error) = crate::context::check_snippets_size(&snippets) {
                if !crate::context::is_response_budget(error.as_ref()) {
                    return Err(error);
                }
                snippets.pop();
                pending.push_front(range);
                break;
            }
        }
        for diag in unavailable_snippets {
            snippets.push(diag);
            if crate::context::check_snippets_size(&snippets).is_err() {
                snippets.pop();
                break;
            }
        }
        let mut snippets_value = serde_json::to_value(&snippets)?;
        if compact {
            loader.annotate_cold_snippets(&mut snippets_value, None);
        }
        let value = json!({
            "root": spec.root,
            "snippets": snippets_value,
            "complete": pending.is_empty(),
            "next_ranges": pending,
            "page": true,
            "notice": "Explicit read page, not an implicit complete batch. Continue with page=true and next_ranges. Compare whole-file hashes across pages; if they differ restart the read. No atomic multi-page filesystem view."
        });
        if serde_json::to_vec(&value)?.len() > crate::workspace::MAX_RESPONSE {
            return Err(invalid(
                "READ_PAGE_LIMIT: page metadata exceeds256KiB; request fewer ranges",
            )
            .into());
        }
        return serialize_wire_json(&value, envelope_root, 1024);
    }

    match loader.read_verified_ranges(&request.ranges, request.split_ranges) {
        Ok(snippets) => {
            if !compact {
                return serialize_wire_json(&snippets, envelope_root, 256 + snippets.len() * 512);
            }
            let mut val = serde_json::to_value(snippets)?;
            loader.annotate_cold_snippets(&mut val, None);
            serialize_wire_json(&val, envelope_root, 256)
        }
        Err(single_error)
            if compact
                && request.ranges.len() == 1
                && single_error
                    .to_string()
                    .contains("READ_RANGE_OUT_OF_BOUNDS") =>
        {
            let range = &request.ranges[0];
            let norm = crate::workspace::normalize(Path::new(&range.path));
            let key = norm.to_string_lossy().into_owned();
            if let Some(doc) = loader.docs.get(&key) {
                let lines = doc.starts.len();
                let sha = doc.sha256_hex.to_string();
                if lines == 0 && range.start == 1 {
                    let val = json!([{
                        "path": key,
                        "start": 1,
                        "end": 1,
                        "sha256": sha,
                        "lines": [""],
                        "notice": "EMPTY_FILE: total_lines=0 (0 bytes)"
                    }]);
                    return serialize_wire_json(&val, envelope_root, 256);
                }
                if lines > 0 && range.start > lines {
                    let tail_start = lines.saturating_sub(79).max(1);
                    let clamped_range = [crate::context::ReadRange {
                        path: range.path.clone(),
                        start: tail_start,
                        end: lines,
                    }];
                    if let Ok(snippets) = loader.read_verified_ranges(&clamped_range, false) {
                        let mut val = serde_json::to_value(snippets)?;
                        loader.annotate_cold_snippets(
                            &mut val,
                            Some((range.start, range.end, lines)),
                        );
                        return serialize_wire_json(&val, envelope_root, 256);
                    }
                }
            }
            Err(single_error)
        }
        Err(batch_error)
            if compact
                && request.ranges.len() > 1
                && !crate::context::is_response_budget(batch_error.as_ref()) =>
        {
            let mut partial = Vec::with_capacity(request.ranges.len());
            let mut any_valid = false;
            for range in &request.ranges {
                let single = [range.clone()];
                match loader.read_verified_ranges(&single, request.split_ranges) {
                    Ok(mut snippets) => {
                        any_valid = true;
                        partial.append(&mut snippets);
                    }
                    Err(err) => {
                        let norm = crate::workspace::normalize(Path::new(&range.path));
                        let key = norm.to_string_lossy().into_owned();
                        let empty_sha = loader
                            .docs
                            .get(&key)
                            .filter(|d| d.starts.is_empty())
                            .map(|d| d.sha256_hex.to_string());
                        if let Some(sha) = empty_sha
                            && range.start == 1
                        {
                            any_valid = true;
                            partial.push(Snippet {
                                path: key,
                                start: 1,
                                end: 1,
                                sha256: sha,
                                lines: vec![String::new()],
                            });
                        } else {
                            let line_no = range.start.max(1);
                            partial.push(Snippet {
                                path: range.path.clone(),
                                start: line_no,
                                end: line_no,
                                sha256: "READ_UNAVAILABLE".into(),
                                lines: vec![format!(
                                    "[CCTX_READ_UNAVAILABLE: {}]",
                                    err.to_string().replace('\n', " ")
                                )],
                            });
                        }
                    }
                }
            }
            if any_valid && crate::context::check_snippets_size(&partial).is_ok() {
                let mut val = serde_json::to_value(partial)?;
                loader.annotate_cold_snippets(&mut val, None);
                serialize_wire_json(&val, envelope_root, 512)
            } else {
                Err(batch_error)
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod io_tests {
    #[test]
    fn unchanged_metadata_result_preserves_stats_without_running_an_update() {
        let (_root,mut watched)=fixture();
        let before=serde_json::to_value(&watched.resident.stats).unwrap();
        watched
            .maintenance_tx
            .try_send((
                watched.mutation_epoch,
                Ok(crate::incremental::InventorySnapshot {
                    stamps: watched.stamps.clone(),
                    extra_files: watched.extra_files.clone(),
                    capped_count: watched.capped_files_count,
                }),
            ))
            .unwrap();
        watched.apply_maintenance().unwrap();
        assert_eq!(watched.io_profile.maintenance_noop_applies,1);
        assert_eq!(serde_json::to_value(&watched.resident.stats).unwrap(),before);
        assert_eq!(watched.last_update["changed_files"],0);
        assert_eq!(watched.last_update["source_files_read"],0);
        assert_eq!(watched.last_update["verified_all_source"],false);
    }

    use super::*;

    #[test]
    fn busy_roots_earn_a_longer_idle_lease_and_idle_roots_do_not() {
        assert_eq!(lease_multiplier(0), 1);
        assert_eq!(lease_multiplier(49), 1);
        assert_eq!(lease_multiplier(50), 2);
        assert_eq!(lease_multiplier(199), 2);
        assert_eq!(lease_multiplier(200), 4);
        assert_eq!(lease_multiplier(499), 4);
        assert_eq!(lease_multiplier(500), 8);
        let (_root, mut watched) = fixture();
        assert!(!watched.idle_for(Duration::from_secs(60)));
        watched.last_used = Instant::now() - Duration::from_secs(90);
        assert!(watched.idle_for(Duration::from_secs(60)));
        watched.source_lookups = 50;
        assert!(!watched.idle_for(Duration::from_secs(60)));
        // Under abundant RAM headroom, production-length leases extend via cache_governance.
        watched.source_lookups = 5;
        watched.last_used = Instant::now() - Duration::from_secs(1800);
        assert!(watched.idle_for(Duration::from_secs(900)));
        assert!(!watched.idle_for_with_headroom(Duration::from_secs(900), true));
        // Short test timeouts (<60s) preserve exact idle_for behavior even with abundant headroom.
        watched.last_used = Instant::now() - Duration::from_secs(5);
        assert!(watched.idle_for_with_headroom(Duration::from_secs(1), true));
    }

    #[test]
    fn outline_read_and_multi_pattern_context_with_overlap_dedup_work_end_to_end() {
        let root = tempfile::tempdir().unwrap();
        let mut body = String::new();
        body.push_str("pub fn alpha_entry(x: usize) -> usize {\n");
        for i in 0..25 {
            body.push_str(&format!("    let v{i} = x + {i};\n"));
        }
        body.push_str("    x + 1\n}\n\npub struct BetaConfig {\n    pub limit: usize,\n}\n");
        std::fs::write(root.path().join("lib.rs"), &body).unwrap();
        let spec = Spec {
            root: root.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: Default::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        watched.set_caller_id(42);

        // 1. Outline mode compresses full file to compact symbol/line index (~80%+ savings),
        // even when caller passes an end line > 500 (e.g. 1..2500 on a large file).
        let mut outline_args = json!({
            "ranges": [{"path": "lib.rs", "start": 1, "end": 2500}],
            "outline": true
        });
        let raw_outline = watched
            .call_raw_json("code_read", &mut outline_args, true, None)
            .unwrap()
            .unwrap();
        let parsed_outline: Value = serde_json::from_str(raw_outline.get()).unwrap();
        let notice = parsed_outline[0]["notice"].as_str().unwrap();
        assert!(notice.contains("OUTLINE_MODE"), "{notice}");
        let out_lines = parsed_outline[0]["lines"].as_array().unwrap();
        assert!(out_lines.iter().any(|l| l.as_str().unwrap().contains("alpha_entry")));
        assert!(out_lines.iter().any(|l| l.as_str().unwrap().contains("BetaConfig")));

        // 2. Multi-pattern code_context resolves 2 symbols in 1 turn
        let mut multi_args = json!({
            "pattern": "alpha_entry",
            "patterns": ["BetaConfig"],
            "radius": 10
        });
        let raw_multi = watched
            .call_raw_json("code_context", &mut multi_args, true, None)
            .unwrap()
            .unwrap();
        let vm: Value = serde_json::from_str(raw_multi.get()).unwrap();
        assert!(vm["search"]["matches"].as_array().unwrap().len() >= 2, "{vm}");

        // 3. Re-querying an already-read >=12-line span via code_context emits OVERLAP_READ notice
        let mut read_args = json!({
            "ranges": [{"path": "lib.rs", "start": 1, "end": 30}]
        });
        let _ = watched
            .call_raw_json("code_read", &mut read_args, true, None)
            .unwrap()
            .unwrap();
        let mut ctx_args = json!({
            "pattern": "let v10",
            "paths": ["lib.rs"],
            "radius": 20
        });
        let raw_ctx = watched
            .call_raw_json("code_context", &mut ctx_args, true, None)
            .unwrap()
            .unwrap();
        let vc: Value = serde_json::from_str(raw_ctx.get()).unwrap();
        let has_overlap = vc["snippets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["notice"].as_str().is_some_and(|n| n.contains("OVERLAP_READ:")));
        assert!(has_overlap, "expected cross-call OVERLAP_READ on code_context: {vc}");

        // 4. Match-centered compact grep truncation keeps deep matches visible inside 240B cap
        let long_line = format!("{}TARGET_NEEDLE_99{}", "a".repeat(500), "b".repeat(500));
        let centered = truncate_grep_line_centered(&long_line, "TARGET_NEEDLE_99", false, false, 240);
        assert!(centered.contains("TARGET_NEEDLE_99"), "{centered}");
        assert!(centered.len() <= 250, "len={}", centered.len());

        // 5. Symbol-targeted code_read jumps directly to `BetaConfig` without slicing lines 1..29
        let mut sym_args = json!({
            "ranges": [{"path": "lib.rs", "start": 1, "end": 1}],
            "symbol": "BetaConfig"
        });
        let raw_sym = watched
            .call_raw_json("code_read", &mut sym_args, true, None)
            .unwrap()
            .unwrap();
        let vs: Value = serde_json::from_str(raw_sym.get()).unwrap();
        assert_eq!(vs[0]["start"], 30, "{vs}");
        assert!(vs[0]["lines"][0].as_str().unwrap().contains("BetaConfig"), "{vs}");
    }

    fn fixture() -> (tempfile::TempDir, Watched) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.rs"), "before\n").unwrap();
        let spec = Spec {
            root: root.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: Default::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        for directory in watched.watched_dirs.clone() {
            watched
                .watcher
                .unwatch(&root.path().join(directory))
                .unwrap();
        }
        (root, watched)
    }

    #[test]
    fn missed_membership_is_recovered_by_bounded_metadata_safety_scan() {
        let (root, mut watched) = fixture();
        let before = watched.io_profile.full_inventory_scans;
        watched.schedule_maintenance();
        assert_eq!(watched.io_profile.full_inventory_scans, before);
        std::fs::write(root.path().join("missed.rs"), "missed_marker\n").unwrap();
        watched.last_reconcile = Instant::now() - RECONCILE_INTERVAL - Duration::from_secs(1);
        watched.schedule_maintenance();
        let started = Instant::now();
        loop {
            let result = watched
                .call("code_grep", json!({"pattern":"missed_marker"}))
                .unwrap();
            if result["total_matches"] == 1 {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(watched.io_profile.full_inventory_scans, before + 1);
        assert_eq!(watched.io_profile.full_source_verifications, 0);
        assert_eq!(watched.io_profile.source_files_read, 1);
    }

    #[test]
    fn live_hash_miss_refreshes_requested_file_without_full_source_verification() {
        let (root, mut watched) = fixture();
        std::fs::write(root.path().join("a.rs"), "after\n").unwrap();
        let before = watched.io_profile.full_inventory_scans;
        let result = watched
            .call(
                "code_read",
                json!({"ranges":[{"path":"a.rs","start":1,"end":1}]}),
            )
            .unwrap();
        assert_eq!(result[0]["lines"], json!(["after"]));
        assert_eq!(watched.io_profile.full_inventory_scans, before);
        assert_eq!(watched.io_profile.full_source_verifications, 0);
        assert_eq!(watched.io_profile.source_files_read, 1);
        assert_eq!(watched.transparent_read_recoveries, 1);
    }

    #[test]
    fn stale_cached_search_and_context_fail_with_live_disk_guidance() {
        for operation in ["code_grep", "code_context"] {
            let (root, mut watched) = fixture();
            let query = json!({"pattern":"before"});
            let first = watched.call(operation, query.clone()).unwrap();
            assert_eq!(first["freshness"]["basis"], "watcher_snapshot");
            // Watchers are disabled in this fixture to reproduce delayed delivery.
            std::fs::write(root.path().join("a.rs"), "changed after cache\n").unwrap();
            let before = watched.io_profile.full_source_verifications;
            let error = watched.call(operation, query).unwrap_err().to_string();
            assert!(error.contains("STALE_INDEX"), "{operation}: {error}");
            assert!(error.contains("path=a.rs"), "{error}");
            assert!(error.contains(root.path().to_str().unwrap()), "{error}");
            assert!(error.contains("live disk read"), "{error}");
            assert_eq!(watched.io_profile.full_source_verifications, before);
            let read = watched
                .call(
                    "code_read",
                    json!({"ranges":[{"path":"a.rs","start":1,"end":1}]}),
                )
                .unwrap();
            assert_eq!(read[0]["lines"], json!(["changed after cache"]));
            let recovered = watched
                .call(operation, json!({"pattern":"changed after cache"}))
                .unwrap();
            assert_eq!(recovered["freshness"]["full_disk_verified"], false);
        }
    }

    #[test]
    fn zero_match_on_a_known_changed_file_is_not_a_silent_absence_claim() {
        for operation in ["code_grep", "code_context"] {
            let (root, mut watched) = fixture();
            std::fs::write(root.path().join("a.rs"), "new_marker\n").unwrap();
            let error = watched
                .call(
                    operation,
                    json!({
                        "pattern":"new_marker","paths":["a.rs"],
                    }),
                )
                .unwrap_err()
                .to_string();
            assert!(error.contains("STALE_INDEX"), "{operation}: {error}");
            let error = watched
                .call(
                    operation,
                    json!({
                        "pattern":"new_marker","glob":"a.rs",
                    }),
                )
                .unwrap_err()
                .to_string();
            assert!(error.contains("STALE_INDEX"), "{operation}: {error}");
            assert_eq!(watched.io_profile.full_source_verifications, 0);
        }
    }

    #[test]
    fn unscoped_zero_result_admits_that_new_content_is_not_completely_verified() {
        let (root, mut watched) = fixture();
        std::fs::write(root.path().join("new.rs"), "not_yet_indexed\n").unwrap();
        for operation in ["code_grep", "code_context"] {
            let result = watched
                .call(operation, json!({"pattern":"not_yet_indexed"}))
                .unwrap();
            assert_eq!(result["freshness"]["full_disk_verified"], false);
            assert!(
                result["freshness"]["notice"]
                    .as_str()
                    .unwrap()
                    .contains("code_sync")
            );
            let error = watched
                .call(
                    operation,
                    json!({
                        "pattern":"not_yet_indexed","paths":["new.rs"],
                    }),
                )
                .unwrap_err()
                .to_string();
            assert!(error.contains("TARGET_NOT_INDEXED"), "{error}");
        }
        let files = watched
            .call("code_files", json!({"glob":"new.rs"}))
            .unwrap();
        assert_eq!(files["total_matches"], 0);
        assert_eq!(files["freshness"]["full_disk_verified"], false);
    }

    #[test]
    fn deleted_hit_cannot_be_returned_from_a_cached_snapshot() {
        let (root, mut watched) = fixture();
        watched
            .call("code_context", json!({"pattern":"before"}))
            .unwrap();
        std::fs::remove_file(root.path().join("a.rs")).unwrap();
        for operation in ["code_grep", "code_context", "code_files"] {
            let args = if operation == "code_files" {
                json!({"glob":"a.rs"})
            } else {
                json!({"pattern":"before"})
            };
            let error = watched.call(operation, args).unwrap_err().to_string();
            assert!(error.contains("STALE_INDEX"), "{operation}: {error}");
        }
    }

    #[test]
    fn cached_context_checks_bytes_even_if_length_and_mtime_are_preserved() {
        let (root, mut watched) = fixture();
        let query = json!({"pattern":"before"});
        watched.call("code_context", query.clone()).unwrap();
        let path = root.path().join("a.rs");
        let modified = path.metadata().unwrap().modified().unwrap();
        std::fs::write(&path, "after!\n").unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let error = watched.call("code_context", query).unwrap_err().to_string();
        assert!(
            error.contains("STALE_INDEX") && error.contains("path=a.rs"),
            "{error}"
        );
    }

    #[test]
    fn overflow_still_performs_full_verification() {
        let (root, mut watched) = fixture();
        std::fs::write(root.path().join("a.rs"), "overflow_marker\n").unwrap();
        watched.overflow.store(true, Ordering::Release);
        let result = watched
            .call("code_grep", json!({"pattern":"overflow_marker"}))
            .unwrap();
        assert_eq!(result["total_matches"], 1);
        assert_eq!(watched.io_profile.full_source_verifications, 1);
        assert_eq!(watched.io_profile.source_files_read, 1);
    }

    #[test]
    fn grown_file_is_refreshed_before_rejecting_a_snapshot_eof_range() {
        let (root, mut watched) = fixture();
        std::fs::write(root.path().join("a.rs"), "before\nnew second line\n").unwrap();
        let result = watched
            .call(
                "code_read",
                json!({
                    "ranges":[{"path":"a.rs","start":2,"end":2}]
                }),
            )
            .unwrap();
        assert_eq!(result[0]["lines"], json!(["new second line"]));
        assert_eq!(watched.io_profile.full_source_verifications, 0);
        assert_eq!(watched.io_profile.source_files_read, 1);
    }

    #[test]
    fn invalid_read_range_names_root_path_requested_bounds_and_actual_line_count() {
        let (root, mut watched) = fixture();
        let error = watched
            .call(
                "code_read",
                json!({
                    "ranges":[{"path":"a.rs","start":720,"end":765}]
                }),
            )
            .unwrap_err()
            .to_string();
        for expected in [
            "READ_RANGE_OUT_OF_BOUNDS",
            "path=a.rs",
            "requested=720..765",
            "indexed_lines=1",
            "Do not repeat",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(error.contains(root.path().to_str().unwrap()), "{error}");
        assert_eq!(watched.io_profile.full_source_verifications, 0);
    }

    #[test]
    fn missing_batch_member_is_reported_without_mislabeling_valid_members() {
        let (root, mut watched) = fixture();
        let error = watched
            .call(
                "code_read",
                json!({"ranges":[
                    {"path":"a.rs","start":1,"end":1},
                    {"path":"missing.rs","start":1,"end":1}
                ]}),
            )
            .unwrap_err()
            .to_string();
        for expected in [
            "READ_UNAVAILABLE",
            "path=missing.rs",
            "reason=missing_on_disk",
            "Batch failed atomically",
            "no partial success",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(error.contains(root.path().to_str().unwrap()), "{error}");
        assert!(!error.contains("path=a.rs reason=unstable"), "{error}");
        assert_eq!(watched.io_profile.full_source_verifications, 0);
    }

    #[test]
    fn deleted_directories_and_deleted_scopes_are_unwatched_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/nested/deep")).unwrap();
        std::fs::create_dir_all(root.path().join("tests")).unwrap();
        std::fs::write(root.path().join("src/a.rs"), "keep\n").unwrap();
        std::fs::write(root.path().join("src/nested/deep/b.rs"), "remove_me\n").unwrap();
        let mut watched = Watched::new(Spec {
            root: root.path().into(),
            scopes: vec!["src".into(), "tests".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: Default::default(),
            allow_worktrees: false,
            managed_parent: None,
        })
        .unwrap();
        assert!(watched.watched_dirs.contains(Path::new("src/nested/deep")));
        assert!(watched.watched_dirs.contains(Path::new("tests")));

        // Delete the nested directory tree and recreate an empty directory at the same path.
        std::fs::remove_dir_all(root.path().join("src/nested")).unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();

        let started = Instant::now();
        loop {
            watched.maintenance_tick().unwrap();
            if !watched.watched_dirs.contains(Path::new("src/nested/deep"))
                && !watched.watched_dirs.contains(Path::new("src/nested"))
            {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(watched.blocked.is_none());
        let grep = watched
            .call("code_grep", json!({"pattern":"remove_me"}))
            .unwrap();
        assert_eq!(grep["total_matches"], 0);

        // Deleting a configured scope directory un-watches it immediately even though sync errors
        // until the scope directory is recreated, then re-watches the recreated directory.
        std::fs::remove_dir_all(root.path().join("tests")).unwrap();
        assert!(watched.call("code_sync", json!({})).is_err());
        assert!(!watched.watched_dirs.contains(Path::new("tests")));
        std::fs::create_dir_all(root.path().join("tests")).unwrap();
        watched.call("code_sync", json!({})).unwrap();
        assert!(watched.watched_dirs.contains(Path::new("tests")));
    }

    #[test]
    fn oversized_binary_empty_partial_batch_and_grep_budget_resilience() {
        let (root, mut watched) = fixture();
        // 1. Empty 0-byte file read at start=1 in compact mode succeeds with 1 empty line
        std::fs::write(root.path().join("empty.rs"), "").unwrap();
        watched.call("code_sync", json!({})).unwrap();
        let empty_read = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[{"path":"empty.rs","start":1,"end":50}]}),
                true,
            )
            .unwrap();
        assert_eq!(empty_read[0]["start"], 1);
        assert_eq!(empty_read[0]["end"], 1);
        assert_eq!(empty_read[0]["lines"], json!([""]));

        // 2. Unrelated oversized (> max_file_bytes) files do not poison sync or other reads
        std::fs::write(
            root.path().join("oversized.rs"),
            "x".repeat(watched.spec.policy.max_file_bytes + 128),
        )
        .unwrap();
        watched.call("code_sync", json!({})).unwrap();
        assert!(watched.blocked.is_none());
        let valid_read = watched
            .call(
                "code_read",
                json!({"ranges":[{"path":"a.rs","start":1,"end":1}]}),
            )
            .unwrap();
        assert_eq!(valid_read[0]["lines"], json!(["before"]));

        // 3. Compact multi-file batch returns valid snippets + inline diagnostic when one member is missing
        let partial = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[
                    {"path":"a.rs","start":1,"end":1},
                    {"path":"nonexistent.rs","start":1,"end":10}
                ]}),
                true,
            )
            .unwrap();
        assert_eq!(partial.as_array().unwrap().len(), 2);
        assert_eq!(partial[0]["path"], "a.rs");
        assert_eq!(partial[0]["lines"], json!(["before"]));
        assert_eq!(partial[1]["path"], "nonexistent.rs");
        assert_eq!(partial[1]["sha256"], "READ_UNAVAILABLE");
        assert!(
            partial[1]["lines"][0]
                .as_str()
                .unwrap()
                .contains("READ_UNAVAILABLE")
        );

        // 4. Oversized grep result auto-truncates within 256KiB instead of failing with RESPONSE_BUDGET_EXCEEDED
        let big_grep_file = (0..500)
            .map(|i| format!("match_token_{i:04} {}\n", "y".repeat(700)))
            .collect::<String>();
        std::fs::write(root.path().join("many.rs"), big_grep_file).unwrap();
        watched.call("code_sync", json!({})).unwrap();
        let grep_res = watched
            .call(
                "code_grep",
                json!({"pattern":"match_token_","limit":500}),
            )
            .unwrap();
        assert_eq!(grep_res["truncated"], true);
        assert!(grep_res["matches"].as_array().unwrap().len() < 500);
        assert!(!grep_res["matches"].as_array().unwrap().is_empty());

        // 5. Compact single-file out-of-bounds read clamps to valid_tail with EOF_CLAMPED notice
        let clamped_eof = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[{"path":"a.rs","start":720,"end":765}]}),
                true,
            )
            .unwrap();
        assert_eq!(clamped_eof[0]["lines"], json!(["before"]));
        assert!(
            clamped_eof[0]["notice"]
                .as_str()
                .unwrap()
                .contains("EOF_CLAMPED")
        );

        // 6. Sequential slicing & overlap detection emit SEQUENTIAL_SLICE outline and OVERLAP_READ notices
        let mut sliced_lines = Vec::new();
        for i in 1..=160 {
            if i == 140 {
                sliced_lines.push("pub fn unread_target_fn(x: i32) -> i32 {".to_string());
            } else {
                sliced_lines.push(format!("let v_{i} = {i};"));
            }
        }
        std::fs::write(
            root.path().join("sliced.rs"),
            format!("{}\n", sliced_lines.join("\n")),
        )
        .unwrap();
        watched.call("code_sync", json!({})).unwrap();
        let slice1 = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[{"path":"sliced.rs","start":1,"end":60}]}),
                true,
            )
            .unwrap();
        let notice1 = slice1[0]["notice"].as_str().unwrap();
        assert!(notice1.contains("PARTIAL_READ (1..60 of "), "{notice1}");
        assert!(
            notice1.contains("L140:pub fn unread_target_fn"),
            "{notice1}"
        );
        assert!(!notice1.contains("SEQUENTIAL_SLICE"), "{notice1}");
        let slice2 = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[{"path":"sliced.rs","start":30,"end":100}]}),
                true,
            )
            .unwrap();
        let notice2 = slice2[0]["notice"].as_str().unwrap();
        assert!(notice2.contains("OVERLAP_READ"), "{notice2}");
        assert!(notice2.contains("SEQUENTIAL_SLICE #2"), "{notice2}");
        assert!(
            notice2.contains("L140:pub fn unread_target_fn"),
            "{notice2}"
        );
        // Batched multi-range reads in 1 call and distant targeted jumps must NOT trigger SEQUENTIAL_SLICE.
        let batched = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[
                    {"path":"sliced.rs","start":1,"end":20},
                    {"path":"sliced.rs","start":135,"end":155}
                ]}),
                true,
            )
            .unwrap();
        assert!(
            batched[1]
                .get("notice")
                .and_then(Value::as_str)
                .is_none_or(|n| !n.contains("SEQUENTIAL_SLICE")),
            "{batched}"
        );
        let jumped = watched
            .call_with_mode(
                "code_read",
                json!({"ranges":[{"path":"sliced.rs","start":140,"end":160}]}),
                true,
            )
            .unwrap();
        let jump_notice = jumped[0].get("notice").and_then(Value::as_str).unwrap_or("");
        assert!(!jump_notice.contains("SEQUENTIAL_SLICE"), "{jump_notice}");
    }

    #[test]
    fn false_omission_prevented_for_deferred_next_ranges_and_escape_hatch_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut big = String::new();
        for i in 1..=220 {
            big.push_str(&format!(
                "pub const LINE_{i}: &str = \"escaped \\\"payload\\\" \\\\ segment_{i}_abcdefghij\";\n"
            ));
        }
        std::fs::write(dir.path().join("big.rs"), &big).unwrap();
        let spec = Spec {
            root: dir.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            allow_worktrees: false,
            prewarm: false,
            policy: Default::default(),
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        watched.set_caller_id(77);

        let mut batch_args = json!({
            "ranges": [
                {"path": "big.rs", "start": 1, "end": 95},
                {"path": "big.rs", "start": 120, "end": 180}
            ]
        });
        let _ = watched
            .call_raw_json("code_read", &mut batch_args, true, None)
            .unwrap()
            .unwrap();

        // Both the trimmed tail of range 1 (75..95) and deferred range 2 (120..180) must NOT emit OVERLAP_READ.
        let mut tail_args = json!({
            "ranges": [{"path": "big.rs", "start": 75, "end": 95}]
        });
        let tail_raw = watched
            .call_raw_json("code_read", &mut tail_args, true, None)
            .unwrap()
            .unwrap();
        let tail_val: Value = serde_json::from_str(tail_raw.get()).unwrap();
        let tail_notice = tail_val[0]["notice"].as_str().unwrap_or("");
        assert!(
            !tail_notice.contains("OVERLAP_READ:"),
            "trimmed tail of idx=0 range must not trigger false OVERLAP_READ: {tail_notice}"
        );

        let mut follow_args = json!({
            "ranges": [{"path": "big.rs", "start": 120, "end": 180}]
        });
        let follow_raw = watched
            .call_raw_json("code_read", &mut follow_args, true, None)
            .unwrap()
            .unwrap();
        let follow_val: Value = serde_json::from_str(follow_raw.get()).unwrap();
        let follow_notice = follow_val[0]["notice"].as_str().unwrap_or("");
        assert!(
            !follow_notice.contains("OVERLAP_READ:"),
            "deferred second range must not trigger false OVERLAP_READ: {follow_notice}"
        );

        let mut repeat1 = json!({
            "ranges": [{"path": "big.rs", "start": 1, "end": 25}]
        });
        let r1_raw = watched
            .call_raw_json("code_read", &mut repeat1, true, None)
            .unwrap()
            .unwrap();
        let r1_val: Value = serde_json::from_str(r1_raw.get()).unwrap();
        assert!(
            r1_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "expected OVERLAP_READ on first repeat: {r1_val}"
        );

        let mut repeat2 = json!({
            "ranges": [{"path": "big.rs", "start": 1, "end": 25}]
        });
        let r2_raw = watched
            .call_raw_json("code_read", &mut repeat2, true, None)
            .unwrap()
            .unwrap();
        let r2_val: Value = serde_json::from_str(r2_raw.get()).unwrap();
        let r2_notice = r2_val[0]["notice"].as_str().unwrap_or("");
        assert!(
            !r2_notice.contains("OVERLAP_READ:"),
            "2nd consecutive retry must bypass OVERLAP_READ via escape hatch: {r2_notice}"
        );

        // Fresh caller session: mixed batch where range 0 (1..55, already read & elided)
        // must refund its elided bytes so fresh range 1 (180..215) still gets recorded.
        watched.set_caller_id(88);
        let mut seed_head = json!({
            "ranges": [{"path": "big.rs", "start": 1, "end": 55}]
        });
        let _ = watched.call_raw_json("code_read", &mut seed_head, true, None).unwrap().unwrap();
        let mut mixed = json!({
            "ranges": [
                {"path": "big.rs", "start": 1, "end": 55},
                {"path": "big.rs", "start": 180, "end": 215}
            ]
        });
        let mixed_raw = watched
            .call_raw_json("code_read", &mut mixed, true, None)
            .unwrap()
            .unwrap();
        let mixed_val: Value = serde_json::from_str(mixed_raw.get()).unwrap();
        assert!(
            mixed_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "expected range 0 OVERLAP_READ in mixed batch: {mixed_val}"
        );
        let mut repeat_tail = json!({
            "ranges": [{"path": "big.rs", "start": 180, "end": 215}]
        });
        let tail_rep_raw = watched
            .call_raw_json("code_read", &mut repeat_tail, true, None)
            .unwrap()
            .unwrap();
        let tail_rep_val: Value = serde_json::from_str(tail_rep_raw.get()).unwrap();
        assert!(
            tail_rep_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "fresh range 1 after elided range 0 must be recorded and elided on repeat: {tail_rep_val}"
        );
    }

    #[test]
    fn grep_then_read_and_wide_read_emit_bounded_efficiency_tips() {
        let root = tempfile::tempdir().unwrap();
        let big_src: String = (1..=260)
            .map(|i| format!("pub fn sample_fn_{i}() -> usize {{ {i} }}\n"))
            .collect();
        std::fs::write(root.path().join("wide.rs"), big_src).unwrap();
        let spec = Spec {
            root: root.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: crate::policy::MemoryPolicy::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();

        // 1. grep followed by read on the same file emits 1x code_context tip.
        watched.set_caller_id(501);
        let mut grep_args = json!({ "pattern": "sample_fn_10()" });
        let grep_raw = watched
            .call_raw_json("code_grep", &mut grep_args, true, None)
            .unwrap()
            .unwrap();
        let grep_val: Value = serde_json::from_str(grep_raw.get()).unwrap();
        assert_eq!(grep_val["total_matches"], 1);
        let mut read_after_grep = json!({
            "ranges": [{ "path": "wide.rs", "start": 1, "end": 20 }]
        });
        let raw1 = watched
            .call_raw_json("code_read", &mut read_after_grep, true, None)
            .unwrap()
            .unwrap();
        let v1: Value = serde_json::from_str(raw1.get()).unwrap();
        assert!(
            v1[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("grep+read on same file")),
            "expected grep+read tip, got notice={:?}",
            v1[0]["notice"]
        );

        // 2. Wide 1-range read (>=120 lines) emits 1x outline/symbol/compress tip.
        watched.set_caller_id(502);
        let mut wide_read = json!({
            "ranges": [{ "path": "wide.rs", "start": 1, "end": 135 }]
        });
        let raw2 = watched
            .call_raw_json("code_read", &mut wide_read, true, None)
            .unwrap()
            .unwrap();
        let v2: Value = serde_json::from_str(raw2.get()).unwrap();
        assert!(
            v2[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("wide range read")),
            "expected wide range read tip, got notice={:?}",
            v2[0]["notice"]
        );

        // Second wide read by same caller does not repeat tip.
        let mut wide_read_2 = json!({
            "ranges": [{ "path": "wide.rs", "start": 136, "end": 255 }]
        });
        let raw3 = watched
            .call_raw_json("code_read", &mut wide_read_2, true, None)
            .unwrap()
            .unwrap();
        let v3: Value = serde_json::from_str(raw3.get()).unwrap();
        assert!(
            !v3[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("wide range read")),
            "wide range tip must be bounded to 1x per caller, got notice={:?}",
            v3[0]["notice"]
        );
    }

    #[test]
    fn multi_range_and_dynamic_budget_do_not_record_undelivered_lines_as_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let long_line = "let payload_line = \"value_with_escapes_and_padding_0123456789\";";
        let file_a: String = (1..=120)
            .map(|i| format!("fn a_{i:03}() {{ {long_line} }} // #{i}\n"))
            .collect();
        let file_b: String = (1..=80)
            .map(|i| format!("fn b_{i:03}() {{ {long_line} }} // #{i}\n"))
            .collect();
        std::fs::write(dir.path().join("a.rs"), &file_a).unwrap();
        std::fs::write(dir.path().join("b.rs"), &file_b).unwrap();
        let spec = Spec {
            root: dir.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: crate::policy::MemoryPolicy::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        watched.set_caller_id(777);
        watched.set_inline_budget(Some(3_600));

        // Call 1: multi-range batch whose snippet 0 alone exceeds 3_600B dynamic budget
        // and snippet 1 would be deferred to `next_ranges`.
        let mut batch_args = json!({
            "ranges": [
                {"path": "a.rs", "start": 1, "end": 100},
                {"path": "b.rs", "start": 1, "end": 60}
            ]
        });
        let _ = watched
            .call_raw_json("code_read", &mut batch_args, true, None)
            .unwrap()
            .unwrap();

        // Call 2: follow-up on tail lines of a.rs (70..100) that could be trimmed at 3_600B
        // must NOT trigger OVERLAP_READ.
        let mut tail_args = json!({
            "ranges": [{"path": "a.rs", "start": 70, "end": 100}]
        });
        let tail_raw = watched
            .call_raw_json("code_read", &mut tail_args, true, None)
            .unwrap()
            .unwrap();
        let tail_val: Value = serde_json::from_str(tail_raw.get()).unwrap();
        assert!(
            !tail_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "undelivered tail lines 70..100 must not emit OVERLAP_READ: {tail_val}"
        );

        // Call 3: follow-up on b.rs (snippet 1 deferred to next_ranges) must NOT emit OVERLAP_READ.
        let mut b_args = json!({
            "ranges": [{"path": "b.rs", "start": 1, "end": 60}]
        });
        let b_raw = watched
            .call_raw_json("code_read", &mut b_args, true, None)
            .unwrap()
            .unwrap();
        let b_val: Value = serde_json::from_str(b_raw.get()).unwrap();
        assert!(
            !b_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "deferred second snippet b.rs must not emit OVERLAP_READ: {b_val}"
        );

        // Partial OVERLAP_READ on snippet 0 (1..12 inside 1..90) must NOT under-subtract
        // remaining_record_budget at default 7399B budget and falsely pre-record snippet 1.
        watched.set_caller_id(778);
        watched.set_inline_budget(None);
        let mut seed_small = json!({
            "ranges": [{"path": "a.rs", "start": 1, "end": 12}]
        });
        let _ = watched
            .call_raw_json("code_read", &mut seed_small, true, None)
            .unwrap()
            .unwrap();
        let mut partial_batch = json!({
            "ranges": [
                {"path": "a.rs", "start": 1, "end": 90},
                {"path": "b.rs", "start": 1, "end": 60}
            ]
        });
        let pb_raw = watched
            .call_raw_json("code_read", &mut partial_batch, true, None)
            .unwrap()
            .unwrap();
        let pb_val: Value = serde_json::from_str(pb_raw.get()).unwrap();
        assert!(
            pb_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ: lines 1..12")),
            "expected partial OVERLAP_READ on snippet 0: {pb_val}"
        );
        let mut b_followup = json!({
            "ranges": [{"path": "b.rs", "start": 1, "end": 60}]
        });
        let bf_raw = watched
            .call_raw_json("code_read", &mut b_followup, true, None)
            .unwrap()
            .unwrap();
        let bf_val: Value = serde_json::from_str(bf_raw.get()).unwrap();
        assert!(
            !bf_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("OVERLAP_READ:")),
            "partial overlap on snippet 0 must not pre-record deferred snippet 1 b.rs: {bf_val}"
        );
    }

    #[test]
    fn targeted_mid_file_read_omits_partial_read_outline_noise() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for i in 1..=260 {
            if i % 15 == 0 {
                body.push_str(&format!("pub fn func_{i}() -> usize {{ {i} }}\n"));
            } else {
                body.push_str(&format!("// line {i}\n"));
            }
        }
        std::fs::write(dir.path().join("big.rs"), &body).unwrap();
        let spec = Spec {
            root: dir.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: crate::policy::MemoryPolicy::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        watched.set_caller_id(901);

        let mut mid_args = json!({
            "ranges": [{"path": "big.rs", "start": 60, "end": 110}]
        });
        let mid_raw = watched
            .call_raw_json("code_read", &mut mid_args, true, None)
            .unwrap()
            .unwrap();
        let mid_val: Value = serde_json::from_str(mid_raw.get()).unwrap();
        assert!(
            !mid_val[0]["notice"]
                .as_str()
                .is_some_and(|n| n.contains("PARTIAL_READ")),
            "targeted mid-file read should skip PARTIAL_READ noise: {mid_val}"
        );

        watched.set_caller_id(902);
        let mut top_args = json!({
            "ranges": [{"path": "big.rs", "start": 1, "end": 50}]
        });
        let top_raw = watched
            .call_raw_json("code_read", &mut top_args, true, None)
            .unwrap()
            .unwrap();
        let top_val: Value = serde_json::from_str(top_raw.get()).unwrap();
        let top_notice = top_val[0]["notice"].as_str().unwrap_or("");
        assert!(top_notice.contains("PARTIAL_READ (1..50 of 260)"), "{top_notice}");
        let syms_part = top_notice
            .split("unread_outline=[")
            .nth(1)
            .and_then(|s| s.split(']').next())
            .unwrap_or("");
        assert!(
            syms_part.split(", ").count() <= 5,
            "expected compact <=5 symbols in PARTIAL_READ: {top_notice}"
        );
    }

    #[test]
    fn empty_file_in_batch_and_page_read_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.rs"), "").unwrap();
        std::fs::write(dir.path().join("nonempty.rs"), "pub fn ok() -> usize { 1 }\n").unwrap();
        let spec = Spec {
            root: dir.path().into(),
            scopes: vec![".".into()],
            globs: vec!["*.rs".into()],
            excludes: vec![],
            default_excludes: true,
            prewarm: false,
            policy: crate::policy::MemoryPolicy::default(),
            allow_worktrees: false,
            managed_parent: None,
        };
        let mut watched = Watched::new(spec).unwrap();
        watched.set_caller_id(903);

        let mut batch_args = json!({
            "ranges": [
                {"path": "empty.rs", "start": 1, "end": 5},
                {"path": "nonempty.rs", "start": 1, "end": 5}
            ]
        });
        let batch_raw = watched
            .call_raw_json("code_read", &mut batch_args, true, None)
            .unwrap()
            .unwrap();
        let batch_val: Value = serde_json::from_str(batch_raw.get()).unwrap();
        assert_eq!(batch_val.as_array().unwrap().len(), 2, "{batch_val}");

        let mut page_args = json!({
            "ranges": [{"path": "empty.rs", "start": 1, "end": 10}],
            "page": true
        });
        let page_raw = watched
            .call_raw_json("code_read", &mut page_args, true, None)
            .unwrap()
            .unwrap();
        let page_val: Value = serde_json::from_str(page_raw.get()).unwrap();
        assert_eq!(page_val["page"], true, "{page_val}");
    }
}
