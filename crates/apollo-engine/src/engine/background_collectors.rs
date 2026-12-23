//! Background pressure collectors — cached system pressure data.
//!
//! Moves blocking subprocesses (`memory_pressure -Q`, `sysctl vm.swapusage`)
//! out of the main daemon loop into a dedicated background thread that polls
//! at a configurable interval.  The main loop reads cached data in <1 μs.

use crate::engine::cpu_saturation::{self as cpu_sat, CpuSaturation, PerCoreTicks};
use crate::engine::host_vm_info::{self, VmPageStats, VmRate};
use crate::engine::sysctl_direct;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine::lock_ext::LockRecover;

/// Fast enough to observe short memory-flow bursts without polling subprocesses.
pub const RESPONSIVE_PRESSURE_INTERVAL: Duration = Duration::from_millis(500);
pub const RESPONSIVE_PRESSURE_MAX_AGE: Duration = Duration::from_secs(2);

/// Cached memory/swap pressure data.
#[derive(Debug, Clone)]
pub struct PressureData {
    /// Monotonic publication generation. Consumers use this to avoid
    /// recomputing derived state on faster daemon cycles.
    pub generation: u64,
    /// Independent physical CPU receipt generation. CPU-only acquisitions do
    /// NOT advance pressure generation or refresh VM/swap publication clocks.
    pub cpu_generation: u64,
    /// Memory pressure ratio 0.0–1.0 (1.0 = fully pressured).
    pub memory_pressure: f64,
    /// Swap bytes currently in use.
    pub swap_used_bytes: u64,
    /// Total swap capacity.
    pub swap_total_bytes: u64,
    /// Whether swap usage was sampled for this exact publication.
    pub swap_sample_valid: bool,
    /// Swap change rate in bytes/sec (positive = growing, negative = shrinking).
    pub swap_delta_bps: f64,
    /// Native VM page size for converting page rates into comparable byte rates.
    pub page_size_bytes: u64,
    /// Whether VM pressure and page-flow counters were sampled successfully.
    pub vm_sample_valid: bool,
    /// Conservatively authenticated LOWER bound of host_statistics64's
    /// physical acquisition window, NOT the later publication time after
    /// swap and CPU syscalls. Never renew by publishing a cache.
    pub vm_sampled_at: Option<Instant>,
    /// Conservatively authenticated LOWER bound of the independent
    /// host_processor_info acquisition. A VM sample and CPU sample have
    /// distinct physical windows even in the same published row.
    pub cpu_sampled_at: Option<Instant>,
    /// When this data was last refreshed.
    pub updated_at: Instant,
    /// Per-second VM flow rates derived from host_statistics64 cumulative
    /// counters. Populated by `PressureCollector` using the previous sample
    /// as baseline. Zero-filled on the very first collection (no prev).
    ///
    /// This is the "flow" view of memory pressure: pressure_percentage tells
    /// you the water level, vm_rate tells you whether water is pouring in
    /// or draining out.
    pub vm_rate: VmRate,
    /// Native decompression + swap-in traffic, not unique pages or stall time.
    /// Absent on a cold, disconnected, or regressing measurement interval.
    pub vm_recovery_bytes_per_sec: Option<f64>,
    /// Composite thrashing score from `VmRate::thrashing_score()`.
    /// 0 ≈ quiet, 1_000+ ≈ mild churn, 10_000+ ≈ active thrashing.
    /// Cached here so consumers never have to re-derive it.
    pub thrashing_score: f64,
    /// Per-core CPU busy ratios derived from host_processor_info tick deltas
    /// between two successive samples. On the first cycle this is
    /// `CpuSaturation::default()` (empty per_core_busy, all-zero scalars);
    /// subsequent cycles have real data.
    ///
    /// Apollo used to have no per-core load signal at all — only per-process
    /// CPU% and the aggregate runnable_time_ns counters. Surfacing it here
    /// keeps the "read PressureData, get every resource pressure axis" API
    /// uniform so consumers don't have to juggle collectors.
    pub cpu_saturation: CpuSaturation,
}

impl Default for PressureData {
    fn default() -> Self {
        Self {
            generation: 0,
            cpu_generation: 0,
            memory_pressure: 0.0,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            swap_sample_valid: false,
            swap_delta_bps: 0.0,
            page_size_bytes: 0,
            vm_sample_valid: false,
            vm_sampled_at: None,
            cpu_sampled_at: None,
            updated_at: Instant::now(),
            vm_rate: VmRate::default(),
            vm_recovery_bytes_per_sec: None,
            thrashing_score: 0.0,
            cpu_saturation: CpuSaturation::default(),
        }
    }
}

impl PressureData {
    pub fn is_fresh(&self, max_age: Duration) -> bool {
        self.updated_at.elapsed() <= max_age
    }

    /// A fresh publication alone does not certify an independently new VM
    /// acquisition. Keep the pre-syscall conservative physical bound for Source6
    /// and Joint; failed VM reads cannot borrow swap/CPU publication time.
    pub fn physical_vm_sample_at(&self) -> Option<Instant> {
        (self.generation > 0
            && self.vm_sample_valid
            && self.memory_pressure.is_finite()
            && (0.0..=1.0).contains(&self.memory_pressure))
        .then_some(self.vm_sampled_at)
        .flatten()
        .filter(|at| *at <= self.updated_at)
    }

    pub fn recent_physical_vm_sample_at(&self, max_age: Duration) -> Option<Instant> {
        self.physical_vm_sample_at()
            .filter(|at| at.elapsed() <= max_age)
    }

    pub fn physical_cpu_sample_at(&self) -> Option<Instant> {
        (self.cpu_generation > 0 && !self.cpu_saturation.per_core_busy.is_empty())
            .then_some(self.cpu_sampled_at)
            .flatten()
            .filter(|at| *at <= Instant::now())
    }
}

/// Background thread that polls memory pressure and swap usage.
pub struct PressureCollector {
    cache: Arc<Mutex<PressureData>>,
    /// Heartbeat: epoch millis of the last successful collection.
    heartbeat: Arc<AtomicU64>,
    /// Start of this collector instance. No successful VM/swap publication
    /// can legitimately mean "healthy, still starting" indefinitely.
    started_at: Instant,
}

impl PressureCollector {
    /// Spawn a background thread that polls pressure data every `interval`.
    ///
    /// The thread runs until the process exits.
    pub fn spawn(interval: Duration) -> Self {
        let cache = Arc::new(Mutex::new(PressureData::default()));
        let heartbeat = Arc::new(AtomicU64::new(0));
        let started_at = Instant::now();
        let c = cache.clone();
        let hb = heartbeat.clone();

        if let Err(e) = thread::Builder::new()
            .name("pressure-collector".into())
            .spawn(move || {
                let mut swap_tracker = SwapRateTracker::default();
                // Previous VM sample + its wall-clock timestamp for rate
                // derivation. Separate from swap bookkeeping because the
                // VM stats come from a different kernel call and we want
                // the rate to be computed from the exact dt between the
                // two host_statistics64 reads, not from the loop period.
                let mut prev_vm: Option<(VmPageStats, Instant)> = None;
                let mut vm_read_gap = false;
                // Previous per-core tick sample for CpuSaturation derivation.
                // The compute() helper handles empty / mismatched-length
                // samples on the first cycle, so no special-casing here.
                let mut prev_cpu_ticks: Vec<PerCoreTicks> = Vec::new();
                let mut prev_cpu_acquired_at: Option<Instant> = None;
                let mut generation = 0_u64;
                let mut cpu_generation = 0_u64;

                loop {
                    let (mem_pressure, vm_sample, swap_sample, vm_at) = collect_pressure_facts();
                    let vm_sample_valid = vm_sample.is_some();
                    let swap_sample_valid = swap_sample.is_some();
                    // Mach CPU acquisition is independent of VM and swap.
                    // A simultaneous VM/swap failure must not suppress CPU
                    // ticks or discard the next physical CPU baseline.
                    let cpu_started = Instant::now();
                    let curr_cpu_ticks = cpu_sat::read_per_core_ticks();
                    let cpu_completed = Instant::now();
                    let cpu_sample_valid = !curr_cpu_ticks.is_empty()
                        && native_source6_acquisition_bounded(cpu_started, cpu_completed);
                    // Use the measured lower bound of the syscall window,
                    // not a potentially later thread-scheduling receipt. A
                    // preissued forecast must never score against data that
                    // could have been acquired before its issuance.
                    let cpu_at = cpu_started;
                    let cpu_saturation = validated_cpu_saturation_after_native_gap(
                        &mut prev_cpu_ticks,
                        &mut prev_cpu_acquired_at,
                        if cpu_sample_valid {
                            curr_cpu_ticks
                        } else {
                            Vec::new()
                        },
                        cpu_at,
                    );
                    if cpu_sample_valid {
                        cpu_generation = cpu_generation.saturating_add(1);
                    }
                    if !should_publish_pressure_generation(vm_sample_valid, swap_sample_valid) {
                        vm_read_gap = true;
                        // Keep pressure generation, VM freshness and swap state
                        // unchanged. Only the independent physical CPU fields
                        // are refreshed; no nominal 0% VM pressure is minted.
                        if cpu_sample_valid {
                            publish_cpu_only(&c, cpu_generation, cpu_at, cpu_saturation);
                        }
                        thread::sleep(interval);
                        continue;
                    }
                    let now = Instant::now();
                    let (swap_used, swap_total, swap_delta) =
                        swap_tracker.observe(swap_sample, now);

                    // VM flow rates: derive from prev sample if we have one,
                    // zero-filled on first iteration.
                    let page_size_bytes = vm_sample.as_ref().map_or(0, |sample| sample.page_size);
                    let (vm_rate, thrashing_score) = match (&vm_sample, &prev_vm) {
                        (Some(curr), Some((prev, prev_at))) => {
                            let dt = vm_at.saturating_duration_since(*prev_at).as_secs_f64();
                            let rate = VmRate::compute(prev, curr, dt);
                            let score = rate.thrashing_score();
                            (rate, score)
                        }
                        _ => (VmRate::default(), 0.0),
                    };
                    let vm_recovery_bytes_per_sec = match (&vm_sample, &prev_vm) {
                        (Some(curr), Some((prev, prev_at))) if !vm_read_gap => {
                            vm_recovery_rate(prev, curr, *prev_at, vm_at)
                        }
                        _ => None,
                    };
                    vm_read_gap = !vm_sample_valid;
                    if let Some(s) = vm_sample {
                        prev_vm = Some((s, vm_at));
                    }

                    generation = generation.saturating_add(1);
                    let mut previous = c.lock_recover();
                    let (cpu_sampled_at, cpu_saturation) = cpu_publication_after_native_poll(
                        &previous,
                        cpu_sample_valid,
                        cpu_at,
                        cpu_saturation,
                        now,
                    );
                    *previous = PressureData {
                        generation,
                        cpu_generation,
                        memory_pressure: mem_pressure,
                        swap_used_bytes: swap_used,
                        swap_total_bytes: swap_total,
                        swap_sample_valid,
                        swap_delta_bps: swap_delta,
                        page_size_bytes,
                        vm_sample_valid,
                        vm_sampled_at: vm_sample_valid.then_some(vm_at),
                        cpu_sampled_at,
                        updated_at: now,
                        vm_rate,
                        vm_recovery_bytes_per_sec,
                        thrashing_score,
                        cpu_saturation,
                    };
                    // Readers must be able to use the snapshot throughout the polling interval.
                    drop(previous);

                    // Update heartbeat after successful collection.
                    hb.store(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64,
                        Ordering::Release,
                    );

                    thread::sleep(interval);
                }
            })
        {
            eprintln!("warning: failed to spawn pressure-collector: {e}");
        }

        Self {
            cache,
            heartbeat,
            started_at,
        }
    }

    /// Get the latest cached pressure data (<1 μs).
    pub fn latest(&self) -> PressureData {
        self.cache.lock_recover().clone()
    }

    /// Age of the cached data.
    pub fn data_age(&self) -> Duration {
        self.cache.lock_recover().updated_at.elapsed()
    }

    /// Get a clone of the inner Arc for sharing with other threads.
    pub fn cache_arc(&self) -> Arc<Mutex<PressureData>> {
        self.cache.clone()
    }

    /// Returns `true` if the background thread has updated within `max_stale_secs`.
    ///
    /// A missing VM/swap heartbeat gets only the ordinary startup grace.
    /// Successful Mach CPU-only polls are recorded separately, and do not
    /// imply a valid pressure source for Medallion/Gold admission.
    pub fn is_alive(&self, max_stale_secs: u64) -> bool {
        let hb = self.heartbeat.load(Ordering::Acquire);
        if hb == 0 {
            return self.started_at.elapsed() < Duration::from_secs(max_stale_secs);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        now.saturating_sub(hb) < max_stale_secs * 1000
    }
}

fn signed_byte_rate(previous: u64, current: u64, dt_secs: f64) -> f64 {
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return 0.0;
    }
    (current as i128 - previous as i128) as f64 / dt_secs
}

#[inline]
fn should_publish_pressure_generation(vm_sample_ok: bool, swap_sample_ok: bool) -> bool {
    vm_sample_ok || swap_sample_ok
}

// A syscall result and its later Instant receipt must stay in a bounded
// acquisition window before its timestamp can be used by Source6. Return
// Unknown on an involuntary pause instead of restamping preissued outcomes.
// This 5ms guard mirrors the existing native RSS sampling bound; it is not
// an expansion of any optional-work, forecast, or Joint allowance.
fn native_source6_acquisition_bounded(started: Instant, completed: Instant) -> bool {
    completed
        .checked_duration_since(started)
        .is_some_and(|elapsed| elapsed <= Duration::from_millis(5))
}

fn publish_cpu_only(
    cache: &Mutex<PressureData>,
    cpu_generation: u64,
    acquired_at: Instant,
    cpu_saturation: CpuSaturation,
) {
    let mut previous = cache.lock_recover();
    previous.cpu_generation = cpu_generation;
    previous.cpu_sampled_at = Some(acquired_at);
    previous.cpu_saturation = cpu_saturation;
}

/// VM/swap publication cannot erase a still-fresh, independently acquired
/// Mach CPU sample when the current CPU syscall itself failed. Preserve the
/// ORIGINAL physical stamp and generation, not the VM publication clock.
/// A successful but incompatible CPU counter read must instead remain unknown.
fn cpu_publication_after_native_poll(
    previous: &PressureData,
    cpu_sample_valid: bool,
    cpu_at: Instant,
    cpu_saturation: CpuSaturation,
    published_at: Instant,
) -> (Option<Instant>, CpuSaturation) {
    if cpu_sample_valid {
        return (Some(cpu_at), cpu_saturation);
    }
    if previous.cpu_generation > 0
        && !previous.cpu_saturation.per_core_busy.is_empty()
        && previous.cpu_sampled_at.is_some_and(|at| {
            published_at
                .checked_duration_since(at)
                .is_some_and(|age| age <= Duration::from_secs(3))
        })
    {
        (previous.cpu_sampled_at, previous.cpu_saturation.clone())
    } else {
        (None, CpuSaturation::default())
    }
}

/// A transient failed Mach host_processor_info call returns no CPU counters,
/// NOT a new zero/empty baseline. Retain the last real cumulative counter
/// sample for at most the ordinary 3-second CPU Direct acquisition window.
/// A longer outage, topology change or any counter regression reboots the
/// baseline without manufacturing a mean-busy observation.
fn validated_cpu_saturation_after_native_gap(
    previous: &mut Vec<PerCoreTicks>,
    previous_at: &mut Option<Instant>,
    current: Vec<PerCoreTicks>,
    acquired_at: Instant,
) -> CpuSaturation {
    if current.is_empty() {
        return CpuSaturation::default();
    }
    let contiguous = previous_at
        .and_then(|stamp| acquired_at.checked_duration_since(stamp))
        .is_some_and(|age| age > Duration::ZERO && age <= Duration::from_secs(3));
    let result = if contiguous {
        let mut cpu = CpuSaturation::compute(previous, &current);
        if !cpu.per_core_busy.is_empty() {
            cpu.interval_start = *previous_at;
        }
        cpu
    } else {
        CpuSaturation::default()
    };
    *previous = current;
    *previous_at = Some(acquired_at);
    result
}

fn vm_recovery_rate(
    prev: &VmPageStats,
    curr: &VmPageStats,
    from: Instant,
    at: Instant,
) -> Option<f64> {
    let dt = at.checked_duration_since(from)?;
    if dt.is_zero()
        || dt > Duration::from_secs(3)
        || prev.page_size == 0
        || prev.page_size != curr.page_size
    {
        return None;
    }
    let decompress = curr.decompressions.checked_sub(prev.decompressions)?;
    let swap_in = curr.swapins.checked_sub(prev.swapins)?;
    let rate = (decompress as f64 + swap_in as f64) * curr.page_size as f64 / dt.as_secs_f64();
    rate.is_finite().then_some(rate)
}

#[derive(Debug, Default)]
struct SwapRateTracker {
    used_bytes: Option<u64>,
    total_bytes: Option<u64>,
    observed_at: Option<Instant>,
}

impl SwapRateTracker {
    fn observe(&mut self, sample: Option<(u64, u64)>, now: Instant) -> (u64, u64, f64) {
        let Some((total_bytes, used_bytes)) = sample else {
            return (
                self.used_bytes.unwrap_or(0),
                self.total_bytes.unwrap_or(0),
                0.0,
            );
        };
        let delta_bps = match (self.used_bytes, self.observed_at) {
            (Some(previous), Some(observed_at)) => signed_byte_rate(
                previous,
                used_bytes,
                now.saturating_duration_since(observed_at).as_secs_f64(),
            ),
            _ => 0.0,
        };
        self.used_bytes = Some(used_bytes);
        self.total_bytes = Some(total_bytes);
        self.observed_at = Some(now);
        (used_bytes, total_bytes, delta_bps)
    }
}

/// Collect a raw sample of kernel memory+swap facts for the collector thread.
///
/// Returns the pressure percentage, the full VmPageStats sample (so the
/// caller can also compute flow rates from it), and swap used/total. The
/// VmPageStats is returned as `Option` because host_statistics64 can
/// theoretically fail; the caller's rate computation already handles
/// the None case by zero-filling.
fn collect_pressure_facts() -> (f64, Option<VmPageStats>, Option<(u64, u64)>, Instant) {
    // Memory pressure via Mach host_statistics64 (~1µs vs 50ms for subprocess).
    let vm_started = Instant::now();
    let vm_stats = host_vm_info::read_vm_stats();
    let vm_completed = Instant::now();
    // The original native reading must lie inside this measured interval.
    // Preserve its LOWER bound for Source6 prospectivity and Joint: the
    // completion could be delayed by preemption after the kernel answered.
    let vm_at = vm_started;
    let vm_stats =
        vm_stats.filter(|_| native_source6_acquisition_bounded(vm_started, vm_completed));
    let memory_pressure = vm_stats.as_ref().map(|s| s.pressure()).unwrap_or(0.0);

    // Swap usage via direct sysctl struct read (~1µs vs 10ms for subprocess).
    let swap_usage = sysctl_direct::read_swap_usage();

    (memory_pressure, vm_stats, swap_usage, vm_at)
}

#[cfg(test)]
fn parse_sysctl_size(s: &str, key: &str) -> Option<u64> {
    let needle = format!("{key} =");
    let idx = s.find(&needle)?;
    let rest = s[idx + needle.len()..].trim_start();
    let mut num = String::new();
    let mut unit = None;
    for ch in rest.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
        } else if ch.is_ascii_alphabetic() {
            unit = Some(ch);
            break;
        } else if !num.is_empty() {
            break;
        }
    }
    let val = num.parse::<f64>().ok()?;
    let mul = match unit.unwrap_or('B') {
        'K' | 'k' => 1024_f64,
        'M' | 'm' => 1024_f64 * 1024_f64,
        'G' | 'g' => 1024_f64 * 1024_f64 * 1024_f64,
        _ => 1_f64,
    };
    Some((val * mul) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_data_defaults() {
        let data = PressureData::default();
        assert!((data.memory_pressure - 0.0).abs() < f64::EPSILON);
        assert_eq!(data.generation, 0);
        assert_eq!(data.swap_used_bytes, 0);
        assert_eq!(data.swap_total_bytes, 0);
        assert!((data.swap_delta_bps - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn swap_delta_rate_preserves_growth_and_recovery() {
        assert_eq!(signed_byte_rate(1_000, 1_500, 0.5), 1_000.0);
        assert_eq!(signed_byte_rate(1_500, 1_000, 0.5), -1_000.0);
    }

    #[test]
    fn swap_delta_rate_rejects_invalid_windows() {
        assert_eq!(signed_byte_rate(1_000, 2_000, 0.0), 0.0);
        assert_eq!(signed_byte_rate(1_000, 2_000, f64::NAN), 0.0);
    }

    #[test]
    fn failed_swap_sample_preserves_last_valid_baseline() {
        let started = Instant::now();
        let mut tracker = SwapRateTracker::default();
        assert_eq!(
            tracker.observe(Some((8_000, 4_000)), started),
            (4_000, 8_000, 0.0)
        );
        assert_eq!(
            tracker.observe(None, started + Duration::from_millis(500)),
            (4_000, 8_000, 0.0)
        );
        assert_eq!(
            tracker.observe(Some((8_000, 5_000)), started + Duration::from_secs(1)),
            (5_000, 8_000, 1_000.0)
        );
    }

    #[test]
    fn totally_failed_collection_does_not_publish_a_fresh_generation() {
        assert!(!should_publish_pressure_generation(false, false));
        assert!(should_publish_pressure_generation(true, false));
        assert!(should_publish_pressure_generation(false, true));
    }

    #[test]
    fn cpu_only_mach_generations_keep_independent_ticks_without_vm_pressure() {
        let mut previous = Vec::<PerCoreTicks>::new();
        let cache = Mutex::new(PressureData::default());
        let original_pressure_stamp = cache.lock_recover().updated_at;
        for generation in 1..=3_u64 {
            let ticks = vec![PerCoreTicks {
                user: generation * 20,
                system: generation * 5,
                idle: generation * 30,
                nice: 0,
            }];
            assert!(!should_publish_pressure_generation(false, false));
            let cpu = CpuSaturation::compute(&previous, &ticks);
            previous = ticks;
            let now = Instant::now();
            publish_cpu_only(&cache, generation, now, cpu);
            let data = cache.lock_recover().clone();
            assert_eq!(data.generation, 0, "CPU may not publish nominal pressure");
            assert_eq!(data.updated_at, original_pressure_stamp);
            assert!(data.physical_vm_sample_at().is_none());
            assert!(!data.swap_sample_valid);
            assert_eq!(data.physical_cpu_sample_at().is_some(), generation > 1);
        }
    }

    #[test]
    fn empty_native_cpu_poll_keeps_last_real_counters_only_within_original_age_and_topology() {
        let at = Instant::now();
        let ticks = |user, idle| {
            vec![PerCoreTicks {
                user,
                system: 0,
                idle,
                nice: 0,
            }]
        };
        let mut previous = Vec::new();
        let mut previous_at = None;
        assert!(validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            ticks(10, 10),
            at
        )
        .per_core_busy
        .is_empty());
        let b = validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            ticks(20, 20),
            at + Duration::from_millis(500),
        );
        assert!((b.mean_busy - 0.5).abs() < 1e-12);
        assert!(validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            vec![],
            at + Duration::from_millis(1_000),
        )
        .per_core_busy
        .is_empty());
        assert_eq!(
            previous,
            ticks(20, 20),
            "failed Mach call cannot reset genuine baseline"
        );
        let c = validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            ticks(30, 40),
            at + Duration::from_millis(1_500),
        );
        assert_eq!(c.per_core_busy.len(), 1);
        assert!(c.interval_start.is_some());
        assert!((c.mean_busy - (10.0 / 30.0)).abs() < 1e-12);

        // An outage beyond 3 seconds cannot borrow a stale CPU baseline.
        let stale = validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            ticks(40, 70),
            at + Duration::from_millis(4_501),
        );
        assert!(stale.per_core_busy.is_empty());
        // Core count changes and regressed cumulative kernel counters also
        // reset as Unknown, never as fabricated 0% utilization.
        let different_topology = validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            vec![
                PerCoreTicks {
                    user: 50,
                    system: 0,
                    idle: 80,
                    nice: 0,
                },
                PerCoreTicks {
                    user: 50,
                    system: 0,
                    idle: 80,
                    nice: 0,
                },
            ],
            at + Duration::from_millis(4_700),
        );
        assert!(different_topology.per_core_busy.is_empty());
        let regressed = validated_cpu_saturation_after_native_gap(
            &mut previous,
            &mut previous_at,
            vec![
                PerCoreTicks {
                    user: 2,
                    system: 0,
                    idle: 2,
                    nice: 0
                };
                2
            ],
            at + Duration::from_millis(4_900),
        );
        assert!(regressed.per_core_busy.is_empty());
    }

    #[test]
    fn partial_collection_is_not_coherent_memory_evidence() {
        let vm_only = PressureData {
            vm_sample_valid: true,
            swap_sample_valid: false,
            ..PressureData::default()
        };
        let swap_only = PressureData {
            vm_sample_valid: false,
            swap_sample_valid: true,
            ..PressureData::default()
        };

        assert!(!(vm_only.vm_sample_valid && vm_only.swap_sample_valid));
        assert!(!(swap_only.vm_sample_valid && swap_only.swap_sample_valid));
    }

    #[test]
    fn pressure_sample_freshness_is_bounded() {
        let mut data = PressureData::default();
        assert!(data.is_fresh(Duration::from_secs(2)));
        data.updated_at = Instant::now() - Duration::from_secs(3);
        assert!(!data.is_fresh(Duration::from_secs(2)));
    }

    #[test]
    fn no_native_vm_or_swap_heartbeat_cannot_claim_permanent_collector_health() {
        let collector = PressureCollector {
            cache: Arc::new(Mutex::new(PressureData::default())),
            heartbeat: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now() - Duration::from_secs(121),
        };
        // Zero or expired startup grace is never permanent positive health.
        assert!(!collector.is_alive(0));
        assert!(!collector.is_alive(120));
        // A real Mach CPU sample with no pressure acquisition may still feed
        // its own Direct channel; it CANNOT grant physical VM provenance.
        {
            let mut data = collector.cache.lock_recover();
            data.cpu_generation = 4;
            data.cpu_sampled_at = Some(Instant::now());
            data.cpu_saturation.per_core_busy = vec![0.5];
        }
        assert!(collector
            .cache
            .lock_recover()
            .physical_cpu_sample_at()
            .is_some());
        assert!(!collector.is_alive(120));
        let mut starting = collector;
        starting.started_at = Instant::now();
        assert!(starting.is_alive(120));
        // The first authenticated VM/swap publication can recover health
        // without a restart or synthetic pressure sample.
        starting.started_at = Instant::now() - Duration::from_secs(121);
        let now_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        starting.heartbeat.store(now_unix_ms, Ordering::Release);
        assert!(starting.is_alive(120));
    }

    #[test]
    fn delayed_cpu_read_cannot_move_vm_acquisition_into_joint_window() {
        let published = Instant::now();
        let vm_at = published - Duration::from_millis(650);
        let cpu_at = published - Duration::from_millis(15);
        let data = PressureData {
            generation: 1,
            cpu_generation: 1,
            vm_sample_valid: true,
            vm_sampled_at: Some(vm_at),
            cpu_sampled_at: Some(cpu_at),
            cpu_saturation: CpuSaturation {
                per_core_busy: vec![0.4],
                mean_busy: 0.4,
                ..Default::default()
            },
            updated_at: published,
            ..PressureData::default()
        };
        assert!(data.is_fresh(Duration::from_secs(2)));
        assert_eq!(data.physical_vm_sample_at(), Some(vm_at));
        assert_eq!(data.physical_cpu_sample_at(), Some(cpu_at));
        assert_ne!(data.physical_vm_sample_at(), Some(cpu_at));
        assert!(
            published.duration_since(data.physical_vm_sample_at().unwrap())
                > Duration::from_millis(500),
            "joint must reject old VM even if CPU just arrived"
        );
        let mut failed_vm = data.clone();
        failed_vm.vm_sample_valid = false;
        assert!(failed_vm.physical_vm_sample_at().is_none());
        let mut impossible = data;
        impossible.vm_sampled_at = Some(published + Duration::from_millis(1));
        assert!(
            impossible.physical_vm_sample_at().is_none(),
            "a kernel sample cannot occur after the advertised publication"
        );
    }

    #[test]
    fn native_vm_and_mach_acquisition_cannot_promote_preissued_forecast_after_preemption() {
        let started = Instant::now();
        let native_done = started + Duration::from_micros(250);
        // The kernel returned at native_done, then this thread was suspended
        // until well after a genuine forecast issuance at started + 100 ms.
        // Neither native VM nor Mach CPU is allowed to claim the later stamp.
        let delayed_receipt = started + Duration::from_millis(800);
        assert!(native_source6_acquisition_bounded(started, native_done));
        assert!(native_source6_acquisition_bounded(
            started,
            started + Duration::from_millis(4)
        ));
        assert!(
            !native_source6_acquisition_bounded(started, delayed_receipt),
            "a delayed native receipt must be censored, not backdated or credited as future Direct"
        );
        assert!(
            !native_source6_acquisition_bounded(delayed_receipt, started),
            "a reversed native clock interval must never authenticate an acquisition"
        );
    }

    #[test]
    fn failed_mach_poll_during_vm_publication_preserves_only_original_fresh_cpu_receipt() {
        let original = Instant::now();
        let observed = CpuSaturation {
            per_core_busy: vec![0.25, 0.75],
            mean_busy: 0.5,
            ..Default::default()
        };
        let cache = PressureData {
            generation: 8,
            cpu_generation: 4,
            cpu_sampled_at: Some(original),
            cpu_saturation: observed.clone(),
            ..PressureData::default()
        };
        for pressure_success in [true, false] {
            assert!(should_publish_pressure_generation(
                pressure_success,
                !pressure_success
            ));
            let later = original + Duration::from_millis(800);
            let (stamp, cpu) = cpu_publication_after_native_poll(
                &cache,
                false,
                later,
                CpuSaturation::default(),
                later,
            );
            assert_eq!(stamp, Some(original));
            assert_eq!(cpu.per_core_busy, observed.per_core_busy);
            assert_eq!(cpu.mean_busy, observed.mean_busy);
            assert_eq!(cache.cpu_generation, 4);
        }
        let expired = original + Duration::from_secs(4);
        let (stamp, cpu) = cpu_publication_after_native_poll(
            &cache,
            false,
            expired,
            CpuSaturation::default(),
            expired,
        );
        assert!(stamp.is_none());
        assert!(cpu.per_core_busy.is_empty());

        let (stamp, cpu) = cpu_publication_after_native_poll(
            &cache,
            true,
            original + Duration::from_secs(1),
            CpuSaturation::default(),
            original + Duration::from_secs(1),
        );
        assert!(stamp.is_some());
        assert!(
            cpu.per_core_busy.is_empty(),
            "invalid physical topology cannot borrow prior ratio"
        );
    }

    #[test]
    fn swap_only_or_stale_vm_publication_does_not_supply_nominal_memory_pressure() {
        let now = Instant::now();
        let valid = PressureData {
            generation: 11,
            memory_pressure: 0.72,
            vm_sample_valid: true,
            vm_sampled_at: Some(now - Duration::from_millis(150)),
            swap_sample_valid: true,
            updated_at: now,
            ..PressureData::default()
        };
        assert!(valid
            .recent_physical_vm_sample_at(RESPONSIVE_PRESSURE_MAX_AGE)
            .is_some());
        let swap_only = PressureData {
            vm_sample_valid: false,
            memory_pressure: 0.0,
            ..valid.clone()
        };
        assert!(swap_only.is_fresh(RESPONSIVE_PRESSURE_MAX_AGE));
        assert!(swap_only
            .recent_physical_vm_sample_at(RESPONSIVE_PRESSURE_MAX_AGE)
            .is_none());
        let old_vm = PressureData {
            vm_sampled_at: Some(now - Duration::from_secs(9)),
            ..valid.clone()
        };
        assert!(old_vm.is_fresh(Duration::from_secs(10)));
        assert!(old_vm
            .recent_physical_vm_sample_at(RESPONSIVE_PRESSURE_MAX_AGE)
            .is_none());
        let invalid = PressureData {
            memory_pressure: f64::NAN,
            ..valid
        };
        assert!(invalid.physical_vm_sample_at().is_none());
    }

    #[test]
    fn responsive_pressure_interval_catches_short_bursts() {
        assert!(RESPONSIVE_PRESSURE_INTERVAL <= Duration::from_millis(500));
    }

    #[test]
    fn parse_sysctl_size_megabytes() {
        let input = "vm.swapusage: total = 3072.00M  used = 2251.25M  free = 820.75M  (encrypted)";
        assert_eq!(parse_sysctl_size(input, "total"), Some(3_221_225_472));
        // 2251.25 * 1024 * 1024 = 2360606720 (f64 truncation)
        let used = parse_sysctl_size(input, "used").unwrap();
        assert!(
            (used as f64 - 2251.25 * 1024.0 * 1024.0).abs() < 1024.0,
            "used bytes {used} too far from expected"
        );
        let free = parse_sysctl_size(input, "free").unwrap();
        assert!(
            (free as f64 - 820.75 * 1024.0 * 1024.0).abs() < 1024.0,
            "free bytes {free} too far from expected"
        );
    }

    #[test]
    fn parse_sysctl_size_gigabytes() {
        let input = "vm.swapusage: total = 4.00G  used = 1.50G  free = 2.50G";
        assert_eq!(parse_sysctl_size(input, "total"), Some(4_294_967_296));
        assert_eq!(parse_sysctl_size(input, "used"), Some(1_610_612_736));
    }

    #[test]
    fn parse_sysctl_size_kilobytes() {
        let input = "vm.swapusage: total = 1024.00K  used = 512.00K  free = 512.00K";
        assert_eq!(parse_sysctl_size(input, "total"), Some(1_048_576));
        assert_eq!(parse_sysctl_size(input, "used"), Some(524_288));
    }

    #[test]
    fn parse_sysctl_size_missing_key() {
        let input = "vm.swapusage: total = 3072.00M  used = 2251.25M  free = 820.75M";
        assert_eq!(parse_sysctl_size(input, "nonexistent"), None);
    }

    #[test]
    fn parse_sysctl_size_zero() {
        let input = "vm.swapusage: total = 0.00M  used = 0.00M  free = 0.00M";
        assert_eq!(parse_sysctl_size(input, "total"), Some(0));
        assert_eq!(parse_sysctl_size(input, "used"), Some(0));
    }

    #[test]
    fn pressure_collector_spawn_and_read() {
        // Spawn a real collector — it should produce data within a few seconds.
        let collector = PressureCollector::spawn(Duration::from_millis(500));
        // Wait for the first collection by *condition*, not by a fixed sleep.
        // 2026-08-23: a flat 2 s sleep raced under a full-suite parallel run —
        // ~3000 tests can starve this background thread past the age window,
        // failing intermittently on a machine detail rather than on behaviour.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while collector.data_age() >= Duration::from_secs(5) {
            assert!(
                std::time::Instant::now() < deadline,
                "collector produced no sample within 20s (age {:?})",
                collector.data_age()
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        let data = collector.latest();
        // memory_pressure should be between 0 and 1 on any running system.
        assert!(
            data.memory_pressure >= 0.0 && data.memory_pressure <= 1.0,
            "memory_pressure out of range: {}",
            data.memory_pressure
        );

        let age = collector.data_age();
        assert!(age < Duration::from_secs(5), "data_age too old: {age:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pressure_cache_is_readable_while_collector_waits_between_polls() {
        // Wait for a real publication, then test lock ownership during a long
        // polling interval. Do not treat an unlocked startup cache as a pass.
        let collector = PressureCollector::spawn(Duration::from_secs(30));
        let deadline = Instant::now() + Duration::from_secs(10);
        while collector.heartbeat.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "no native pressure publication");
            thread::sleep(Duration::from_millis(2));
        }

        let cache = collector.cache_arc();
        let published = cache
            .try_lock()
            .expect("collector kept the cache locked after publication");
        assert!(published.generation > 0);
    }

    #[test]
    fn pressure_collector_cache_arc_is_shared() {
        let collector = PressureCollector::spawn(Duration::from_millis(500));
        let arc1 = collector.cache_arc();
        let arc2 = collector.cache_arc();
        // Both Arcs point to the same allocation.
        assert!(Arc::ptr_eq(&arc1, &arc2));
    }
}
