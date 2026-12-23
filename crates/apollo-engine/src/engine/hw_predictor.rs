//! Hardware probes: query the host ABI, then time bounded work on a worker.
//! These are local performance proxies, not counters of total bus utilization.
use super::sysctl_direct::read_u64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

// ═══════════════════════════════════════════════════════════════════════════════
// Buffer estático compartido — allocated once, no presión de heap por ciclo.
// Fixed working set for the streaming read probe, not a guarantee of DRAM residency.
// ═══════════════════════════════════════════════════════════════════════════════
const PROBE_BUF_BYTES: usize = 32 * 1024 * 1024;
static PROBE_BUF: OnceLock<Vec<u8>> = OnceLock::new();

fn probe_buf() -> &'static [u8] {
    PROBE_BUF.get_or_init(|| {
        // Valores no-cero: previene zero-page optimization del OS (páginas zero no van a DRAM).
        vec![0xABu8; PROBE_BUF_BYTES]
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
// Legacy capability bits exposed by this module, not raw commpage offsets.
#[allow(dead_code)]
pub mod cpu_caps {
    pub const FP: u64 = 1 << 0; // Floating point
    pub const VMX: u64 = 1 << 1; // VMX / AltiVec (x86, no aplica en ARM)
    pub const CACHE32: u64 = 1 << 2; // cache line 32 bytes
    pub const CACHE64: u64 = 1 << 3;
    pub const CACHE128: u64 = 1 << 4; // cache line 128 bytes
    pub const NEON: u64 = 1 << 12; // NEON/AdvSIMD
    pub const SHA2: u64 = 1 << 17; // SHA-2 hardware
    pub const AES: u64 = 1 << 18; // AES hardware
    pub const CRC32: u64 = 1 << 19; // CRC32 hardware
}

/// Compatibility name. The public sysctls have stable types across XNU layouts.
#[derive(Debug, Clone, Default)]
pub struct CommPageSnapshot {
    pub active_cpus: u8,
    pub physical_cpus: u8,
    pub logical_cpus: u8,
    pub memory_bytes: u64,
    pub cpu_caps: u64,
    pub valid: bool,
}

fn topology(active: u64, physical: u64, logical: u64, memory: u64) -> Option<CommPageSnapshot> {
    if active == 0 || physical == 0 || active > logical || physical > logical || memory == 0 {
        return None;
    }
    Some(CommPageSnapshot {
        active_cpus: active.try_into().ok()?,
        physical_cpus: physical.try_into().ok()?,
        logical_cpus: logical.try_into().ok()?,
        memory_bytes: memory,
        cpu_caps: 0,
        valid: true,
    })
}

pub fn read_commpage() -> CommPageSnapshot {
    let mut host = topology(
        read_u64("hw.activecpu").unwrap_or_default(),
        read_u64("hw.physicalcpu_max")
            .or_else(|| read_u64("hw.physicalcpu"))
            .unwrap_or_default(),
        read_u64("hw.logicalcpu_max")
            .or_else(|| read_u64("hw.logicalcpu"))
            .unwrap_or_default(),
        read_u64("hw.memsize").unwrap_or_default(),
    )
    .unwrap_or_default();
    if host.valid {
        host.cpu_caps = match dcache_line_bytes() {
            32 => cpu_caps::CACHE32,
            64 => cpu_caps::CACHE64,
            128 => cpu_caps::CACHE128,
            _ => 0,
        };
        if read_u64("hw.optional.neon") == Some(1) {
            host.cpu_caps |= cpu_caps::NEON;
        }
    }
    host
}
// ═══════════════════════════════════════════════════════════════════════════════
// NIVEL 3 — Registros EL0 (ampliados)
// ═══════════════════════════════════════════════════════════════════════════════

/// Read the ARM virtual counter. Monotonic, no privilege required. Its tick
/// period is defined by `CNTFRQ_EL0` and may be virtualized by the host.
#[inline(always)]
pub fn read_vct() -> u64 {
    let v: u64;
    unsafe {
        std::arch::asm!(
            "isb",              // serializa: evita reordenamiento especulativo
            "mrs {}, cntvct_el0",
            out(reg) v,
            options(nostack, preserves_flags)
        );
    }
    v
}

/// Timer frequency reported by the current hardware or virtualization layer.
#[inline(always)]
pub fn timer_freq() -> u64 {
    let f: u64;
    unsafe {
        std::arch::asm!(
            "mrs {}, cntfrq_el0",
            out(reg) f,
            options(nostack, nomem, preserves_flags)
        );
    }
    f
}

fn cache_stride(bytes: u64) -> Option<usize> {
    (bytes.is_power_of_two() && (16..=512).contains(&bytes)).then_some(bytes as usize)
}

/// A missing geometry must not permanently poison the shared chase buffer.
pub fn dcache_line_bytes() -> usize {
    static LINE: OnceLock<usize> = OnceLock::new();
    if let Some(line) = LINE.get() {
        return *line;
    }
    let Some(line) = read_u64("hw.cachelinesize").and_then(cache_stride) else {
        return 0;
    };
    *LINE.get_or_init(|| line)
}

/// Opaque TLS pointer. It does not identify the executing core.
#[inline(always)]
pub fn read_thread_ptr() -> u64 {
    let v: u64;
    unsafe {
        std::arch::asm!(
            "mrs {}, tpidr_el0",
            out(reg) v,
            options(nostack, nomem, preserves_flags)
        );
    }
    v
}

#[inline(always)]
pub fn ticks_to_us(ticks: u64, freq: u64) -> u64 {
    (u128::from(ticks) * 1_000_000 / u128::from(freq.max(1))).min(u128::from(u64::MAX)) as u64
}

/// Elapsed p95 of a cooperative OS yield, not a hardware hint or a thermal sensor.
pub fn measure_schedule_jitter(samples: u32) -> u64 {
    let mut deltas = [0u64; 64];
    let n = (samples as usize).clamp(1, deltas.len());
    for delta in &mut deltas[..n] {
        let start = Instant::now();
        std::thread::yield_now();
        *delta = start.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    }
    deltas[..n].sort_unstable();
    deltas[(95 * n).div_ceil(100) - 1]
}

/// Local arithmetic throughput, independent of core type.
pub fn measure_core_throughput() -> u64 {
    const ITERATIONS: u64 = 1_000_000;
    let freq = timer_freq();
    let t0 = read_vct();

    let mut acc: u64 = 1;
    for i in 0..ITERATIONS {
        unsafe {
            std::arch::asm!(
                "mul {acc}, {acc}, {i}",
                "add {acc}, {acc}, #1",
                acc = inout(reg) acc,
                i = in(reg) i | 1,
                options(nostack, nomem, preserves_flags)
            );
        }
    }

    let t1 = read_vct();
    std::hint::black_box(acc);
    let elapsed_us = ticks_to_us(t1.saturating_sub(t0), freq).max(1);
    ITERATIONS * 1_000_000 / elapsed_us / 1_000_000
}

/// Reuse the linked working set; measure a fixed number of dependent loads.
pub(crate) static CHASE_BUF: OnceLock<Box<[u32]>> = OnceLock::new();

const CACHE_LATENCY_BUF_SIZE: usize = 16 * 1024 * 1024;

pub fn measure_cache_latency() -> u64 {
    let stride = dcache_line_bytes();
    if stride == 0 {
        return 0;
    }
    const BUF_SIZE: usize = CACHE_LATENCY_BUF_SIZE;
    let steps = BUF_SIZE / stride;

    // Sprint patch (2026-06-05): one-time alloc + chase-link initialisation.
    // The chain layout is a function of `stride` and `BUF_SIZE` only — both
    // stable for the daemon lifetime — so re-initialising every call wastes
    // O(N) writes plus 16 MB of allocator churn per probe.
    let buf: &[u32] = CHASE_BUF.get_or_init(|| {
        let mut v = vec![0u32; BUF_SIZE / 4];
        for i in 0..steps {
            let next = (i + 1) % steps;
            v[i * stride / 4] = (next * stride / 4) as u32;
        }
        v.into_boxed_slice()
    });

    let freq = timer_freq();
    let t0 = read_vct();

    let mut idx: usize = 0;
    for _ in 0..262_144 {
        idx = buf[idx] as usize;
        std::hint::black_box(idx);
    }

    let t1 = read_vct();
    std::hint::black_box(idx);

    // µs totales del pointer-chase — medible con precisión real (miles de ticks)
    ticks_to_us(t1.saturating_sub(t0), freq)
}

/// No verified migration source. Never infer physical residency from TLS.
pub fn detect_core_migration() -> bool {
    false
}

/// Effective bandwidth of this worker's streaming read, not host bus demand.
pub fn measure_memory_bandwidth_gbs() -> f64 {
    let buf = probe_buf();
    let p = buf.as_ptr();
    let end = unsafe { p.add(buf.len()) };
    let freq = timer_freq();
    let t0 = read_vct();

    unsafe {
        std::arch::asm!(
            "1:",
            "ld1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{p}], #64",
            "cmp {p}, {end}",
            "b.lo 1b",
            p = inout(reg) p => _,
            end = in(reg) end,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            options(nostack, readonly),
        );
    }

    let t1 = read_vct();
    let elapsed_s = ticks_to_us(t1.saturating_sub(t0), freq) as f64 / 1_000_000.0;
    if elapsed_s > 0.0 {
        buf.len() as f64 / elapsed_s / 1e9
    } else {
        0.0
    }
}

/// Small working set; no assumption that all of it fits in L1 on every core.
pub fn measure_l1_latency_us() -> u64 {
    const L1_BUF: usize = 128 * 1024;
    let stride = dcache_line_bytes();
    if stride == 0 {
        return 0;
    }
    let steps = L1_BUF / stride;
    const COPRIME: usize = 127;
    let mut buf = vec![0u32; L1_BUF / 4];
    let mut idx = 0usize;
    for _ in 0..steps {
        let next = (idx + COPRIME) % steps;
        buf[idx * stride / 4] = (next * stride / 4) as u32;
        idx = next;
    }

    // Pre-warm: PRFM pldl1keep trae líneas de caché antes del benchmark.
    // Sin esto, la primera pasada mide latencia de L2→L1 fill, no L1 hit.
    let base = buf.as_ptr();
    for i in 0..steps {
        unsafe {
            std::arch::asm!(
                "prfm pldl1keep, [{addr}]",
                addr = in(reg) base.add(i * stride / 4),
                options(nostack, readonly, preserves_flags),
            );
        }
    }

    let freq = timer_freq();
    let t0 = read_vct();
    let mut cur = 0usize;
    for _ in 0..2048 {
        cur = buf[cur] as usize;
        std::hint::black_box(cur);
    }
    let t1 = read_vct();
    std::hint::black_box(cur);

    ticks_to_us(t1.saturating_sub(t0), freq)
}

/// Tasa de fallos de exclusión de cache line — contención multi-core a escala de ns.
///
/// ldaxr/stlxr: si un context-switch ocurre entre load-exclusive y store-exclusive,
/// el store falla (ARM64 limpia la reserva en cualquier excepción/interrupción).
/// A diferencia del jitter (yield, escala ms), esto mide frecuencia de interrupciones
/// a escala de nanosegundos — señal complementaria, no redundante.
///
/// Thresholds:
///   <0.1%  → Nominal
///   0.1-2% → Warning  (interrupciones frecuentes / DPC storm)
///   >2%    → Critical (contención severa, posible IRQ flood)
pub fn measure_cache_contention_rate(iterations: u64) -> f64 {
    let mut val: u64 = 0;
    let ptr = &mut val as *mut u64;
    let mut failures: u64 = 0;

    for _ in 0..iterations {
        let result: u64;
        let tmp: u64;
        unsafe {
            std::arch::asm!(
                "ldaxr {t}, [{p}]",
                "add   {t}, {t}, #1",
                "stlxr {r:w}, {t}, [{p}]",
                p = in(reg) ptr,
                t = out(reg) tmp,
                r = out(reg) result,
                options(nostack),
            );
        }
        let _ = tmp;
        failures += result; // stlxr: 0 = éxito, 1 = fallo
    }

    failures as f64 / iterations.max(1) as f64
}

// ═══════════════════════════════════════════════════════════════════════════════
// Snapshot compuesto
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HwPressure {
    Nominal,
    Warning,
    Critical,
}

// All four coordinates are oriented so that larger means faster. Compare with
// prior samples only. An adverse window may raise pressure, not redefine normal.
#[derive(Default)]
struct ProbeCalibration {
    scope: Option<(u64, u8)>,
    samples: [[f64; 4]; 32],
    len: usize,
    next: usize,
}

impl ProbeCalibration {
    fn observe(&mut self, epoch: u64, snap: &mut HwPressureSnapshot) {
        if !snap.valid_for_learning() {
            return;
        }
        let scope = Some((epoch, snap.physical_cpus));
        if self.scope != scope {
            *self = Self {
                scope,
                ..Self::default()
            };
        }
        let speeds = [
            snap.throughput_mips as f64,
            snap.bandwidth_gbs,
            1.0 / snap.cache_latency_us as f64,
            1.0 / snap.l1_latency_us as f64,
        ];
        let mut votes = [HwPressure::Nominal; 4];
        if self.len >= 8 {
            for (i, vote) in votes.iter_mut().enumerate() {
                let mut column = self.samples.map(|row| row[i]);
                let (_, reference, _) = column[..self.len]
                    .select_nth_unstable_by((self.len - 1) * 3 / 4, f64::total_cmp);
                let relative = speeds[i] / *reference;
                *vote = if relative < 0.45 {
                    HwPressure::Critical
                } else if relative < 0.7 {
                    HwPressure::Warning
                } else {
                    HwPressure::Nominal
                };
            }
        }
        snap.core_migration = votes[0];
        snap.bandwidth = votes[1];
        snap.memory = snap.memory.max(votes[2]);
        snap.l1_pressure = snap.l1_pressure.max(votes[3]);
        snap.overall = snap.overall.max(combine_pressure(&[
            snap.thermal,
            snap.core_migration,
            snap.memory,
            snap.cpu_drop,
            snap.scheduler,
            snap.bandwidth,
            snap.l1_pressure,
            snap.contention,
        ]));
        if snap.overall == HwPressure::Nominal
            && snap.cpu_drop == HwPressure::Nominal
            && snap.thermal == HwPressure::Nominal
            && snap.contention == HwPressure::Nominal
            && votes.iter().all(|&v| v == HwPressure::Nominal)
        {
            self.samples[self.next] = speeds;
            self.next = (self.next + 1) % self.samples.len();
            self.len = (self.len + 1).min(self.samples.len());
        }
    }
}

fn combine_pressure(signals: &[HwPressure]) -> HwPressure {
    match signals
        .iter()
        .filter(|&&v| v >= HwPressure::Warning)
        .count()
    {
        0 | 1 => HwPressure::Nominal,
        2 => HwPressure::Warning,
        _ => signals.iter().copied().max().unwrap_or(HwPressure::Nominal),
    }
}

/// Collect raw probes and absolute safety signals. The receiving worker
/// calibrates conditional signals only after checking cancellation and age.
pub fn sample_hw_pressure() -> HwPressureSnapshot {
    let sampled_at = Instant::now();
    let commpage = read_commpage();

    let jitter_us = measure_schedule_jitter(8);
    let throughput_mips = measure_core_throughput();
    let cache_latency_us = measure_cache_latency();
    let core_migrated = detect_core_migration();
    // Nuevas señales de bajo nivel
    let bandwidth_gbs = measure_memory_bandwidth_gbs();
    let l1_latency_us = measure_l1_latency_us();
    // 500 iter: 75% CPU reduction vs prior 2000, statistically equivalent
    // (failure ratio is binomial; 500 samples → CI ±2.2pp at 95% confidence,
    // ample for HwPressure tri-state classification). Probe profiled 6% of
    // sample_hw_pressure cost (samply 2026-06-03 post-bundle).
    let contention_rate = measure_cache_contention_rate(500);

    // Active and configured counts must both use logical CPU units.
    let cpu_drop_pressure = if commpage.valid {
        let ratio = commpage.active_cpus as f64 / commpage.logical_cpus as f64;
        if ratio < 0.5 {
            HwPressure::Critical
        } else if ratio < 0.75 {
            HwPressure::Warning
        } else {
            HwPressure::Nominal
        }
    } else {
        HwPressure::Nominal
    };

    // Keep the existing scheduling-delay guard; this isn't a temperature reading.
    let thermal = match jitter_us {
        0..=50 => HwPressure::Nominal,
        51..=2_000 => HwPressure::Warning,
        _ => HwPressure::Critical,
    };

    // Local throughput and bandwidth require a history. Keep the latency
    // ceilings for the same number of dependent accesses during warmup.
    let core_migration_pressure = HwPressure::Nominal;
    let memory = match cache_latency_us {
        0..=7_000 => HwPressure::Nominal,
        7_001..=24_000 => HwPressure::Warning,
        _ => HwPressure::Critical,
    };

    let scheduler = HwPressure::Nominal;
    let bandwidth = HwPressure::Nominal;
    let l1_pressure = match l1_latency_us {
        0..=7 => HwPressure::Nominal,
        8..=25 => HwPressure::Warning,
        _ => HwPressure::Critical,
    };

    // Contención de cache line por interrupciones/context-switches
    let contention = if contention_rate > 0.02 {
        HwPressure::Critical
    } else if contention_rate > 0.001 {
        HwPressure::Warning
    } else {
        HwPressure::Nominal
    };

    let overall = combine_pressure(&[thermal, memory, cpu_drop_pressure, l1_pressure, contention]);
    HwPressureSnapshot {
        overall,
        thermal,
        core_migration: core_migration_pressure,
        memory,
        cpu_drop: cpu_drop_pressure,
        bandwidth,
        l1_pressure,
        contention,
        scheduler,
        jitter_us,
        throughput_mips,
        cache_latency_us,
        bandwidth_gbs,
        l1_latency_us,
        contention_rate,
        active_cpus: commpage.active_cpus,
        physical_cpus: commpage.physical_cpus,
        core_migrated,
        commpage_valid: commpage.valid,
        sampled_at,
    }
}
/// Runs the destructive cache/bandwidth probes away from the daemon control
/// loop. A capacity-one request channel provides backpressure: if a probe ever
/// takes longer than its cadence, Apollo skips duplicate work instead of
/// building a queue of stale hardware samples.
pub struct HwPredictorWorker {
    calibration: ProbeCalibration,
    request_tx: SyncSender<u64>,
    result_rx: Receiver<Option<HwPressureSnapshot>>,
    request_epoch: Option<u64>,
    cancelled: Arc<AtomicBool>,
}

impl HwPredictorWorker {
    pub fn spawn() -> Self {
        Self::spawn_with(|_| Some(sample_hw_pressure()))
    }

    pub fn spawn_for_power(sleep: super::sleep_notifier::SleepNotifier) -> Self {
        Self::spawn_with(move |epoch| sleep.is_awake_epoch(epoch).then(sample_hw_pressure))
    }

    fn spawn_with<F>(sample: F) -> Self
    where
        F: Fn(u64) -> Option<HwPressureSnapshot> + Send + 'static,
    {
        let (request_tx, request_rx) = mpsc::sync_channel::<u64>(1);
        let (result_tx, result_rx) = mpsc::channel::<Option<HwPressureSnapshot>>();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        std::thread::Builder::new()
            .name("apollo-hw-probe".to_string())
            .spawn(move || {
                while let Ok(epoch) = request_rx.recv() {
                    let result = if worker_cancelled.load(Ordering::Acquire) {
                        None
                    } else {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sample(epoch)))
                            .ok()
                            .flatten()
                    };
                    if result_tx.send(result).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn hardware predictor worker");

        Self {
            calibration: ProbeCalibration::default(),
            request_tx,
            result_rx,
            request_epoch: None,
            cancelled,
        }
    }

    /// Poll a completed sample without blocking and request a new probe on the
    /// established ten-cycle cadence.
    pub fn poll_and_schedule(&mut self, cycle_count: u64) -> Option<HwPressureSnapshot> {
        self.poll_when(cycle_count, Some(0))
    }

    /// Only one request can be outstanding. Keep cancellation latched until
    /// its receipt is drained, even if the machine has since resumed.
    pub fn poll_when(
        &mut self,
        cycle_count: u64,
        awake_epoch: Option<u64>,
    ) -> Option<HwPressureSnapshot> {
        if self.request_epoch.is_some() && self.request_epoch != awake_epoch {
            self.cancelled.store(true, Ordering::Release);
        }
        let mut latest = None;
        loop {
            match self.result_rx.try_recv() {
                Ok(result) => {
                    let request = self.request_epoch.take();
                    if !self.cancelled.load(Ordering::Acquire) && request == awake_epoch {
                        if let (Some(epoch), Some(mut sample)) = (request, result) {
                            if sample.is_fresh_at(Instant::now()) {
                                self.calibration.observe(epoch, &mut sample);
                                latest = Some(sample);
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.request_epoch = None;
                    break;
                }
            }
        }

        if let Some(epoch) =
            awake_epoch.filter(|_| cycle_count.is_multiple_of(10) && self.request_epoch.is_none())
        {
            self.cancelled.store(false, Ordering::Release);
            match self.request_tx.try_send(epoch) {
                Ok(()) | Err(TrySendError::Full(_)) => self.request_epoch = Some(epoch),
                Err(TrySendError::Disconnected(_)) => self.request_epoch = None,
            }
        }
        latest
    }
}

#[derive(Debug, Clone)]
pub struct HwPressureSnapshot {
    pub overall: HwPressure,
    pub thermal: HwPressure,        // jitter de scheduling
    pub core_migration: HwPressure, // legacy name: observed throughput drop
    pub memory: HwPressure,         // cache miss latency
    pub cpu_drop: HwPressure,       // active logical CPUs vs configured
    pub scheduler: HwPressure,      // reserved; TLS is not a CPU id
    pub bandwidth: HwPressure,      // local read speed relative to this host
    pub l1_pressure: HwPressure,    // L1 cache eviction (pointer chase)
    pub contention: HwPressure,     // ldaxr/stlxr failure rate
    pub jitter_us: u64,
    pub throughput_mips: u64,
    pub cache_latency_us: u64,
    pub bandwidth_gbs: f64,   // GB/s measured via NEON reads
    pub l1_latency_us: u64,   // µs for 128KB pointer chase
    pub contention_rate: f64, // ldaxr/stlxr failure fraction
    pub active_cpus: u8,
    pub physical_cpus: u8,
    pub core_migrated: bool,
    pub commpage_valid: bool,
    pub sampled_at: Instant,
}

impl HwPressureSnapshot {
    pub fn is_fresh_at(&self, now: Instant) -> bool {
        now.checked_duration_since(self.sampled_at)
            .is_some_and(|age| age <= super::latency_monitor::LATENCY_MAX_SAMPLE_AGE)
    }

    pub fn valid_for_learning(&self) -> bool {
        self.commpage_valid
            && self.physical_cpus > 0
            && self.active_cpus > 0
            && self.throughput_mips > 0
            && self.cache_latency_us > 0
            && self.bandwidth_gbs.is_finite()
            && self.bandwidth_gbs > 0.0
            && self.l1_latency_us > 0
            && (0.0..=1.0).contains(&self.contention_rate)
    }

    pub fn needs_attention(&self) -> bool {
        self.overall >= HwPressure::Warning
    }
    pub fn is_critical(&self) -> bool {
        self.overall == HwPressure::Critical
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sprint patch (2026-06-05): the cache-latency probe must allocate
    /// exactly once across the daemon lifetime — the 16 MB pointer-chase
    /// buffer is recycled via [`CHASE_BUF`].
    #[test]
    fn cache_latency_buf_stable_address() {
        let _ = measure_cache_latency();
        let a = CHASE_BUF.get().expect("buf init on first call").as_ptr();
        let _ = measure_cache_latency();
        let b = CHASE_BUF.get().expect("buf still live").as_ptr();
        assert_eq!(a, b, "chase buffer must not be reallocated per call");
    }

    // ── HwPressure enum ordering ──────────────────────────────────────────────

    #[test]
    fn hw_pressure_ordering_is_correct() {
        // PartialOrd/Ord must satisfy Nominal < Warning < Critical.
        assert!(HwPressure::Nominal < HwPressure::Warning);
        assert!(HwPressure::Warning < HwPressure::Critical);
        assert!(HwPressure::Nominal < HwPressure::Critical);
    }

    #[test]
    fn hw_pressure_equality() {
        assert_eq!(HwPressure::Nominal, HwPressure::Nominal);
        assert_ne!(HwPressure::Nominal, HwPressure::Critical);
    }

    // ── HwPressureSnapshot helper methods ─────────────────────────────────────

    fn make_snapshot(overall: HwPressure) -> HwPressureSnapshot {
        HwPressureSnapshot {
            overall,
            thermal: HwPressure::Nominal,
            core_migration: HwPressure::Nominal,
            memory: HwPressure::Nominal,
            cpu_drop: HwPressure::Nominal,
            scheduler: HwPressure::Nominal,
            bandwidth: HwPressure::Nominal,
            l1_pressure: HwPressure::Nominal,
            contention: HwPressure::Nominal,
            jitter_us: 0,
            throughput_mips: 1000,
            cache_latency_us: 1,
            bandwidth_gbs: 10.0,
            l1_latency_us: 2,
            contention_rate: 0.0,
            active_cpus: 8,
            physical_cpus: 8,
            core_migrated: false,
            commpage_valid: true,
            sampled_at: Instant::now(),
        }
    }

    #[test]
    fn hardware_worker_discards_a_pre_sleep_sample_even_if_it_finishes_after_wake() {
        let (request_tx, requests) = mpsc::sync_channel(1);
        let (results, result_rx) = mpsc::channel();
        let mut worker = HwPredictorWorker {
            calibration: ProbeCalibration::default(),
            request_tx,
            result_rx,
            request_epoch: None,
            cancelled: Arc::default(),
        };
        assert!(worker.poll_when(10, None).is_none());
        assert!(requests.try_recv().is_err());
        assert!(worker.poll_when(20, Some(2)).is_none());
        assert_eq!(requests.try_recv().unwrap(), 2);
        assert!(worker.poll_when(30, None).is_none());
        assert!(worker.poll_when(40, Some(4)).is_none());
        assert!(requests.try_recv().is_err());
        results
            .send(Some(make_snapshot(HwPressure::Critical)))
            .unwrap();
        assert!(worker.poll_when(50, Some(4)).is_none());
        assert_eq!(requests.try_recv().unwrap(), 4);
        results
            .send(Some(make_snapshot(HwPressure::Warning)))
            .unwrap();
        assert_eq!(
            worker.poll_when(51, Some(4)).unwrap().overall,
            HwPressure::Warning
        );
        assert!(worker.poll_when(60, Some(4)).is_none());
        assert_eq!(requests.try_recv().unwrap(), 4);
        results
            .send(Some(make_snapshot(HwPressure::Critical)))
            .unwrap();
        assert!(worker.poll_when(61, Some(6)).is_none());
    }

    #[test]
    fn hardware_worker_keeps_probes_off_the_control_loop() {
        let mut worker = HwPredictorWorker::spawn_with(|_| {
            std::thread::sleep(std::time::Duration::from_millis(150));
            Some(make_snapshot(HwPressure::Warning))
        });

        let started = Instant::now();
        assert!(worker.poll_and_schedule(10).is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "scheduling a hardware probe must not block the caller"
        );

        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        let result = loop {
            if let Some(snapshot) = worker.poll_and_schedule(11) {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "worker result timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(result.overall, HwPressure::Warning);
    }

    #[test]
    fn needs_attention_false_for_nominal() {
        let snap = make_snapshot(HwPressure::Nominal);
        assert!(!snap.needs_attention());
        assert!(!snap.is_critical());
    }

    #[test]
    fn needs_attention_true_for_warning() {
        let snap = make_snapshot(HwPressure::Warning);
        assert!(snap.needs_attention());
        assert!(!snap.is_critical());
    }

    #[test]
    fn needs_attention_true_for_critical() {
        let snap = make_snapshot(HwPressure::Critical);
        assert!(snap.needs_attention());
        assert!(snap.is_critical());
    }

    // ── sample_hw_pressure smoke test ─────────────────────────────────────────

    #[test]
    fn sample_hw_pressure_returns_valid_snapshot() {
        let snap = sample_hw_pressure();
        if snap.commpage_valid {
            assert!(snap.active_cpus > 0 && snap.physical_cpus > 0);
        }
        assert!(snap.bandwidth_gbs.is_finite() && snap.bandwidth_gbs > 0.0);
        // contention_rate in [0, 1].
        assert!(
            (0.0..=1.0).contains(&snap.contention_rate),
            "contention_rate={}",
            snap.contention_rate
        );
    }

    #[test]
    fn topology_and_cache_geometry_do_not_assume_a_chip() {
        for cores in [2, 8, 10, 24, 64] {
            assert!(topology(cores, cores, cores, 16 << 30).unwrap().valid);
        }
        assert!(topology(12, 8, 16, 32 << 30).is_some());
        assert!(topology(175, 14, 14, 235538954).is_none());
        assert!(topology(1, 1, 256, 16 << 30).is_none());
        assert!(topology(0, 8, 8, 16 << 30).is_none());
        assert!(topology(1, 8, 8, 0).is_none());
        for line in [32, 64, 128, 256] {
            assert_eq!(cache_stride(line), Some(line as usize));
        }
        for line in [0, 1, 96, u64::MAX] {
            assert_eq!(cache_stride(line), None);
        }
        assert_eq!(ticks_to_us(u64::MAX, 1_000_000), u64::MAX);
    }

    #[test]
    fn calibration_uses_prior_samples_not_absolute_bandwidth_or_another_epoch() {
        for baseline in [8.0, 80.0, 160.0] {
            let mut cal = ProbeCalibration::default();
            let mut normal = make_snapshot(HwPressure::Nominal);
            normal.bandwidth_gbs = baseline;
            for _ in 0..8 {
                cal.observe(4, &mut normal.clone());
            }
            let mut slow = normal.clone();
            slow.bandwidth_gbs *= 0.3;
            slow.throughput_mips /= 3;
            cal.observe(4, &mut slow);
            assert_eq!(slow.bandwidth, HwPressure::Critical);
            assert_eq!(slow.overall, HwPressure::Warning);
            assert_eq!(cal.len, 8);
            let mut fast = normal.clone();
            fast.bandwidth_gbs *= 1.5;
            cal.observe(4, &mut fast);
            assert_eq!(fast.bandwidth, HwPressure::Nominal);
            let mut invalid = normal.clone();
            invalid.bandwidth_gbs = f64::NAN;
            cal.observe(4, &mut invalid);
            assert_eq!(cal.len, 9);
            normal.bandwidth_gbs *= 0.3;
            cal.observe(6, &mut normal);
            assert_eq!(normal.bandwidth, HwPressure::Nominal);
            assert_eq!(cal.len, 1);
        }
    }

    #[test]
    fn hardware_freshness_is_measured_from_acquisition() {
        let snap = make_snapshot(HwPressure::Nominal);
        let at = snap.sampled_at;
        assert!(snap.is_fresh_at(at));
        assert!(!snap.is_fresh_at(at + std::time::Duration::from_secs(16)));
        let mut future = snap.clone();
        future.sampled_at = at + std::time::Duration::from_secs(1);
        assert!(!future.is_fresh_at(at));
    }

    #[test]
    fn probe_hardware_registers() {
        let cp = read_commpage();
        assert!(cp.valid);
        assert_eq!(Some(cp.memory_bytes), read_u64("hw.memsize"));
        assert_eq!(
            Some(cp.physical_cpus as u64),
            read_u64("hw.physicalcpu_max").or_else(|| read_u64("hw.physicalcpu"))
        );
        assert_eq!(
            Some(dcache_line_bytes() as u64),
            read_u64("hw.cachelinesize")
        );
        assert!(!detect_core_migration());
        // Timer
        let freq = timer_freq();
        let t0 = read_vct();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let t1 = read_vct();
        let elapsed_us = ticks_to_us(t1 - t0, freq);
        println!("cntfrq_el0={freq}Hz  10ms medidos={elapsed_us}us");
        // Physical Apple Silicon commonly reports 24 MHz, while newer hosts
        // and virtualized M4 environments may expose a 1 GHz counter. The
        // conversion code is frequency-aware, so validate the architectural
        // contract and measured duration instead of pinning one chip value.
        assert!(
            (1_000_000..=10_000_000_000).contains(&freq),
            "CNTFRQ_EL0 fuera de rango razonable: {freq}Hz"
        );
        // Only the lower bound is a contract: a 10 ms sleep must not return
        // early, which is what would expose a broken CNTFRQ_EL0 conversion.
        // There is no upper bound the OS owes us — this test ran inside a
        // 3071-test parallel suite right after a 29-minute release build and
        // measured 197 493 us for that sleep. An upper bound was widened once
        // to 100 ms already and still lost; asserting a latency the scheduler
        // does not guarantee only ever produces false failures.
        assert!(
            elapsed_us >= 5_000,
            "10ms sleep returned early ({elapsed_us}us) — CNTFRQ_EL0 conversion is wrong"
        );
        if elapsed_us > 100_000 {
            println!("  (sleep inflado a {elapsed_us}us — máquina cargada, no un fallo)");
        }
    }
}
