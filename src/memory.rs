use crate::{Result, invalid};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const GIB: usize = 1024 * MIB;
const RUNTIME_FLOOR: usize = 64 * MIB;
const WINDOWS_HOST_REPORT_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub target: usize,
    pub high: usize,
    pub max: usize,
}

impl Limits {
    pub fn fixed(max: usize) -> Self {
    Self { target: max.saturating_sub(max / 4), high: max.saturating_sub(max / 8), max }
}

    pub fn root_limit(self) -> usize {
        (self.target / (384 * MIB)).clamp(1, 24)
    }

    fn page_aligned(self, page: usize) -> Result<Self> {
        if page == 0 { return Err(invalid("invalid kernel memory page size").into()); }
        Ok(Self {
            target:self.target / page * page,
            high:self.high / page * page,
            max:self.max / page * page,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub fixed_max: Option<usize>,
    pub reserve: Option<usize>,
}

fn mib_setting(name: &str) -> Result<Option<usize>> {
    match std::env::var(name) {
        Ok(value) => {
            let mib = value.parse::<usize>().map_err(|_| invalid(format!("{name} must be a positive MiB integer")))?;
            if mib == 0 {
                return Err(invalid(format!("{name} must be positive")).into());
            }
            Ok(Some(mib.checked_mul(MIB).ok_or_else(|| invalid(format!("{name} is too large")))?))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Policy {
    pub fn from_env() -> Result<Self> {
        let fixed_max = mib_setting("CCTX_MEMORY_MAX_MIB")?;
        if fixed_max.is_some_and(|max| max < 256 * MIB) {
            return Err(invalid("CCTX_MEMORY_MAX_MIB must be at least 256 MiB").into());
        }
        Ok(Self { fixed_max, reserve: mib_setting("CCTX_MEMORY_RESERVE_MIB")? })
    }

    pub fn calculate(&self, total: usize, available: usize, own: usize, parent_room: usize) -> Limits {
        let reserve = self.reserve.unwrap_or((2 * GIB).max(total / 5));
        let reclaimable = available.saturating_add(own).min(total);
        let mut safe = reclaimable.saturating_sub(reserve);
        if safe == 0 && self.reserve.is_none() && reclaimable > 2 * GIB {
            safe = (reclaimable - 2 * GIB) / 4;
        }
        let safe = safe.min(parent_room);
        let maximum = self.fixed_max.map_or(safe, |fixed| fixed.min(safe));
        Limits::fixed(maximum.max(RUNTIME_FLOOR))
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn field(text: &str, name: &str) -> Result<usize> {
    text.lines().find_map(|line| line.strip_prefix(name))
        .and_then(|value| value.split_whitespace().next())
        .ok_or_else(|| invalid(format!("memory metadata missing {name}")))?
        .parse::<usize>()?.checked_mul(1024)
        .ok_or_else(|| invalid("memory metadata overflow").into())
}

fn parent_room(group: &Path, own: usize, managed: bool) -> Result<usize> {
    let hierarchy = Path::new("/sys/fs/cgroup");
    let mut room = usize::MAX;
    for parent in group.ancestors().skip(usize::from(managed)).take_while(|path| path.starts_with(hierarchy)) {
        let limit = match std::fs::read_to_string(parent.join("memory.max")) {
            Ok(value) => value,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if limit.trim() != "max" {
            let max = limit.trim().parse::<usize>()?;
            let current = match std::fs::read_to_string(parent.join("memory.current")) {
                Ok(raw) => raw.trim().parse::<usize>()?,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            room = room.min(max.saturating_sub(max / 5).saturating_sub(current.saturating_sub(own)));
        }
    }
    Ok(room)
}

pub struct Controller {
    pub limits: Limits,
    policy: Option<Policy>,
    group: Option<PathBuf>,
    managed: bool,
    wsl: bool,
    windows_host: Option<(usize, usize, Instant)>,
    last_sample: Instant,
    last_growth: Instant,
    shrink_streak: u8,
    applied_kernel_limits: std::cell::Cell<Option<(usize, usize)>>,
    last_guard_log: std::cell::Cell<Option<Instant>>,
    pub last_error: Option<String>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            limits: Limits::fixed(4 * GIB), policy: None, group: None, managed: false,
            wsl: false, windows_host: None,
            last_sample: Instant::now(), last_growth: Instant::now(), shrink_streak: 0,
            applied_kernel_limits: std::cell::Cell::new(None),
            last_guard_log: std::cell::Cell::new(None),
            last_error: None,
        }
    }
}

#[cfg(windows)]
pub(crate) mod win_mem {
    #[repr(C)]
    pub struct MemoryStatusEx {
        pub length: u32,
        pub memory_load: u32,
        pub total_phys: u64,
        pub avail_phys: u64,
        pub total_page_file: u64,
        pub avail_page_file: u64,
        pub total_virtual: u64,
        pub avail_virtual: u64,
        pub avail_extended_virtual: u64,
    }

    #[repr(C)]
    pub struct ProcessMemoryCounters {
        pub cb: u32,
        pub page_fault_count: u32,
        pub peak_working_set_size: usize,
        pub working_set_size: usize,
        pub quota_peak_paged_pool_usage: usize,
        pub quota_paged_pool_usage: usize,
        pub quota_peak_non_paged_pool_usage: usize,
        pub quota_non_paged_pool_usage: usize,
        pub pagefile_usage: usize,
        pub peak_pagefile_usage: usize,
    }

    unsafe extern "system" {
        pub fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        pub fn GetCurrentProcess() -> *mut core::ffi::c_void;
        pub fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    pub fn system_memory() -> crate::Result<(usize, usize)> {
        let mut status = MemoryStatusEx {
            length: core::mem::size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
            return Err(crate::invalid("GlobalMemoryStatusEx failed").into());
        }
        Ok((
             usize::try_from(status.total_phys).unwrap_or(usize::MAX),
            usize::try_from(status.avail_phys).unwrap_or(usize::MAX),
        ))
    }

    pub fn process_memory() -> (usize, usize) {
        let mut counters = ProcessMemoryCounters {
            cb: core::mem::size_of::<ProcessMemoryCounters>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        if unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                counters.cb,
            )
        } == 0
        {
            return (0, 0);
        }
        (counters.working_set_size, counters.pagefile_usage)
    }
}

impl Controller {
    pub fn start(group: PathBuf, managed: bool) -> Result<Self> {
        if managed && group.file_name().is_none_or(|name| name != "code-context.service") {
            return Err(invalid("memory guard requires the dedicated code-context.service cgroup").into());
        }
        #[cfg(windows)]
        let release = String::new();
        #[cfg(not(windows))]
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
        let mut value = Self {
            policy: Some(Policy::from_env()?), group: Some(group), managed,
            wsl: release.to_ascii_lowercase().contains("microsoft"), ..Self::default()
        };
        value.limits = value.sample()?;
        value.apply_kernel_limits(true)?;
        Ok(value)
    }

    #[cfg(windows)]
    fn sample(&self) -> Result<Limits> {
        let (total, available) = win_mem::system_memory()?;
        let (own, anon) = win_mem::process_memory();
        let policy = self.policy.as_ref().ok_or_else(|| invalid("memory policy is absent"))?;
        let group = self.group.as_ref().ok_or_else(|| invalid("memory controller has no cgroup"))?;
        let local = policy.calculate(total, available, anon.max(own), parent_room(group, own, self.managed)?);
        let host_max = self.host_ceiling(policy, anon.max(own));
        Limits::fixed(local.max.min(host_max)).page_aligned(4096)
    }

    #[cfg(not(windows))]
    fn sample(&self) -> Result<Limits> {
        let text = std::fs::read_to_string("/proc/meminfo")?;
        let total = field(&text, "MemTotal:")?;
        let available = field(&text, "MemAvailable:")?;
        let group = self.group.as_ref().ok_or_else(|| invalid("memory controller has no cgroup"))?;
        let (own, anon) = if self.managed {
            let own = std::fs::read_to_string(group.join("memory.current"))?.trim().parse::<usize>()?;
            let stats = std::fs::read_to_string(group.join("memory.stat"))?;
            let anon = stats.lines().find_map(|line| line.strip_prefix("anon "))
                .ok_or_else(|| invalid("cgroup memory.stat has no anon counter"))?.parse::<usize>()?;
            (own, anon)
        } else {
            let status = std::fs::read_to_string("/proc/self/status")?;
            (field(&status, "VmRSS:")?, field(&status, "RssAnon:")?)
        };
        let policy = self.policy.as_ref().ok_or_else(|| invalid("memory policy is absent"))?;
        let local = policy.calculate(total, available, anon, parent_room(group, own, self.managed)?);
        let wsl_reclaimable = field(&text, "Cached:")
            .unwrap_or(0)
            .saturating_add(field(&text, "Buffers:").unwrap_or(0))
            .saturating_add(field(&text, "SReclaimable:").unwrap_or(0));
        let host_max = self.host_ceiling(policy, anon.saturating_add(wsl_reclaimable));
        static PAGE_SIZE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let page = *PAGE_SIZE.get_or_init(|| {
            usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
        });
        Limits::fixed(local.max.min(host_max)).page_aligned(page)
    }

    fn host_ceiling(&self, policy: &Policy, own: usize) -> usize {
        if !self.wsl { return usize::MAX; }
        if let Some((total, available, at)) = self.windows_host
            && at.elapsed() < WINDOWS_HOST_REPORT_TTL
        {
            return policy.calculate(total, available, own, usize::MAX).max;
        }
        policy.fixed_max.unwrap_or(4 * GIB)
    }

    pub fn observe_windows_host(&mut self, total: usize, available: usize) -> Result<()> {
        if total == 0 || available > total {
            return Err(invalid("invalid Windows host memory report").into());
        }
        self.windows_host = Some((total, available, Instant::now()));
        Ok(())
    }

    pub fn refresh(&mut self, worker_active: bool) -> Result<()> {
        if !self.refresh_limits()? {
            return Ok(());
        }
        self.sync_kernel_limits(!worker_active)
    }

    pub fn refresh_limits(&mut self) -> Result<bool> {
        if self.policy.is_none() || self.last_sample.elapsed() < Duration::from_secs(5) {
            return Ok(false);
        }
        self.last_sample = Instant::now();
        let next = self.sample()?;
        if next.max < self.limits.max / 2 && next.max > RUNTIME_FLOOR {
            self.shrink_streak = self.shrink_streak.saturating_add(1);
            if self.shrink_streak < 2 {
                self.last_error = None;
                return Ok(false);
            }
        } else {
            self.shrink_streak = 0;
        }
        self.consider(next);
        self.last_error = None;
        Ok(true)
    }

    pub fn sync_kernel_limits(&self, can_shrink: bool) -> Result<()> {
        self.apply_kernel_limits(can_shrink)
    }

    fn consider(&mut self, next: Limits) {
        let change = next.max.abs_diff(self.limits.max);
        let threshold = (64 * MIB).max(self.limits.max / 10);
        let can_grow = self.limits.max < 4 * GIB || self.last_growth.elapsed() >= Duration::from_secs(30);
        if next.max < self.limits.max && change >= 16 * MIB
            || next.max > self.limits.max && change >= threshold && can_grow
        {
            if next.max > self.limits.max { self.last_growth = Instant::now(); }
            self.limits = next;
        }
    }

    fn apply_kernel_limits(&self, can_shrink: bool) -> Result<()> {
        if !self.managed { return Ok(()); }
        let group = self.group.as_ref().ok_or_else(|| invalid("memory guard has no cgroup"))?;
        let current = std::fs::read_to_string(group.join("memory.current"))?.trim().parse::<usize>()?;
        let old = std::fs::read_to_string(group.join("memory.max"))?;
        let old = if old.trim() == "max" { usize::MAX } else { old.trim().parse()? };
        // Cooperate when an external cgroup governor caps memory.max stricter than our already-applied ceiling.
        if self.applied_kernel_limits.get() == Some((self.limits.high, self.limits.max))
            && old < self.limits.max
            && old >= RUNTIME_FLOOR
        {
            return Ok(());
        }
        if self.limits.max < old && !can_shrink {
            return Ok(());
        }
        let mut changes = vec![("memory.high", self.limits.high)];
        if self.limits.max >= old {
            changes.insert(0, ("memory.max", self.limits.max));
        } else if current < self.limits.high {
            changes.push(("memory.max", self.limits.max));
        }
        let target_pair = (self.limits.high, self.limits.max);
        let should_log = self.applied_kernel_limits.get() != Some(target_pair)
            || self
                .last_guard_log
                .get()
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(900));
        let mut wrote_any = false;
        for (name, expected) in changes {
            let path = group.join(name);
            let value = std::fs::read_to_string(&path)?;
            if value.trim() != expected.to_string() {
                std::fs::write(&path, expected.to_string())?;
                if std::fs::read_to_string(&path)?.trim() != expected.to_string() {
                    return Err(invalid(format!("{name} kernel verification failed")).into());
                }
                wrote_any = true;
                if should_log {
                    eprintln!("CCTX_MEMORY_GUARD {name}={expected}");
                }
            }
        }
        self.applied_kernel_limits.set(Some(target_pair));
        if wrote_any && should_log {
            self.last_guard_log.set(Some(Instant::now()));
        }
        Ok(())
    }

    pub fn status(&self) -> serde_json::Value {
        serde_json::json!({
            "mode":match &self.policy {Some(policy) if policy.fixed_max.is_none()=>"auto",Some(_)=>"capped_auto",None=>"test_default"},
            "limits":self.limits,"kernel_managed":self.managed,"last_error":self.last_error,
            "resident_root_limit":self.limits.root_limit(),
            "wsl":self.wsl,
            "windows_host_report_age_seconds":self.windows_host.map(|(_,_,at)|at.elapsed().as_secs()),
            "windows_host_report_ttl_seconds":WINDOWS_HOST_REPORT_TTL.as_secs(),
            "windows_host_fresh":self.windows_host.is_some_and(|(_,_,at)|at.elapsed()<WINDOWS_HOST_REPORT_TTL),
            "wsl_without_host_report_ceiling_bytes":4 * GIB,
            "reserve_bytes":self.policy.as_ref().and_then(|policy|policy.reserve),
            "reserve_default":"max(2GiB,20% of MemTotal)","sample_interval_seconds":5,"growth_interval_seconds":30,
        })
    }

    pub fn is_managed(&self) -> bool { self.managed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_uses_spare_memory_beyond_four_gib_and_leaves_reserve() {
        let policy = Policy { fixed_max: None, reserve: None };
        let limits = policy.calculate(64 * GIB, 48 * GIB, 2 * GIB, usize::MAX);
        assert_eq!(limits.max, 50 * GIB - 64 * GIB / 5);
        assert!(limits.target > 4 * GIB);
        assert_eq!(limits.root_limit(), 24);
        assert_eq!(Limits::fixed(4 * GIB).root_limit(), 8);
        assert!(limits.target < limits.high && limits.high < limits.max);
    }

    #[test]
    fn parent_room_manual_ceiling_and_low_memory_remain_bounded() {
        let auto = Policy { fixed_max: None, reserve: None };
        assert_eq!(auto.calculate(16 * GIB, 12 * GIB, GIB, GIB).max, GIB);
        assert_eq!(auto.calculate(4 * GIB, 128 * MIB, 0, usize::MAX).max, RUNTIME_FLOOR);
        let fixed = Policy { fixed_max: Some(4 * GIB), reserve: None };
        assert_eq!(fixed.calculate(64 * GIB, 48 * GIB, 0, usize::MAX), Limits::fixed(4 * GIB));
        assert_eq!(fixed.calculate(64 * GIB, 48 * GIB, 0, GIB).max, GIB);
        assert_eq!(auto.calculate(usize::MAX, usize::MAX, usize::MAX, usize::MAX).max,
            usize::MAX - usize::MAX / 5);
    }

    #[test]
    fn invalid_meminfo_is_an_error_not_a_large_success_shaped_budget() {
        assert!(field("MemTotal: invalid kB", "MemTotal:").is_err());
        assert!(field("MemTotal: 1 kB", "MemAvailable:").is_err());
        assert_eq!(field("MemAvailable: 1024 kB", "MemAvailable:").unwrap(), MIB);
    }

    #[test]
    fn shrink_is_prompt_but_growth_has_hysteresis_and_cooldown() {
        let mut controller = Controller::default();
        controller.consider(Limits::fixed(8 * GIB));
        assert_eq!(controller.limits.max, 4 * GIB);
        controller.last_growth = Instant::now() - Duration::from_secs(31);
        controller.consider(Limits::fixed(8 * GIB));
        assert_eq!(controller.limits.max, 8 * GIB);
        controller.consider(Limits::fixed(6 * GIB));
        assert_eq!(controller.limits.max, 6 * GIB);
        controller.consider(Limits::fixed(6 * GIB + MIB));
        assert_eq!(controller.limits.max, 6 * GIB);
        controller.consider(Limits::fixed(6 * GIB - 32 * MIB));
        assert_eq!(controller.limits.max, 6 * GIB - 32 * MIB);
    }

    #[test]
    fn memory_guard_does_not_overwrite_shared_or_busy_cgroups() {
        assert!(Controller::start(PathBuf::from("/tmp/not-a-dedicated-service"), true).is_err());
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("memory.max"), (8 * GIB).to_string()).unwrap();
        std::fs::write(directory.path().join("memory.high"), (7 * GIB).to_string()).unwrap();
        std::fs::write(directory.path().join("memory.current"), (5 * GIB).to_string()).unwrap();
        let controller = Controller {
            limits: Limits::fixed(4 * GIB), group: Some(directory.path().to_path_buf()),
            managed: true, ..Controller::default()
        };
        controller.apply_kernel_limits(false).unwrap();
        assert_eq!(std::fs::read_to_string(directory.path().join("memory.max")).unwrap(), (8 * GIB).to_string());
        controller.apply_kernel_limits(true).unwrap();
        assert_eq!(std::fs::read_to_string(directory.path().join("memory.max")).unwrap(), (8 * GIB).to_string());
        assert_eq!(std::fs::read_to_string(directory.path().join("memory.high")).unwrap(), controller.limits.high.to_string());
        std::fs::write(directory.path().join("memory.current"), GIB.to_string()).unwrap();
        controller.apply_kernel_limits(true).unwrap();
        assert_eq!(std::fs::read_to_string(directory.path().join("memory.max")).unwrap(), (4 * GIB).to_string());

        // External cgroup governor capping memory.max lower (>= RUNTIME_FLOOR) is respected without tug-of-war overwrite.
        std::fs::write(directory.path().join("memory.max"), (2 * GIB).to_string()).unwrap();
        controller.apply_kernel_limits(true).unwrap();
        assert_eq!(std::fs::read_to_string(directory.path().join("memory.max")).unwrap(), (2 * GIB).to_string());
    }

    #[test]
    fn wsl_respects_outer_windows_memory_and_stale_report_fallback() {
        let policy = Policy { fixed_max: None, reserve: None };
        let mut controller = Controller { wsl: true, ..Controller::default() };
        assert_eq!(controller.host_ceiling(&policy, GIB), 4 * GIB);
        controller.observe_windows_host(32 * GIB, 24 * GIB).unwrap();
        assert!(controller.host_ceiling(&policy, GIB) > 4 * GIB);
        controller.observe_windows_host(32 * GIB, GIB).unwrap();
        assert_eq!(controller.host_ceiling(&policy, GIB), RUNTIME_FLOOR);
        controller.windows_host = Some((32 * GIB, 24 * GIB, Instant::now() - Duration::from_secs(300)));
        assert!(controller.host_ceiling(&policy, GIB) > 4 * GIB);
        controller.windows_host = Some((32 * GIB, 24 * GIB, Instant::now() - Duration::from_secs(601)));
        assert_eq!(controller.host_ceiling(&policy, GIB), 4 * GIB);
        assert!(controller.observe_windows_host(0, 0).is_err());
        assert!(controller.observe_windows_host(GIB, 2 * GIB).is_err());
    }

    #[test]
    fn kernel_memory_limits_are_rounded_down_to_native_page_boundaries() {
        let raw = Limits::fixed(15_264_404_276);
        for page in [4096, 65536] {
            let aligned = raw.page_aligned(page).unwrap();
            assert!(aligned.target < aligned.high && aligned.high < aligned.max);
            for (before, after) in [(raw.target, aligned.target), (raw.high, aligned.high), (raw.max, aligned.max)] {
                assert_eq!(after % page, 0);
                assert!(after <= before && before - after < page);
            }
        }
        assert!(raw.page_aligned(0).is_err());
    }

    #[test]
    fn emergency_floor_recovers_immediately_without_waiting_thirty_seconds() {
        let mut controller = Controller::default();
        controller.consider(Limits::fixed(RUNTIME_FLOOR));
        assert_eq!(controller.limits.max, RUNTIME_FLOOR);
        controller.consider(Limits::fixed(16 * GIB));
        assert_eq!(controller.limits.max, 16 * GIB);
    }

    #[test]
    fn large_host_soft_landing_and_sub_four_gib_recovery_avoid_admission_cliffs() {
        let policy = Policy { fixed_max: None, reserve: None };
        // On a 96 GiB host, 20% reserve is 19.2 GiB; with 18 GiB free, soft-landing yields 4 GiB
        // (leaving 14 GiB untouched) instead of collapsing to 64 MiB RUNTIME_FLOOR.
        let soft = policy.calculate(96 * GIB, 16 * GIB, 2 * GIB, usize::MAX);
        assert_eq!(soft.max, 4 * GIB);
        assert_eq!(soft.target, 3 * GIB);

        let mut controller = Controller::default();
        controller.consider(Limits::fixed(3 * GIB));
        assert_eq!(controller.limits.max, 3 * GIB);
        // Recovery from < 4 GiB does not wait for the 30-second growth cooldown.
        controller.consider(Limits::fixed(24 * GIB));
        assert_eq!(controller.limits.max, 24 * GIB);
    }
}
