use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use sysinfo::{ProcessRefreshKind, System};

/// Per-cycle process refresh kind: ONLY cpu + memory (the dynamic fields Apollo
/// consumes via `.cpu_usage()` / `.memory()`). 2026-06-23 perf: the default
/// `refresh_processes()` also re-fetches the expensive STATIC fields
/// (cmd/exe/cwd/environ via `proc_pidpath` + `KERN_PROCARGS` per process) —
/// which Apollo NEVER reads (verified: zero `.cmd()/.exe()/.cwd()` call sites).
/// `process.name()` comes from the basic proc listing (kinfo_proc), not
/// KERN_PROCARGS, so it survives this minimal kind — names stay populated for
/// safety/interactive matching. `stage_sense` (the p95 hotspot at ~27ms) is
/// dominated by this refresh; skipping the wasted static fetches cuts it.
fn proc_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::new().with_cpu().with_memory()
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SystemSnapshot {
    pub timestamp: DateTime<Utc>,
    pub cpu: CpuStats,
    pub memory: MemoryStats,
    pub pressure: PressureStats,
    pub disks: Vec<DiskStats>,
    pub networks: Vec<NetworkStats>,
    pub top_processes: Vec<ProcessStats>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CpuStats {
    pub global_usage: f32,
    pub core_count: usize,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MemoryStats {
    pub total_ram: u64,
    pub used_ram: u64,
    pub free_ram: u64,
    pub total_swap: u64,
    pub used_swap: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PressureStats {
    // 0..1 where 1 == high pressure.
    pub memory_pressure: f64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_delta_bytes_per_sec: f64,
    pub thermal_level: String,
    /// Raw compressor pressure (0.0-1.0): ratio of uncompressed pages in compressor
    /// to total physical pages, scaled by 0.85. Used by the RL threshold agent.
    #[serde(default)]
    pub compressor_pressure: f64,
    /// Physical compressor occupancy: `compressor_page_count / total_pages`.
    /// No free/inactive relief. Dashboard `c=` reads this so compressor RAM
    /// cannot render as `c=0%` while still occupying pages.
    #[serde(default)]
    pub compressor_occupancy: f64,
    /// Composite VM flow score from `VmRate::thrashing_score()`. 0 = quiet,
    /// 5_000+ = actively thrashing the compressor. Distinguishes a sleepy
    /// 70% pressure system from a thrashing 70% pressure system.
    #[serde(default)]
    pub thrashing_score: f64,
    /// Fight-hunt fix (2026-06-10): PHYSICAL memory pressure, preserved
    /// before the daemon's per-cycle aggregation overwrites
    /// `memory_pressure` with the EFFECTIVE value (raw + battery/thermal/
    /// hw/llm boosts). Learning (signal_intel/Kalman/hazard) and the
    /// maintenance purge gate must consume THIS field — purge cannot fix
    /// thermal pressure, and models trained on boosted values learn wrong
    /// baselines (higher on battery). 0.0 = not yet populated this cycle;
    /// consumers fall back to `memory_pressure`.
    #[serde(default)]
    pub memory_pressure_raw: f64,
    /// Fault-in rate: (pageins + swapins + decompressions) pages/sec, signed.
    /// This is the STALL side of VM flow — the cost paid when a process must
    /// fault its working set back from swap/compressor (e.g. switching to an
    /// app backgrounded under a high-volume workload). Distinct from
    /// `thrashing_score` (compression churn) and `swap_delta` (swap size). A
    /// transient spike here on a foreground switch is the microstutter signal.
    /// 0.0 until the second sample. The adaptive-overhead governor consumes
    /// this signal to shed Apollo's optional work before pressure catches up.
    #[serde(default)]
    pub refault_delta_per_sec: f64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DiskStats {
    pub name: String,
    pub mount_point: String,
    pub total_space: u64,
    pub available_space: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NetworkStats {
    pub interface_name: String,
    pub received: u64,
    pub transmitted: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ProcessStats {
    pub pid: u32,
    pub name: String,
    pub cpu_usage: f32,
    pub memory_usage: u64,
    /// CPU/wall-clock ratio from proc_pid_rusage delta.
    /// Low (< 0.05) = I/O-bound (interactive), high (> 0.70) = CPU-bound (build).
    /// Populated by the daemon's main loop; None in one-shot snapshots.
    #[serde(default)]
    pub cpu_wall_ratio: Option<f32>,
}

const TOP_CPU_COUNT: usize = 10;

// Keep only IDs and ranking keys on the stack; never copy names for non-winners.
fn top_cpu_ids(rows: impl Iterator<Item = (u32, f32)>) -> impl Iterator<Item = u32> {
    let mut best = [(0u32, 0.0f32); TOP_CPU_COUNT];
    let mut len = 0;
    for (pid, raw) in rows {
        let cpu = if raw.is_finite() {
            raw
        } else {
            f32::NEG_INFINITY
        };
        let ahead = |&(id, v): &(u32, f32)| v > cpu || (v == cpu && id < pid);
        if len == TOP_CPU_COUNT && ahead(&best[len - 1]) {
            continue;
        }
        let pos = best[..len].partition_point(ahead);
        if pos < TOP_CPU_COUNT {
            len = (len + 1).min(TOP_CPU_COUNT);
            best.copy_within(pos..len - 1, pos + 1);
            best[pos] = (pid, cpu);
        }
    }
    best.into_iter().take(len).map(|(pid, _)| pid)
}

#[derive(Default)]
struct MemoryRateBaseline {
    at: Option<Instant>,
    swap: Option<u64>,
    faults: Option<u64>,
}

impl MemoryRateBaseline {
    fn observe(&mut self, now: Instant, swap: Option<u64>, faults: Option<u64>) -> (f64, f64) {
        let dt = self
            .at
            .map_or(0.0, |at| now.duration_since(at).as_secs_f64());
        let swap_rate = swap.zip(self.swap).map_or(0.0, |(n, p)| {
            (i128::from(n) - i128::from(p)) as f64 / dt.max(0.001)
        });
        let fault_rate = faults.map_or(0.0, |n| refault_rate(n, self.faults, dt));
        *self = Self {
            at: Some(now),
            swap,
            faults,
        };
        (swap_rate, fault_rate)
    }
}

pub struct SystemCollector {
    sys: System,
    memory_rates: MemoryRateBaseline,
    /// Number of process refresh cycles skipped (startup grace).
    pub process_refresh_skip_count: u32,
    /// Light call count (cycles since creation, for startup grace period).
    pub light_call_count: u32,
    /// EMA state for compressor_pressure smoothing (α=0.25).
    /// Applied before the MAX fusion with kernel_pressure to reduce noise
    /// before it enters the Kalman filter in signal_intelligence.
    compressor_ema: f64,
    /// Cross-cycle cache of the built top_processes Vec.
    ///
    /// Built once per `refresh_processes()` call; reused on intermediate
    /// cycles when staggered cadence skips the refresh. Saves the ~5-15ms
    /// cost of iterating ~400 sysinfo processes + collecting + sorting.
    ///
    /// Invariant: cache is invalidated (rebuilt) whenever refresh_processes()
    /// fires this cycle. Between refreshes, sysinfo's per-process cpu_usage
    /// values are identical to the prior call (sysinfo only updates on
    /// refresh_processes), so reusing the Vec is semantically equivalent
    /// to rebuilding it — just cheaper.
    ///
    /// [Bhatt 2009 "Reducing overhead of application tracing"] — recompute
    /// only when source data has changed.
    cached_top_processes: Vec<ProcessStats>,
    /// Whether the most recent snapshot call refreshed the process census.
    /// Consumers must not infer this from duration because light and full
    /// refresh timings overlap across Apple Silicon generations.
    last_process_refresh_performed: bool,
    process_census_revision: u64,
    /// Conservative lower bound of the last real sysinfo process-table
    /// acquisition. A delayed completion is never a new physical census;
    /// cached snapshots never renew this clock.
    last_process_refresh_at: Option<Instant>,
}

/// Pure, bounded physical-pressure census scheduler. A missing, stale,
/// swap-only or invalid VM read is UNKNOWN, never a nominal zero. Unknown
/// selects the existing elevated cadence, not the every-cycle emergency
/// cadence; this does not sample an extra native process or elevate optional
/// Machine Understanding permissions.
fn process_census_interval(physical_vm_pressure: Option<f64>) -> u32 {
    match physical_vm_pressure.filter(|value| value.is_finite() && (0.0..=1.0).contains(value)) {
        Some(value) if value >= 0.80 => 1,
        Some(value) if value >= 0.65 => 4,
        Some(_) => 8,
        None => 4,
    }
}

// sysinfo may finish its physical scan before this thread is scheduled again.
// Never let a post-syscall time promote an old process census. The owner
// already refuses census older than two seconds; a wider acquisition itself
// cannot establish a usable physical inventory at ANY instant in its span.
fn process_census_original_bound(started: Instant, completed: Instant) -> Option<Instant> {
    completed
        .checked_duration_since(started)
        .filter(|span| *span <= Duration::from_secs(2))
        .map(|_| started)
}

#[allow(clippy::new_without_default, dead_code)]
impl SystemCollector {
    pub fn new() -> Self {
        // Use System::new() + targeted refresh instead of System::new_all()
        // to avoid the expensive initial process enumeration at startup.
        // refresh_processes() is called once here to pre-seed the process list so
        // that top_processes is non-empty from cycle 1 (fixes startup blind spot).
        // The 3-cycle grace period still skips refresh_processes on each cycle to
        // avoid double-refresh overhead, but the initial seed ensures decisions
        // are never made with an empty process table.
        let mut sys = System::new();
        sys.refresh_cpu();
        sys.refresh_memory();
        sys.refresh_processes();
        Self {
            sys,
            memory_rates: MemoryRateBaseline::default(),
            process_refresh_skip_count: 0,
            light_call_count: 0,
            compressor_ema: 0.0,
            cached_top_processes: Vec::with_capacity(10),
            last_process_refresh_performed: false,
            process_census_revision: 0,
            last_process_refresh_at: None,
        }
    }

    /// Generation of the actual sysinfo table, even across skipped control ticks.
    /// Not evidence of liveness or authority to act on a PID.
    pub fn process_census_revision(&self) -> u64 {
        self.process_census_revision
    }

    pub fn last_process_refresh_performed(&self) -> bool {
        self.last_process_refresh_performed
    }

    pub fn process_refresh_original_bound_at(&self) -> Option<Instant> {
        self.last_process_refresh_performed
            .then_some(self.last_process_refresh_at)
            .flatten()
    }

    /// Rebuild the top_processes cache from current sysinfo state.
    /// Invariant: caller has just refreshed processes (or is OK with stale).
    fn rebuild_top_processes_cache(&mut self) {
        let sys = &self.sys;
        let winners = top_cpu_ids(
            sys.processes()
                .iter()
                .map(|(pid, p)| (pid.as_u32(), p.cpu_usage())),
        );
        self.cached_top_processes.clear();
        self.cached_top_processes.extend(winners.filter_map(|pid| {
            let process = sys.process(sysinfo::Pid::from_u32(pid))?;
            Some(ProcessStats {
                pid,
                name: process.name().to_owned(),
                cpu_usage: process.cpu_usage(),
                memory_usage: process.memory(),
                cpu_wall_ratio: None,
            })
        }));
    }

    pub fn system(&self) -> &System {
        &self.sys
    }

    pub fn collect_snapshot(&mut self) -> (SystemSnapshot, Duration) {
        self.collect_snapshot_profiled(|_| {})
    }

    pub fn collect_snapshot_profiled(
        &mut self,
        mut mark: impl FnMut(&'static str),
    ) -> (SystemSnapshot, Duration) {
        let snapshot_started_at = Utc::now();
        let start = Instant::now();
        // Refresh system stats — skip process refresh for first 3 cycles
        // (startup grace period: avoids expensive initial enumeration).
        // Lightweight refresh every cycle: CPU + memory + processes only.
        // Full refresh (disk/network) every 30 cycles (~9s at 300ms interval).
        // refresh_all() includes refresh_components() (temps) and disk/net I/O stats —
        // expensive (~30-50ms on macOS with 200 processes) and unneeded each cycle
        // for scheduling decisions. SMC reader handles temps independently.
        // [Bhatt 2009 "Reducing overhead of application tracing"; sysinfo docs]
        self.light_call_count = self.light_call_count.wrapping_add(1);
        self.sys.refresh_cpu();
        mark("census_cpu");
        self.sys.refresh_memory();
        mark("census_memory");
        let refreshed_processes = if self.light_call_count <= 3 {
            self.process_refresh_skip_count += 1;
            false
        } else {
            // Light path: enough for all scheduling decisions.
            // Disk/network refresh was removed — DiskStats/NetworkStats captured
            // but never consumed, and sysinfo's macOS disk refresh triggers the
            // CacheDelete framework logging subsystem (→ logd spam, wasted power).
            let census_started = Instant::now();
            self.sys.refresh_processes_specifics(proc_refresh_kind());
            self.process_census_revision = self.process_census_revision.wrapping_add(1);
            self.last_process_refresh_at =
                process_census_original_bound(census_started, Instant::now());
            true
        };
        self.last_process_refresh_performed = refreshed_processes;
        mark(if refreshed_processes {
            "census_processes"
        } else {
            "census_cached"
        });

        // CPU
        let global_cpu = self.sys.global_cpu_info().cpu_usage();
        let core_count = self.sys.cpus().len();

        // Memory
        let total_ram = self.sys.total_memory();
        let used_ram = self.sys.used_memory();
        let free_ram = self.sys.free_memory();
        let total_swap = self.sys.total_swap();
        let used_swap = self.sys.used_swap();

        // Pressure (public commands, no private APIs)
        let (
            _,
            swap_reading,
            compressor_pressure_raw,
            kernel_pressure,
            refault_cumulative,
            compressor_occupancy,
        ) = collect_pressure_facts();
        mark("census_vm");
        // EMA smoothing on compressor_pressure (α=0.25) to remove single-sample noise
        // before MAX fusion. Kalman in signal_intelligence still smooths the fused value,
        // but pre-smoothing here reduces the noise it has to compensate for (less lag).
        let compressor_pressure =
            smooth_compressor_pressure(self.compressor_ema, compressor_pressure_raw);
        self.compressor_ema = compressor_pressure;
        let mem_pressure = kernel_pressure.max(compressor_pressure);
        let (swap_delta_bps, refault_delta_bps) = self.memory_rates.observe(
            Instant::now(),
            swap_reading.map(|(used, _)| used),
            refault_cumulative,
        );
        let (swap_used_bytes, swap_total_bytes) = swap_reading.unwrap_or((used_swap, total_swap));

        // Disks/networks: captured fields retained for Metrics struct
        // compatibility but never refreshed (see refresh path above).
        let disks = Vec::new();
        let networks = Vec::new();

        // Processes - top 10 by CPU usage. Cross-cycle cache (Phase A self-healing
        // sprint 2026-05-06): rebuild only when refresh_processes() fired this
        // cycle; otherwise reuse last cycle's Vec — sysinfo's per-process
        // cpu_usage values are unchanged between refreshes.
        if refreshed_processes || self.cached_top_processes.is_empty() {
            self.rebuild_top_processes_cache();
        }
        let top_processes = self.cached_top_processes.clone();

        (
            SystemSnapshot {
                timestamp: snapshot_started_at,
                cpu: CpuStats {
                    global_usage: global_cpu,
                    core_count,
                },
                memory: MemoryStats {
                    total_ram,
                    used_ram,
                    free_ram,
                    total_swap,
                    used_swap,
                },
                pressure: PressureStats {
                    memory_pressure: mem_pressure,
                    // Pre-aggregation: raw == measured (the daemon overwrites memory_pressure
                    // with the effective value each cycle; this field keeps the physical one).
                    memory_pressure_raw: mem_pressure,
                    swap_used_bytes,
                    swap_total_bytes,
                    swap_delta_bytes_per_sec: swap_delta_bps,
                    thermal_level: "unknown".to_string(),
                    compressor_pressure,
                    compressor_occupancy,
                    thrashing_score: 0.0, // populated by daemon from pressure collector
                    refault_delta_per_sec: refault_delta_bps,
                },
                disks,
                networks,
                top_processes,
            },
            start.elapsed(),
        )
    }

    /// Compatibility helper for callers that already have a verified physical
    /// pressure value. The daemon uses the explicit optional-pressure version:
    /// a swap-only cache publication is not a nominal VM pressure reading.
    pub fn collect_snapshot_light(&mut self, pressure: f64) -> (SystemSnapshot, Duration) {
        self.collect_snapshot_light_with_verified_pressure(Some(pressure))
    }

    /// Light snapshot without disk/network refresh. The optional hint is
    /// exclusively the *census cadence selector*, never a new sensor reading,
    /// and is not copied into the returned physical pressure snapshot.
    /// Unknown pressure selects the preexisting bounded elevated tier (4),
    /// not an invented 0.0 nominal or an unbudgeted every-cycle census.
    pub fn collect_snapshot_light_with_verified_pressure(
        &mut self,
        physical_vm_pressure: Option<f64>,
    ) -> (SystemSnapshot, Duration) {
        self.collect_snapshot_light_profiled(physical_vm_pressure, |_| {})
    }

    pub fn collect_snapshot_light_profiled(
        &mut self,
        physical_vm_pressure: Option<f64>,
        mut mark: impl FnMut(&'static str),
    ) -> (SystemSnapshot, Duration) {
        let snapshot_started_at = Utc::now();
        let start = Instant::now();

        self.sys.refresh_cpu();
        mark("census_cpu");
        self.sys.refresh_memory();
        mark("census_memory");

        // Staggered process refresh:
        // Normal (<0.65): refresh every 8 cycles (~2.4s)
        // Elevated (0.65-0.80): refresh every 4 cycles (~1.2s)
        // Critical (>0.80): refresh EVERY cycle
        let refresh_interval = process_census_interval(physical_vm_pressure);

        let refreshed_processes = if self.light_call_count.is_multiple_of(refresh_interval) {
            let census_started = Instant::now();
            self.sys.refresh_processes_specifics(proc_refresh_kind());
            self.process_census_revision = self.process_census_revision.wrapping_add(1);
            self.last_process_refresh_at =
                process_census_original_bound(census_started, Instant::now());
            true
        } else {
            false
        };
        self.last_process_refresh_performed = refreshed_processes;
        self.light_call_count = self.light_call_count.wrapping_add(1);

        let refresh_duration = start.elapsed();
        mark(if refreshed_processes {
            "census_processes"
        } else {
            "census_cached"
        });

        let global_cpu = self.sys.global_cpu_info().cpu_usage();
        let core_count = self.sys.cpus().len();

        let total_ram = self.sys.total_memory();
        let used_ram = self.sys.used_memory();
        let free_ram = self.sys.free_memory();
        let total_swap = self.sys.total_swap();
        let used_swap = self.sys.used_swap();

        let (
            _,
            swap_reading,
            compressor_pressure_raw,
            kernel_pressure,
            refault_cumulative,
            compressor_occupancy,
        ) = collect_pressure_facts();
        mark("census_vm");
        let compressor_pressure =
            smooth_compressor_pressure(self.compressor_ema, compressor_pressure_raw);
        self.compressor_ema = compressor_pressure;
        let mem_pressure = kernel_pressure.max(compressor_pressure);
        let (swap_delta_bps, refault_delta_bps) = self.memory_rates.observe(
            Instant::now(),
            swap_reading.map(|(used, _)| used),
            refault_cumulative,
        );
        let (swap_used_bytes, swap_total_bytes) = swap_reading.unwrap_or((used_swap, total_swap));

        // Cross-cycle cache (Phase A): rebuild top_processes only when
        // refresh_processes() actually fired. On staggered-skip cycles the
        // cached Vec is reused — sysinfo's per-process cpu_usage is unchanged
        // since last refresh.
        if refreshed_processes || self.cached_top_processes.is_empty() {
            self.rebuild_top_processes_cache();
        }
        let top_processes = self.cached_top_processes.clone();

        (
            SystemSnapshot {
                timestamp: snapshot_started_at,
                cpu: CpuStats {
                    global_usage: global_cpu,
                    core_count,
                },
                memory: MemoryStats {
                    total_ram,
                    used_ram,
                    free_ram,
                    total_swap,
                    used_swap,
                },
                pressure: PressureStats {
                    memory_pressure: mem_pressure,
                    // Pre-aggregation: raw == measured (the daemon overwrites memory_pressure
                    // with the effective value each cycle; this field keeps the physical one).
                    memory_pressure_raw: mem_pressure,
                    swap_used_bytes,
                    swap_total_bytes,
                    swap_delta_bytes_per_sec: swap_delta_bps,
                    thermal_level: "unknown".to_string(),
                    compressor_pressure,
                    compressor_occupancy,
                    thrashing_score: 0.0, // populated by daemon from pressure collector
                    refault_delta_per_sec: refault_delta_bps,
                },
                disks: vec![],    // skipped in light mode
                networks: vec![], // skipped in light mode
                top_processes,
            },
            refresh_duration,
        )
    }

    /// Like `collect_snapshot_light()` but skips `refresh_processes()`,
    /// reusing the cached process list from the previous cycle.
    ///
    /// Safe in dry-run mode only: `execute_actions()` is a no-op so stale
    /// process data never reaches OS-mutating calls. Eliminates the dominant
    /// per-cycle cost (~50-100ms sysinfo process enumeration on macOS).
    pub fn collect_snapshot_no_process_refresh(&mut self) -> (SystemSnapshot, Duration) {
        let snapshot_started_at = Utc::now();
        let start = Instant::now();
        self.sys.refresh_cpu();
        self.sys.refresh_memory();
        // Intentionally no refresh_processes() — reuse cached list.
        self.last_process_refresh_performed = false;

        let global_cpu = self.sys.global_cpu_info().cpu_usage();
        let core_count = self.sys.cpus().len();

        let total_ram = self.sys.total_memory();
        let used_ram = self.sys.used_memory();
        let free_ram = self.sys.free_memory();
        let total_swap = self.sys.total_swap();
        let used_swap = self.sys.used_swap();

        let (
            _,
            swap_reading,
            compressor_pressure_raw,
            kernel_pressure,
            refault_cumulative,
            compressor_occupancy,
        ) = collect_pressure_facts();
        let compressor_pressure =
            smooth_compressor_pressure(self.compressor_ema, compressor_pressure_raw);
        self.compressor_ema = compressor_pressure;
        let mem_pressure = kernel_pressure.max(compressor_pressure);
        let (swap_delta_bps, refault_delta_bps) = self.memory_rates.observe(
            Instant::now(),
            swap_reading.map(|(used, _)| used),
            refault_cumulative,
        );
        let (swap_used_bytes, swap_total_bytes) = swap_reading.unwrap_or((used_swap, total_swap));

        // Cross-cycle cache (Phase A): no_process_refresh path NEVER refreshes,
        // so always reuse cached top_processes. Only rebuild on first call
        // (when cache empty after `new()`'s initial seed refresh_processes()).
        if self.cached_top_processes.is_empty() {
            self.rebuild_top_processes_cache();
        }
        let top_processes = self.cached_top_processes.clone();

        (
            SystemSnapshot {
                timestamp: snapshot_started_at,
                cpu: CpuStats {
                    global_usage: global_cpu,
                    core_count,
                },
                memory: MemoryStats {
                    total_ram,
                    used_ram,
                    free_ram,
                    total_swap,
                    used_swap,
                },
                pressure: PressureStats {
                    memory_pressure: mem_pressure,
                    // Pre-aggregation: raw == measured (the daemon overwrites memory_pressure
                    // with the effective value each cycle; this field keeps the physical one).
                    memory_pressure_raw: mem_pressure,
                    swap_used_bytes,
                    swap_total_bytes,
                    swap_delta_bytes_per_sec: swap_delta_bps,
                    thermal_level: "unknown".to_string(),
                    compressor_pressure,
                    compressor_occupancy,
                    thrashing_score: 0.0,
                    refault_delta_per_sec: refault_delta_bps,
                },
                disks: vec![],
                networks: vec![],
                top_processes,
            },
            start.elapsed(),
        )
    }
}

/// Read a u64 sysctl value directly via libc — no subprocess, ~200 ns.
pub(crate) fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
    let mut val: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut val as *mut u64 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 {
        Some(val)
    } else {
        None
    }
}

fn smooth_compressor_pressure(previous: f64, raw: f64) -> f64 {
    let smoothed = previous * 0.75 + raw.clamp(0.0, 1.0) * 0.25;
    if smoothed < 1e-12 {
        0.0
    } else {
        smoothed
    }
}

/// Physical compressor occupancy: pages the compressor holds / total RAM pages.
/// Relief must not touch this — occupancy is what the operator sees as `c=`.
pub(crate) fn compressor_occupancy_ratio(phys_pages: f64, total_pages: f64) -> f64 {
    if !phys_pages.is_finite() || !total_pages.is_finite() || total_pages <= 0.0 {
        return 0.0;
    }
    (phys_pages.max(0.0) / total_pages).clamp(0.0, 1.0)
}

/// Relieved compressor pressure used for fused `memory_pressure`.
/// Free/inactive/purgeable pages can drive this to 0 even when occupancy > 0.
pub(crate) fn compressor_pressure_relieved(
    phys_pages: f64,
    logical_pages: f64,
    free_count: f64,
    soft_available: f64,
    total_pages: f64,
) -> f64 {
    if !total_pages.is_finite() || total_pages <= 0.0 {
        return 0.0;
    }
    let phys = phys_pages.max(0.0);
    let logical = logical_pages.max(0.0);
    let blended = phys * 0.65 + logical * 0.35;
    let raw = (blended / total_pages).clamp(0.0, 1.0) * 0.85;
    let free_relief = (free_count.max(0.0) / total_pages) * 0.65;
    let soft_relief = (soft_available.max(0.0) / total_pages) * 0.45;
    let relief = (free_relief + soft_relief).min(0.40);
    (raw - relief).max(0.0)
}

type PressureFacts = (f64, Option<(u64, u64)>, f64, f64, Option<u64>, f64);

/// Returns (fused, swap pair, compressor pressure, kernel pressure, refault count, occupancy).
/// `memory_pressure_fused` = MAX(kernel_pressure, compressor_pressure_raw) — callers that want
/// EMA-smoothed compressor should recompute the fusion with the smoothed value.
fn collect_pressure_facts() -> PressureFacts {
    // Cumulative fault-in counter (pageins+swapins+decompressions). Filled from
    // the same host_statistics64 read used for compressor pressure. Pure: the
    // per-cycle derivative is computed by the stateful collector.
    let mut refault_cumulative = None;
    // kern.memorystatus_level: 0–100 (% memory available).
    // Faster than spawning /usr/bin/memory_pressure — direct kernel read.
    let kernel_pressure = sysctl_u64(c"kern.memorystatus_level")
        .map(|level| (1.0 - (level as f64 / 100.0)).clamp(0.0, 1.0))
        .unwrap_or(0.0);

    // Compressor pressure: macOS reports 0 swap even when 4+ GB are compressed.
    // The compressor uses RAM and causes decompression latency, so it IS pressure.
    // We read raw VM stats via host_statistics64 to get the logical uncompressed size
    // held in the compressor.  Blend: MAX(kernel_pressure, compressor_ratio × 0.85)
    // so Apollo acts early when the compressor is thrashing even if jetsam hasn't fired.
    let (compressor_pressure, compressor_occupancy) =
        if let Some((s, page_size)) = crate::engine::host_vm_info::read_vm_counters() {
            refault_cumulative = Some(
                s.pageins
                    .wrapping_add(s.swapins)
                    .wrapping_add(s.decompressions),
            );
            // Fall back to counted resident pages if the capacity query failed,
            // never to a fictitious host of one page. Free includes speculative.
            let total_pages = sysctl_u64(c"hw.memsize")
                .and_then(|n| n.checked_div(page_size))
                .filter(|&n| n > 0)
                .unwrap_or_else(|| {
                    u64::from(s.free_count)
                        + u64::from(s.active_count)
                        + u64::from(s.inactive_count)
                        + u64::from(s.wire_count)
                        + u64::from(s.compressor_page_count)
                }) as f64;
            let physical = f64::from(s.compressor_page_count);
            let pressure = compressor_pressure_relieved(
                physical,
                s.total_uncompressed_pages_in_compressor as f64,
                f64::from(s.free_count),
                f64::from(s.inactive_count) + f64::from(s.purgeable_count),
                total_pages,
            );
            (pressure, compressor_occupancy_ratio(physical, total_pages))
        } else {
            (0.0, 0.0)
        };
    // Use the higher of the two signals so Apollo acts on whichever is worse.
    let memory_pressure = kernel_pressure.max(compressor_pressure);

    // vm.swapusage is a struct xsw_usage { total, avail, used, pagesize, encrypted }
    // all fields are u64.  Layout: [total, avail, used, pagesize, encrypted_flag]
    let mut xsw = [0u64; 5];
    let mut len = std::mem::size_of_val(&xsw);
    let swap_ok = unsafe {
        libc::sysctlbyname(
            c"vm.swapusage".as_ptr(),
            xsw.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;

    let swap_reading =
        (swap_ok && len >= 3 * std::mem::size_of::<u64>()).then_some((xsw[2], xsw[0]));
    (
        memory_pressure,
        swap_reading,
        compressor_pressure,
        kernel_pressure,
        refault_cumulative,
        compressor_occupancy,
    )
}

/// Per-cycle fault-in rate from a cumulative counter + previous sample.
/// Signed (negative is impossible for a monotonic counter, but a wrap or
/// counter reset yields 0 rather than a bogus huge spike). [Phase 0]
fn refault_rate(cumulative: u64, prev: Option<u64>, dt_secs: f64) -> f64 {
    match prev {
        Some(p) if cumulative >= p => (cumulative - p) as f64 / dt_secs.max(0.001),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_cpu_matches_reference_for_empty_tied_and_crowded_tables() {
        for count in [0, 1, 9, 10, 11, 1024] {
            let input: Vec<_> = (0..count)
                .rev()
                .map(|pid| {
                    let cpu = if pid % 13 == 0 {
                        f32::NAN
                    } else {
                        (pid % 19) as f32
                    };
                    (pid, cpu)
                })
                .collect();
            let mut reference = input.clone();
            reference.sort_by(|(a, x), (b, y)| {
                let key = |v: f32| if v.is_finite() { v } else { f32::NEG_INFINITY };
                key(*y).total_cmp(&key(*x)).then(a.cmp(b))
            });
            let expected: Vec<_> = reference.iter().take(10).map(|row| row.0).collect();
            assert_eq!(top_cpu_ids(input.into_iter()).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn host_fluidity_probes_balance_kernel_rights() {
        // Isolate the task-wide reference count from other concurrently running tests.
        const CHILD: &str = "APOLLO_HOST_REF_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            assert!(std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "collector::tests::host_fluidity_probes_balance_kernel_rights"
                ])
                .env(CHILD, "1")
                .status()
                .unwrap()
                .success());
            return;
        }
        extern "C" {
            fn mach_port_get_refs(task: u32, name: u32, right: i32, refs: *mut u32) -> i32;
            fn mach_port_deallocate(task: u32, name: u32) -> i32;
        }
        #[allow(deprecated)]
        let (task, host) = unsafe { (libc::mach_task_self(), libc::mach_host_self()) };
        let refs = || {
            let mut count = 0;
            assert_eq!(unsafe { mach_port_get_refs(task, host, 0, &mut count) }, 0);
            count
        };
        let before = refs();
        for _ in 0..32 {
            let _ = collect_pressure_facts();
            assert!(crate::engine::host_vm_info::read_vm_stats().is_some());
            assert!(!crate::engine::cpu_saturation::read_per_core_ticks().is_empty());
        }
        assert_eq!(refs(), before);
        assert_eq!(unsafe { mach_port_deallocate(task, host) }, 0);
    }

    #[test]
    fn sensor_gaps_do_not_invent_memory_churn() {
        let mut rates = MemoryRateBaseline::default();
        let t = Instant::now();
        let mut sample = |s, swap, faults| rates.observe(t + Duration::from_secs(s), swap, faults);
        assert_eq!(sample(0, Some(100), Some(1000)), (0.0, 0.0));
        assert_eq!(sample(1, None, Some(1010)), (0.0, 10.0));
        assert_eq!(sample(2, Some(120), None), (0.0, 0.0));
        assert_eq!(sample(3, Some(110), Some(5000)), (-10.0, 0.0));
        assert_eq!(sample(4, Some(120), Some(2)), (10.0, 0.0));
        assert_eq!(sample(5, Some(120), Some(5)), (0.0, 3.0));
    }

    // ── Struct construction ──────────────────────────────────────────────────

    #[test]
    fn system_snapshot_fields_accessible() {
        let snap = SystemSnapshot {
            timestamp: chrono::Utc::now(),
            cpu: CpuStats {
                global_usage: 42.0,
                core_count: 8,
            },
            memory: MemoryStats {
                total_ram: 8 * 1024 * 1024 * 1024,
                used_ram: 4 * 1024 * 1024 * 1024,
                free_ram: 4 * 1024 * 1024 * 1024,
                total_swap: 2 * 1024 * 1024 * 1024,
                used_swap: 512 * 1024 * 1024,
            },
            pressure: PressureStats {
                memory_pressure: 0.45,
                // Pre-aggregation: raw == measured (the daemon overwrites memory_pressure
                // with the effective value each cycle; this field keeps the physical one).
                memory_pressure_raw: 0.45,
                swap_used_bytes: 512 * 1024 * 1024,
                swap_total_bytes: 2 * 1024 * 1024 * 1024,
                swap_delta_bytes_per_sec: 1_000_000.0,
                thermal_level: "nominal".to_string(),
                compressor_pressure: 0.30,
                compressor_occupancy: 0.12,
                thrashing_score: 0.0,
                refault_delta_per_sec: 0.0,
            },
            disks: vec![],
            networks: vec![],
            top_processes: vec![],
        };
        assert_eq!(snap.cpu.core_count, 8);
        assert!((snap.cpu.global_usage - 42.0).abs() < 0.01);
        assert_eq!(snap.pressure.thermal_level, "nominal");
    }

    #[test]
    fn process_stats_cpu_wall_ratio_defaults_none() {
        let ps = ProcessStats {
            pid: 1234,
            name: "test_proc".to_string(),
            cpu_usage: 5.5,
            memory_usage: 1024 * 1024,
            cpu_wall_ratio: None,
        };
        assert!(ps.cpu_wall_ratio.is_none());
        assert_eq!(ps.name, "test_proc");
    }

    // ── EMA math (mirrors collect_snapshot EMA logic) ────────────────────────

    #[test]
    fn compressor_ema_flushes_operational_zero() {
        assert_eq!(smooth_compressor_pressure(1e-323, 0.0), 0.0);
        assert!((smooth_compressor_pressure(0.4, 0.2) - 0.35).abs() < 1e-12);
    }

    #[test]
    fn ram_panel_occupancy_survives_relief_that_zeros_actuation_pressure() {
        // Live 16 GB host numbers from 2026-09-17: ~30k compressor pages,
        // lots of inactive, relief cancelled the blended signal.
        let total = 1_048_576.0;
        let phys = 30_233.0;
        let occupancy = compressor_occupancy_ratio(phys, total);
        let relieved = compressor_pressure_relieved(phys, 173_417.0, 12_194.0, 420_060.0, total);
        assert!(
            relieved < 1e-9,
            "relief still zeros actuation pressure: {relieved}"
        );
        assert!(
            occupancy > 0.02 && occupancy < 0.04,
            "physical occupancy must remain visible, got {occupancy}"
        );
        assert_eq!(compressor_occupancy_ratio(0.0, total), 0.0);
        assert_eq!(compressor_occupancy_ratio(phys, 0.0), 0.0);
    }

    #[test]
    fn ema_converges_to_target() {
        // After N steps, EMA should be within ε of the constant input.
        let alpha = 0.25f64;
        let target = 0.60;
        let mut ema = 0.0f64;
        for _ in 0..40 {
            ema = ema * (1.0 - alpha) + target * alpha;
        }
        assert!(
            (ema - target).abs() < 0.01,
            "EMA should converge: got {ema:.4}"
        );
    }

    #[test]
    fn ema_alpha_bounds_hold() {
        // EMA output should always remain within [0, 1] for inputs in [0, 1].
        let alpha = 0.25f64;
        let mut ema = 0.0f64;
        let inputs = [0.0, 0.5, 1.0, 0.8, 0.2, 0.0, 0.9];
        for &v in &inputs {
            ema = ema * (1.0 - alpha) + v * alpha;
            assert!((0.0..=1.0).contains(&ema), "EMA out of range: {ema}");
        }
    }

    // ── Pressure fusion logic ────────────────────────────────────────────────

    #[test]
    fn pressure_fusion_takes_max() {
        // mem_pressure = kernel_pressure.max(compressor_pressure)
        let kernel = 0.40f64;
        let compressor = 0.65f64;
        let fused = kernel.max(compressor);
        assert!(
            (fused - compressor).abs() < 1e-9,
            "should take compressor when higher"
        );

        let kernel2 = 0.80f64;
        let compressor2 = 0.30f64;
        let fused2 = kernel2.max(compressor2);
        assert!(
            (fused2 - kernel2).abs() < 1e-9,
            "should take kernel when higher"
        );
    }

    #[test]
    fn pressure_fusion_clamped_to_unit_interval() {
        // Even with extreme raw values, fused result should be in [0, 1].
        for (k, c) in [
            (0.0_f64, 0.0_f64),
            (1.0, 1.0),
            (0.5, 0.5),
            (1.0, 0.0),
            (0.0, 1.0),
        ] {
            let fused = k.max(c);
            assert!((0.0..=1.0).contains(&fused));
        }
    }

    // ── collect_pressure_facts smoke test ───────────────────────────────────

    #[test]
    fn collect_pressure_facts_returns_valid_range() {
        let (fused, swap, comp_raw, kernel, refault, occupancy) = collect_pressure_facts();
        let (swap_used, swap_total) = swap.expect("host swap reading");
        assert!(
            refault.is_some_and(|n| n < u64::MAX),
            "refault cumulative sane: {refault:?}"
        );
        // refault_rate: monotonic delta / dt; counter reset or no-prev → 0.
        assert_eq!(refault_rate(1000, Some(900), 1.0), 100.0);
        assert_eq!(refault_rate(1000, None, 1.0), 0.0, "no prev → 0");
        assert_eq!(
            refault_rate(500, Some(900), 1.0),
            0.0,
            "counter reset/wrap → 0, never a bogus negative or huge spike"
        );
        assert_eq!(
            refault_rate(2000, Some(1000), 0.5),
            2000.0,
            "rate scales with 1/dt"
        );
        // All pressure values must be in [0, 1].
        assert!((0.0..=1.0).contains(&fused), "fused={fused}");
        assert!((0.0..=1.0).contains(&comp_raw), "comp_raw={comp_raw}");
        assert!((0.0..=1.0).contains(&kernel), "kernel={kernel}");
        assert!((0.0..=1.0).contains(&occupancy), "occupancy={occupancy}");
        // Swap values must be non-negative.
        assert!(
            swap_used <= swap_total || swap_total == 0,
            "swap_used ({swap_used}) > swap_total ({swap_total})"
        );
        // fused must be max(kernel, comp_raw) — may differ by EMA rounding
        let expected_min = kernel.max(comp_raw);
        assert!(
            fused >= expected_min - 1e-9,
            "fused={fused} < max(k,c)={expected_min}"
        );
    }

    // ── SystemCollector construction ─────────────────────────────────────────

    #[test]
    fn system_collector_new_does_not_panic() {
        // Verifies that initialization (including refresh_processes) completes.
        let collector = SystemCollector::new();
        assert_eq!(collector.light_call_count, 0);
    }

    #[test]
    fn collect_snapshot_light_returns_valid_pressure() {
        let mut collector = SystemCollector::new();
        let (snap, _) = collector.collect_snapshot_light(0.5);
        assert!((0.0..=1.0).contains(&snap.pressure.memory_pressure));
        assert!((0.0..=1.0).contains(&snap.pressure.compressor_pressure));
        assert!(
            snap.pressure.swap_used_bytes <= snap.pressure.swap_total_bytes
                || snap.pressure.swap_total_bytes == 0
        );
    }

    #[test]
    fn collect_snapshot_light_increments_light_call_count() {
        let mut collector = SystemCollector::new();
        assert_eq!(collector.light_call_count, 0);
        let _ = collector.collect_snapshot_light(0.5);
        assert_eq!(collector.light_call_count, 1);
        let _ = collector.collect_snapshot_light(0.5);
        assert_eq!(collector.light_call_count, 2);
    }

    #[test]
    fn missing_vm_is_not_a_nominal_census_tier_or_an_unbounded_refresh() {
        assert_eq!(process_census_interval(Some(0.1)), 8);
        assert_eq!(process_census_interval(Some(0.69)), 4);
        assert_eq!(process_census_interval(Some(0.9)), 1);
        for invalid in [
            None,
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(-0.1),
            Some(1.1),
        ] {
            assert_eq!(process_census_interval(invalid), 4);
        }
        let mut unknown = SystemCollector::new();
        unknown.light_call_count = 1;
        let _ = unknown.collect_snapshot_light_with_verified_pressure(None);
        assert!(!unknown.last_process_refresh_performed());
        unknown.light_call_count = 4;
        let _ = unknown.collect_snapshot_light_with_verified_pressure(None);
        assert!(unknown.last_process_refresh_performed());
        // The same original light-cycle slot with a verified high VM reading
        // is eligible for a REAL census, never for a synthetic native RSS.
        let mut high = SystemCollector::new();
        high.light_call_count = 1;
        let _ = high.collect_snapshot_light_with_verified_pressure(Some(0.9));
        assert!(high.last_process_refresh_performed());
        assert!(high.process_refresh_original_bound_at().is_some());
    }

    #[test]
    fn collector_reports_whether_process_refresh_ran() {
        let mut collector = SystemCollector::new();
        assert!(!collector.last_process_refresh_performed());
        assert_eq!(collector.process_census_revision(), 0);

        let before_physical_refresh = Instant::now();
        let _ = collector.collect_snapshot_light(0.5);
        assert!(collector.last_process_refresh_performed());
        assert_eq!(collector.process_census_revision(), 1);
        let original = collector
            .process_refresh_original_bound_at()
            .expect("real sysinfo refresh has an original bounded receipt");
        assert!(original >= before_physical_refresh);
        assert!(original <= Instant::now());

        let _ = collector.collect_snapshot_light(0.5);
        assert!(!collector.last_process_refresh_performed());
        assert_eq!(collector.process_refresh_original_bound_at(), None);

        let _ = collector.collect_snapshot_no_process_refresh();
        assert!(!collector.last_process_refresh_performed());
        assert_eq!(collector.process_refresh_original_bound_at(), None);
        assert_eq!(collector.process_census_revision(), 1);
        let _ = collector.collect_snapshot_light(0.9);
        assert_eq!(collector.process_census_revision(), 2);
    }

    #[test]
    fn delayed_sysinfo_census_never_becomes_a_postissued_source1_opportunity() {
        let origin = Instant::now();
        let started = origin + Duration::from_millis(300);
        // Kernel census returned before issuance at t=500ms; worker resumed
        // much later. A post-return timestamp is not an XNU acquisition.
        let delayed_completion = origin + Duration::from_millis(1100);
        let conservative = process_census_original_bound(started, delayed_completion)
            .expect("bounded sysinfo refresh remains eligible");
        assert_eq!(conservative, started);
        assert!(conservative < origin + Duration::from_millis(500));
        assert_eq!(
            process_census_original_bound(started, started + Duration::from_millis(20)),
            Some(started),
            "normal fast process census is still usable"
        );
        assert_eq!(
            process_census_original_bound(started, started + Duration::from_secs(3)),
            None,
            "unbounded process census must be censored, not stamped as a new one"
        );
        assert_eq!(
            process_census_original_bound(delayed_completion, started),
            None,
            "a reversed syscall window has no native acquisition"
        );
    }

    #[test]
    fn swap_delta_is_zero_on_first_call() {
        let mut collector = SystemCollector::new();
        // On first collect_snapshot, prev_swap_at is None → delta = 0.
        let (snap, _) = collector.collect_snapshot();
        assert_eq!(
            snap.pressure.swap_delta_bytes_per_sec, 0.0,
            "first-call delta should be 0"
        );
    }

    // ── Serialization round-trip ─────────────────────────────────────────────

    #[test]
    fn process_stats_serde_roundtrip() {
        let ps = ProcessStats {
            pid: 5678,
            name: "roundtrip_proc".to_string(),
            cpu_usage: 12.5,
            memory_usage: 2 * 1024 * 1024,
            cpu_wall_ratio: Some(0.45),
        };
        let json = serde_json::to_string(&ps).expect("serialize");
        let ps2: ProcessStats = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(ps2.pid, ps.pid);
        assert_eq!(ps2.name, ps.name);
        assert!((ps2.cpu_usage - ps.cpu_usage).abs() < 0.01);
        assert_eq!(ps2.cpu_wall_ratio, ps.cpu_wall_ratio);
    }

    #[test]
    fn process_stats_cpu_wall_ratio_default_is_none() {
        // When cpu_wall_ratio is absent from JSON, it should default to None.
        let json = r#"{"pid":9,"name":"old_proc","cpu_usage":3.0,"memory_usage":1024}"#;
        let ps: ProcessStats =
            serde_json::from_str(json).expect("deserialize without cpu_wall_ratio");
        assert!(ps.cpu_wall_ratio.is_none());
    }

    // ── Sensor-age honesty: timestamp must precede the sysinfo refresh ──────
    //
    // Regression guard for temporal aliasing: if `SystemSnapshot.timestamp`
    // is captured AFTER `refresh_processes()`, then `now() - timestamp`
    // under-reports the true sensor age by ~50-100ms on M1 — masking ghost
    // state in `SensorAgeFeature`. These tests pin the timestamp to the
    // gathering window so the scorer's uncertainty rises honestly.
    //
    // [Hellerstein 2004 §9; Welch & Bishop 2006 — measurement covariance ∝ delay]

    #[test]
    fn snapshot_timestamp_captured_before_refresh_returns() {
        // The timestamp must be ≤ now() at return; trivially true, but pins
        // the invariant against a future regression that stamps in the future.
        let mut c = SystemCollector::new();
        let before = Utc::now();
        let (snap, _) = c.collect_snapshot();
        let after = Utc::now();
        assert!(
            snap.timestamp >= before && snap.timestamp <= after,
            "timestamp {} outside [{}, {}]",
            snap.timestamp,
            before,
            after
        );
    }

    #[test]
    fn snapshot_timestamp_predates_refresh_completion() {
        let mut c = SystemCollector::new();
        for _ in 0..4 {
            let _ = c.collect_snapshot();
        }
        let (snap, _) = c.collect_snapshot();
        let observed_at = Utc::now();
        let age_ms = (observed_at - snap.timestamp).num_milliseconds();
        assert!(age_ms >= 0, "negative age: {age_ms}ms");
        assert!(age_ms < 5_000, "implausible age: {age_ms}ms");
    }

    #[test]
    fn snapshot_age_grows_with_post_collection_delay() {
        let mut c = SystemCollector::new();
        for _ in 0..4 {
            let _ = c.collect_snapshot();
        }
        let (snap, _) = c.collect_snapshot();
        let delay_ms = 25u64;
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        let age_ms = (Utc::now() - snap.timestamp).num_milliseconds();
        assert!(
            age_ms >= delay_ms as i64,
            "age {age_ms}ms < injected delay {delay_ms}ms — timestamp captured after refresh?"
        );
    }

    #[test]
    fn light_snapshot_timestamp_also_predates_refresh() {
        let mut c = SystemCollector::new();
        let before = Utc::now();
        let (snap, _) = c.collect_snapshot_light(0.5);
        let after = Utc::now();
        assert!(
            snap.timestamp >= before && snap.timestamp <= after,
            "light timestamp {} outside [{}, {}]",
            snap.timestamp,
            before,
            after
        );
    }

    #[test]
    fn light_refresh_specifics_preserves_process_names() {
        // 2026-06-23 perf: the per-cycle process refresh switched to a
        // cpu+memory-only ProcessRefreshKind (skips the expensive cmd/exe/cwd
        // static refetch Apollo never reads — the stage_sense p95 hotspot).
        // process.name() comes from the basic proc listing (kinfo_proc), NOT
        // KERN_PROCARGS, so it MUST survive — empty names would break every
        // safety/interactive name match catastrophically. Exercises the real
        // refresh on the test host.
        let mut c = SystemCollector::new();
        // pressure >= 0.80 → refresh_interval = 1, so the specifics refresh fires.
        let _ = c.collect_snapshot_light(0.90);
        let (snap, _) = c.collect_snapshot_light(0.90);
        assert!(
            !snap.top_processes.is_empty(),
            "should observe processes on the test host"
        );
        let named = snap
            .top_processes
            .iter()
            .filter(|p| !p.name.is_empty())
            .count();
        assert!(
            named > 0,
            "process names must survive the cpu+memory-only refresh — {} of {} had names",
            named,
            snap.top_processes.len()
        );
    }

    #[test]
    fn no_process_refresh_snapshot_timestamp_predates_refresh() {
        let mut c = SystemCollector::new();
        let before = Utc::now();
        let (snap, _) = c.collect_snapshot_no_process_refresh();
        let after = Utc::now();
        assert!(
            snap.timestamp >= before && snap.timestamp <= after,
            "no-refresh timestamp {} outside [{}, {}]",
            snap.timestamp,
            before,
            after
        );
    }

    // ── Phase A — Cross-cycle top_processes cache invariants ─────────────────

    #[test]
    fn cache_persists_between_staggered_skips() {
        // Light snapshot at low pressure (Normal zone): refresh_interval=8.
        // First call: refresh fires (light_call_count=0 % 8 == 0), cache built.
        // Calls 1..=7: refresh skipped, cache reused — same Vec returned.
        let mut c = SystemCollector::new();
        let (snap1, _) = c.collect_snapshot_light(0.5);
        let pids1: Vec<u32> = snap1.top_processes.iter().map(|p| p.pid).collect();
        // Subsequent skipped cycles must return identical pid order.
        for _ in 0..5 {
            let (snap_n, _) = c.collect_snapshot_light(0.5);
            let pids_n: Vec<u32> = snap_n.top_processes.iter().map(|p| p.pid).collect();
            assert_eq!(
                pids_n, pids1,
                "cache should preserve pid order across staggered skips"
            );
        }
    }

    #[test]
    fn cache_seeded_by_constructor_via_first_call() {
        // After `new()`, the cache field starts empty; first collect_*_no_process_refresh
        // call rebuilds it from sysinfo's seeded process list (refresh_processes() in new()).
        let mut c = SystemCollector::new();
        assert!(
            c.cached_top_processes.is_empty(),
            "cache empty before first collect call"
        );
        let (snap, _) = c.collect_snapshot_no_process_refresh();
        // Either populated from cache or empty if no processes — but the cache field
        // must now reflect the snapshot.
        assert_eq!(snap.top_processes.len(), c.cached_top_processes.len());
    }

    #[test]
    fn cache_rebuilds_when_refresh_fires() {
        // Critical pressure (>=0.80) → refresh_interval=1, every cycle fires refresh.
        // Cache should be rebuilt on each call (testable via length stability).
        let mut c = SystemCollector::new();
        for _ in 0..5 {
            let (snap, _) = c.collect_snapshot_light(0.85);
            // top_processes ≤ 10 per design.
            assert!(snap.top_processes.len() <= 10);
        }
    }

    // ── Micro-benchmark: collect_pressure_facts latency ──────────────────────

    #[test]
    fn bench_collect_pressure_facts_latency() {
        // Warm-up
        for _ in 0..3 {
            let _ = collect_pressure_facts();
        }
        let start = std::time::Instant::now();
        let n = 20;
        for _ in 0..n {
            let _ = collect_pressure_facts();
        }
        let elapsed = start.elapsed();
        let per_call_ms = elapsed.as_secs_f64() * 1000.0 / n as f64;
        // Two sysctl calls + host_statistics64 should complete in < 5ms each.
        assert!(
            // Widened 2026-09-06: the old bound measured the machine, not the
            // code. The gate runs 3071 tests in parallel right after a release
            // build, and budgets within ~10x of scheduler noise fail there for
            // reasons no diff caused. This one still catches what matters — an
            // algorithmic regression shows up orders of magnitude away.
            per_call_ms < 250.0,
            "collect_pressure_facts is algorithmically slow: {per_call_ms:.2}ms/call"
        );
    }
}
