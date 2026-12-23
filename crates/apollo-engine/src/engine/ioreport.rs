//! IOReport direct integration — private IOKit API for hardware telemetry.
//!
//! IOReport is the private framework used internally by `powermetrics`.
//! It gives sub-millisecond hardware telemetry without the 500ms subprocess
//! overhead of running `powermetrics`.
//!
//! # What we extract
//!
//! | Group          | Data                                        |
//! |----------------|---------------------------------------------|
//! | CPU Stats      | P-cluster & E-cluster frequency state dist  |
//! | GPU Stats      | GPU performance state duty cycles           |
//!
//! Energy, ANE and memory bandwidth need independently validated adapters:
//! a visible channel can still be frozen or have a different unit.
//!
//! # Architecture
//!
//! The Objective-C block callback required by `IOReportIterate` is handled
//! in `native/ioreport_bridge.c` (compiled via build.rs). Rust calls
//! the plain-C bridge functions which internally wrap the block.
//!
//! # Safety
//!
//! The bridge functions are unsafe (C FFI + raw CF pointers).  All CFTypeRef
//! values are released via `apollo_ioreport_release` to prevent leaks.
//! The subscription and channels live for the lifetime of `IOReportReader`.
//!
//! # References
//!
//! - asitop (Python, open source): github.com/tlkh/asitop
//! - Stats.app (Swift, open source): github.com/exelban/stats
//! - powermetrics source (partial): Apple Open Source

use std::ffi::c_void;
use std::os::raw::c_char;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GpuResidencySource {
    IoReport,
    Powermetrics,
}

/// Measured hardware-active residency; not power or estimated GPU load.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GpuActiveResidency {
    fraction: f64,
    pub source: GpuResidencySource,
    pub age_ms: u64,
}

impl GpuActiveResidency {
    pub fn from_sample(fraction: f64, source: GpuResidencySource, age: Duration) -> Option<Self> {
        let sample = Self {
            fraction,
            source,
            age_ms: u64::try_from(age.as_millis()).ok()?,
        };
        sample.fraction().map(|_| sample)
    }

    pub fn fraction(self) -> Option<f64> {
        let max_age_ms = match self.source {
            GpuResidencySource::IoReport => 3_000,
            GpuResidencySource::Powermetrics => 12_000,
        };
        (self.age_ms <= max_age_ms && (0.0..=1.0).contains(&self.fraction)).then_some(self.fraction)
    }
}

// ── C bridge FFI ─────────────────────────────────────────────────────────────

/// Mirror of ApolloIOReportChannel from ioreport_bridge.c.
#[repr(C)]
#[derive(Clone)]
pub struct RawChannel {
    pub subgroup: [c_char; 128],
    pub channel: [c_char; 256],
    pub state_count: i32,
    pub duty_cycles: [f64; 32],
    pub state_names: [[c_char; 64]; 32],
}

#[cfg_attr(target_os = "macos", link(name = "ioreport_bridge", kind = "static"))]
#[cfg_attr(target_os = "macos", link(name = "IOReport", kind = "dylib"))]
#[cfg_attr(target_os = "macos", link(name = "CoreFoundation", kind = "framework"))]
#[cfg(target_os = "macos")]
extern "C" {
    fn apollo_ioreport_create_subscription(
        out_channels: *mut *mut c_void,
        group_names: *const *const c_char,
        group_count: libc::c_int,
    ) -> *mut c_void;

    fn apollo_ioreport_sample(sub: *mut c_void, channels: *mut c_void) -> *mut c_void;

    fn apollo_ioreport_delta(s1: *mut c_void, s2: *mut c_void) -> *mut c_void;

    fn apollo_ioreport_iterate(
        samples: *mut c_void,
        cb: extern "C" fn(*const RawChannel, *mut c_void),
        ctx: *mut c_void,
    );

    fn apollo_ioreport_release(ptr: *mut c_void);
}

// ── Channel group names ───────────────────────────────────────────────────────

const GROUPS: &[&str] = &["CPU Stats", "GPU Stats"];

// ── Parsed output ─────────────────────────────────────────────────────────────

/// Hardware utilization snapshot from IOReport.
#[derive(Debug, Clone, Default)]
pub struct IOReportSnapshot {
    /// P-core cluster active fraction (0.0–1.0).
    pub p_cluster_pct: f64,
    /// E-core cluster active fraction (0.0–1.0).
    pub e_cluster_pct: f64,
    /// Number of distinct CPUs represented by each measured fraction.
    pub p_cluster_cores: u8,
    pub e_cluster_cores: u8,
    /// GPU active fraction (0.0–1.0).
    pub gpu_pct: f64,
    /// False for snapshots with no usable GPU performance-state channel.
    pub gpu_residency_valid: bool,
    /// ANE (Neural Engine) detected as active.
    ///
    /// Only meaningful together with `ane_channel_present`: this field is
    /// raised when a channel reports activity and otherwise keeps its `false`
    /// default, so on its own it cannot separate an idle Neural Engine from a
    /// subscription that never carried an ANE channel to read.
    pub ane_busy: bool,
    /// Whether this subscription actually carried an ANE channel.
    ///
    /// IOReport publishes channels per driver, and a host, OS version or
    /// permission level that exposes none leaves `ane_busy` at `false`
    /// forever. Recording the channel's presence is what turns that `false`
    /// into a measurement instead of an absence.
    pub ane_channel_present: bool,
    /// CPU package power (milliwatts).
    pub cpu_mw: f64,
    /// GPU power (milliwatts).
    pub gpu_mw: f64,
    /// DRAM power (milliwatts).
    pub dram_mw: f64,
    /// Total package power (milliwatts), if available.
    pub package_mw: f64,
    /// Memory controller (AMC) bandwidth utilization (0.0–1.0).
    /// Derived from AMC Stats performance state duty cycles.
    /// >0.8 indicates memory bandwidth saturation (M1 8GB bottleneck).
    pub amc_bandwidth_pct: f64,
}

/// Published when the currently subscribed channels do not prove a measurement.
pub const IOREPORT_UNAVAILABLE: &str = "unavailable";

impl IOReportSnapshot {
    pub fn gpu_residency(&self, age: Duration) -> Option<GpuActiveResidency> {
        self.gpu_residency_valid
            .then(|| {
                GpuActiveResidency::from_sample(self.gpu_pct, GpuResidencySource::IoReport, age)
            })
            .flatten()
    }

    /// This snapshot's Neural Engine evidence as an explicit status.
    ///
    /// Free-standing so the caller cannot publish the ANE fields without also
    /// publishing what they mean: the previous shape left the status unset on
    /// the no-snapshot path, which rendered as an empty string — precisely the
    /// "unknown that looks like nothing" this replaces.
    pub fn ane_observation(&self) -> &'static str {
        if !self.ane_channel_present {
            IOREPORT_UNAVAILABLE
        } else if self.ane_busy {
            "measured-active"
        } else {
            "measured-idle"
        }
    }
}

/// Status for an optional snapshot, so `None` is reported rather than dropped.
pub fn ane_observation_of(snapshot: Option<&IOReportSnapshot>) -> &'static str {
    snapshot.map_or(IOREPORT_UNAVAILABLE, IOReportSnapshot::ane_observation)
}

impl IOReportSnapshot {
    /// Total SoC power in watts.
    pub fn total_watts(&self) -> f64 {
        if self.package_mw > 0.0 {
            self.package_mw / 1000.0
        } else {
            (self.cpu_mw + self.gpu_mw + self.dram_mw) / 1000.0
        }
    }

    /// Whether the P-cores are under significant load.
    pub fn p_cores_loaded(&self) -> bool {
        self.p_cluster_cores > 0 && self.p_cluster_pct > 0.25
    }

    /// Whether the system is mostly idle (all clusters low).
    pub fn is_system_idle(&self) -> bool {
        self.p_cluster_cores > 0
            && self.e_cluster_cores > 0
            && self.gpu_residency_valid
            && self.p_cluster_pct < 0.05
            && self.e_cluster_pct < 0.10
            && self.gpu_pct < 0.05
    }

    /// Whether memory bandwidth is saturated (>80% utilization).
    /// On M1 8GB this is the #1 bottleneck — indicates heavy swap/compression.
    pub fn memory_bandwidth_saturated(&self) -> bool {
        self.amc_bandwidth_pct > 0.80
    }
}

// ── Reader ────────────────────────────────────────────────────────────────────

/// Long-lived IOReport reader.
///
/// Call `sample_once()` to take a baseline, then after a delay call
/// `sample_delta()` to get the utilization over that interval.
///
/// On macOS versions where IOReport is unavailable (or returns NULL),
/// all methods return `None` gracefully.
pub struct IOReportReader {
    #[cfg(target_os = "macos")]
    sub: *mut c_void,
    #[cfg(target_os = "macos")]
    channels: *mut c_void,
    #[cfg(target_os = "macos")]
    prev: Option<(*mut c_void, Instant)>,
    /// False if IOReport failed to initialize.
    pub available: bool,
}

// IOReportReader holds raw CF pointers that are effectively thread-local
// (used only from the smc-reader background thread).
// We implement Send so it can be moved into the background thread.
// Safety: the pointers are only accessed from one thread at a time.
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for IOReportReader {}

impl IOReportReader {
    /// Create and initialize an IOReport subscription.
    ///
    /// Returns a reader regardless of whether IOReport is available;
    /// check `available` before using.
    pub fn new() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::new_macos()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self { available: false }
        }
    }

    #[cfg(target_os = "macos")]
    fn new_macos() -> Self {
        use std::ffi::CString;
        let group_cstrings: Vec<CString> =
            GROUPS.iter().map(|s| CString::new(*s).unwrap()).collect();
        let group_ptrs: Vec<*const c_char> = group_cstrings.iter().map(|cs| cs.as_ptr()).collect();

        let mut channels: *mut c_void = std::ptr::null_mut();
        let sub = unsafe {
            apollo_ioreport_create_subscription(
                &mut channels,
                group_ptrs.as_ptr(),
                group_ptrs.len() as libc::c_int,
            )
        };

        let available = !sub.is_null() && !channels.is_null();
        Self {
            sub,
            channels,
            prev: None,
            available,
        }
    }

    /// Take a baseline sample (call at start of interval).
    #[cfg(target_os = "macos")]
    pub fn begin_sample(&mut self) {
        if !self.available {
            return;
        }
        // Release previous baseline if any.
        self.clear_baseline();
        let s = unsafe { apollo_ioreport_sample(self.sub, self.channels) };
        if !s.is_null() {
            self.prev = Some((s, Instant::now()));
        }
    }

    /// Sample once, promoting this sample to the next rolling baseline.
    #[cfg(target_os = "macos")]
    pub fn end_sample(&mut self) -> Option<IOReportSnapshot> {
        if !self.available {
            return None;
        }
        let now = Instant::now();
        let current = unsafe { apollo_ioreport_sample(self.sub, self.channels) };
        if current.is_null() {
            self.clear_baseline();
            return None;
        }
        let (previous, started_at) = self.prev.replace((current, now))?;
        let age = now.saturating_duration_since(started_at);
        let delta = if age > Duration::ZERO && age <= Duration::from_secs(12) {
            unsafe { apollo_ioreport_delta(previous, current) }
        } else {
            std::ptr::null_mut()
        };
        unsafe { apollo_ioreport_release(previous) };
        if delta.is_null() {
            return None;
        }

        extern "C" fn callback(ch: *const RawChannel, ctx: *mut c_void) {
            let ch = unsafe { &*ch };
            let accumulator = unsafe { &mut *(ctx as *mut ResidencyAccumulator) };
            accumulator.observe(ch);
        }

        let mut acc = ResidencyAccumulator::default();
        unsafe {
            apollo_ioreport_iterate(
                delta,
                callback,
                &mut acc as *mut ResidencyAccumulator as *mut c_void,
            );
            apollo_ioreport_release(delta);
        }
        acc.snapshot(age)
    }

    #[cfg(target_os = "macos")]
    fn clear_baseline(&mut self) {
        if let Some((previous, _)) = self.prev.take() {
            unsafe { apollo_ioreport_release(previous) };
        }
    }

    // Non-macOS stubs.
    #[cfg(not(target_os = "macos"))]
    pub fn begin_sample(&mut self) {}

    #[cfg(not(target_os = "macos"))]
    pub fn end_sample(&mut self) -> Option<IOReportSnapshot> {
        None
    }
}

impl Default for IOReportReader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl Drop for IOReportReader {
    fn drop(&mut self) {
        self.clear_baseline();
        unsafe {
            apollo_ioreport_release(self.sub);
            apollo_ioreport_release(self.channels);
        }
    }
}

struct ResidencyAccumulator {
    // Deduplicate by physical core index, not by callback order.
    p: [Option<f64>; 64],
    e: [Option<f64>; 64],
    gpu: Option<f64>,
}

impl Default for ResidencyAccumulator {
    fn default() -> Self {
        Self {
            p: [None; 64],
            e: [None; 64],
            gpu: None,
        }
    }
}

impl ResidencyAccumulator {
    fn observe(&mut self, raw: &RawChannel) {
        let subgroup = c_chars_to_str(&raw.subgroup);
        let name = c_chars_to_str(&raw.channel);
        match subgroup {
            "CPU Core Performance States" => {
                let (cores, suffix) = if let Some(suffix) = name.strip_prefix("PCPU") {
                    (&mut self.p, suffix)
                } else if let Some(suffix) = name.strip_prefix("ECPU") {
                    (&mut self.e, suffix)
                } else {
                    return;
                };
                if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
                    if let Some(slot) = suffix.parse::<usize>().ok().and_then(|i| cores.get_mut(i))
                    {
                        if slot.is_none() {
                            *slot = active_fraction(raw);
                        }
                    }
                }
            }
            "GPU Performance States" => {
                if let Some(active) = active_fraction(raw) {
                    self.gpu = Some(self.gpu.map_or(active, |prior| prior.max(active)));
                }
            }
            _ => {}
        }
    }

    fn snapshot(self, age: Duration) -> Option<IOReportSnapshot> {
        fn cluster(cores: [Option<f64>; 64]) -> (f64, u8) {
            let (sum, count) = cores
                .into_iter()
                .flatten()
                .fold((0.0, 0), |(sum, n), v| (sum + v, n + 1));
            (
                if count > 0 {
                    sum / f64::from(count)
                } else {
                    0.0
                },
                count,
            )
        }
        let (p_cluster_pct, p_cluster_cores) = cluster(self.p);
        let (e_cluster_pct, e_cluster_cores) = cluster(self.e);
        let gpu = self.gpu.filter(|_| age <= Duration::from_secs(3));
        (p_cluster_cores > 0 || e_cluster_cores > 0 || gpu.is_some()).then(|| IOReportSnapshot {
            p_cluster_pct,
            p_cluster_cores,
            e_cluster_pct,
            e_cluster_cores,
            gpu_pct: gpu.unwrap_or(0.0),
            gpu_residency_valid: gpu.is_some(),
            ..Default::default()
        })
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// State ordering is not an idle-state contract.
fn active_fraction(channel: &RawChannel) -> Option<f64> {
    let count = usize::try_from(channel.state_count).ok()?;
    if count == 0 || count > channel.duty_cycles.len() {
        return None;
    }
    let mut saw_idle = false;
    let mut total = 0.0;
    let mut active = 0.0;
    for (name, &duty) in channel.state_names[..count]
        .iter()
        .zip(&channel.duty_cycles[..count])
    {
        let name = c_chars_to_str(name);
        if name.is_empty() || !(0.0..=1.0).contains(&duty) {
            return None;
        }
        total += duty;
        if ["idle", "off", "down", "wfi"]
            .iter()
            .any(|idle| name.eq_ignore_ascii_case(idle))
        {
            saw_idle = true;
        } else {
            active += duty;
        }
    }
    (saw_idle && (0.99..=1.01).contains(&total)).then(|| active / total)
}

fn c_chars_to_str(arr: &[c_char]) -> &str {
    let bytes = unsafe { std::slice::from_raw_parts(arr.as_ptr().cast::<u8>(), arr.len()) };
    std::ffi::CStr::from_bytes_until_nul(bytes)
        .ok()
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn state_channel(subgroup: &str, name: &str, active: f64) -> RawChannel {
        let mut channel = RawChannel {
            subgroup: [0; 128],
            channel: [0; 256],
            state_count: 2,
            duty_cycles: [0.0; 32],
            state_names: [[0; 64]; 32],
        };
        for (dst, byte) in channel.subgroup.iter_mut().zip(subgroup.bytes()) {
            *dst = byte as c_char;
        }
        for (dst, byte) in channel.channel.iter_mut().zip(name.bytes()) {
            *dst = byte as c_char;
        }
        for (name, bytes) in channel.state_names.iter_mut().zip([b"P000", b"IDLE"]) {
            for (dst, &src) in name.iter_mut().zip(bytes) {
                *dst = src as c_char;
            }
        }
        channel.duty_cycles[..2].copy_from_slice(&[active, 1.0 - active]);
        channel
    }

    #[test]
    fn native_subgroups_distinguish_core_residency_and_gpu_from_other_counters() {
        let mut acc = ResidencyAccumulator::default();
        let cpu = "CPU Core Performance States";
        acc.observe(&state_channel(cpu, "PCPU0", 0.25));
        acc.observe(&state_channel(cpu, "PCPU1", 0.75));
        acc.observe(&state_channel(cpu, "PCPU0", 1.0));
        acc.observe(&state_channel(cpu, "ECPU0", 0.0));
        acc.observe(&state_channel(cpu, "ECPU", 1.0));
        acc.observe(&state_channel("Other", "PCPU2", 1.0));
        acc.observe(&state_channel("GPU Performance States", "GPUPH", 0.3));
        acc.observe(&state_channel(
            "GPU Boost Controller Performance States",
            "BSTGPUPH",
            1.0,
        ));
        let snap = acc.snapshot(Duration::from_secs(1)).unwrap();
        assert_eq!((snap.p_cluster_cores, snap.p_cluster_pct), (2, 0.5));
        assert_eq!((snap.e_cluster_cores, snap.e_cluster_pct), (1, 0.0));
        assert_eq!(
            snap.gpu_residency(Duration::ZERO).unwrap().fraction(),
            Some(0.3)
        );
        assert_eq!(snap.ane_observation(), IOREPORT_UNAVAILABLE);
        assert!(!snap.memory_bandwidth_saturated());
    }

    #[test]
    fn gpu_only_is_not_a_cpu_measurement_and_long_gpu_windows_are_rejected() {
        let measured = state_channel("GPU Performance States", "GPUPH", 0.0);
        let mut acc = ResidencyAccumulator::default();
        acc.observe(&measured);
        let recent = acc.snapshot(Duration::from_secs(2)).unwrap();
        assert_eq!(recent.p_cluster_cores, 0);
        assert!(!recent.is_system_idle());
        let mut acc = ResidencyAccumulator::default();
        acc.observe(&measured);
        assert!(acc.snapshot(Duration::from_secs(4)).is_none());
    }

    #[test]
    fn gpu_duty_cycles_use_named_idle_not_state_index_and_reject_corruption() {
        let mut channel = state_channel("GPU Performance States", "GPUPH", 0.0);
        for (active, idle) in [(0.0, 1.0), (0.25, 0.75), (1.0, 0.0)] {
            channel.duty_cycles[..2].copy_from_slice(&[active, idle]);
            assert_eq!(active_fraction(&channel), Some(active));
        }
        for duties in [[25.0, 75.0], [f64::NAN, 1.0], [0.0, 0.0], [-0.1, 1.0]] {
            channel.duty_cycles[..2].copy_from_slice(&duties);
            assert_eq!(active_fraction(&channel), None);
        }
        channel.duty_cycles[..2].copy_from_slice(&[0.25, 0.75]);
        channel.state_count = 33;
        assert_eq!(active_fraction(&channel), None);
        channel.state_count = 1;
        channel.duty_cycles[0] = 1.0;
        assert_eq!(active_fraction(&channel), None);
    }

    #[test]
    fn gpu_residency_distinguishes_unavailable_idle_and_expired_sources() {
        let mut io = IOReportSnapshot::default();
        assert!(io.gpu_residency(Duration::ZERO).is_none());
        io.gpu_residency_valid = true;
        assert_eq!(
            io.gpu_residency(Duration::from_secs(3)).unwrap().fraction(),
            Some(0.0)
        );
        assert!(io.gpu_residency(Duration::from_millis(3001)).is_none());
        assert!(GpuActiveResidency::from_sample(
            0.35,
            GpuResidencySource::Powermetrics,
            Duration::from_millis(12001)
        )
        .is_none());
        let pm = GpuActiveResidency::from_sample(
            0.35,
            GpuResidencySource::Powermetrics,
            Duration::from_secs(12),
        )
        .unwrap();
        let selected = io.gpu_residency(Duration::from_secs(4)).unwrap_or(pm);
        assert_eq!(selected.source, GpuResidencySource::Powermetrics);
        assert_eq!(selected.fraction(), Some(0.35));
    }

    /// `ane_busy: false` is the struct default, so a host whose IOReport
    /// subscription carries no ANE channel reports exactly what an idle
    /// Neural Engine reports. The two demand opposite responses — go find a
    /// working channel, versus conclude the accelerator is unused — so the
    /// snapshot has to say which one it is.
    #[test]
    fn an_absent_ane_channel_is_not_the_same_as_a_measured_idle_ane() {
        let never_observed = IOReportSnapshot::default();
        let measured_idle = IOReportSnapshot {
            ane_channel_present: true,
            ..IOReportSnapshot::default()
        };
        let measured_busy = IOReportSnapshot {
            ane_channel_present: true,
            ane_busy: true,
            ..IOReportSnapshot::default()
        };

        // Indistinguishable on the raw flag...
        assert_eq!(never_observed.ane_busy, measured_idle.ane_busy);
        // ...and separable once the channel's presence is recorded.
        assert!(!never_observed.ane_channel_present);
        assert!(measured_idle.ane_channel_present);
        assert!(measured_busy.ane_channel_present && measured_busy.ane_busy);
    }

    #[test]
    fn a_missing_snapshot_reports_unavailable_rather_than_nothing() {
        assert_eq!(ane_observation_of(None), IOREPORT_UNAVAILABLE);
        assert!(!ane_observation_of(None).is_empty());

        let idle = IOReportSnapshot {
            ane_channel_present: true,
            ..IOReportSnapshot::default()
        };
        let busy = IOReportSnapshot {
            ane_channel_present: true,
            ane_busy: true,
            ..IOReportSnapshot::default()
        };
        let no_channel = IOReportSnapshot::default();

        assert_eq!(ane_observation_of(Some(&idle)), "measured-idle");
        assert_eq!(ane_observation_of(Some(&busy)), "measured-active");
        // A snapshot without an ANE channel is as blind as no snapshot.
        assert_eq!(ane_observation_of(Some(&no_channel)), IOREPORT_UNAVAILABLE);
    }

    #[test]
    fn reader_initializes_without_panic() {
        let reader = IOReportReader::new();
        // Just verify it doesn't crash — available depends on root + IOKit.
        let _ = reader.available;
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "live Apple Silicon IOReport contract, not available on every host"]
    fn live_ioreport_reads_native_residency_without_privilege_changes() {
        let mut reader = IOReportReader::new();
        assert!(reader.available, "read-only CPU/GPU subscription failed");
        assert!(reader.end_sample().is_none(), "first sample only primes");
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(900));
            let started = Instant::now();
            let snap = reader.end_sample().expect("native residency delta");
            let p = super::super::sysctl_direct::read_u32_val("hw.perflevel0.logicalcpu").unwrap();
            let e = super::super::sysctl_direct::read_u32_val("hw.perflevel1.logicalcpu").unwrap();
            assert_eq!(
                (
                    u32::from(snap.p_cluster_cores),
                    u32::from(snap.e_cluster_cores)
                ),
                (p, e)
            );
            let gpu = snap
                .gpu_residency(Duration::ZERO)
                .and_then(GpuActiveResidency::fraction)
                .expect("native GPU residency");
            println!(
                "P {:.1}% ({}), E {:.1}% ({}), GPU {:.1}%; native sample {:?}",
                snap.p_cluster_pct * 100.0,
                p,
                snap.e_cluster_pct * 100.0,
                e,
                gpu * 100.0,
                started.elapsed()
            );
        }
    }

    #[test]
    fn snapshot_total_watts_uses_package_if_available() {
        let snap = IOReportSnapshot {
            cpu_mw: 1000.0,
            gpu_mw: 500.0,
            dram_mw: 300.0,
            package_mw: 2500.0,
            ..Default::default()
        };
        assert!((snap.total_watts() - 2.5).abs() < 0.001);
    }

    #[test]
    fn snapshot_total_watts_sums_components_without_package() {
        let snap = IOReportSnapshot {
            cpu_mw: 1000.0,
            gpu_mw: 500.0,
            dram_mw: 300.0,
            package_mw: 0.0,
            ..Default::default()
        };
        assert!((snap.total_watts() - 1.8).abs() < 0.001);
    }

    #[test]
    fn is_system_idle_true_when_all_low() {
        let snap = IOReportSnapshot {
            p_cluster_pct: 0.02,
            e_cluster_pct: 0.05,
            gpu_pct: 0.01,
            p_cluster_cores: 4,
            e_cluster_cores: 6,
            gpu_residency_valid: true,
            ..Default::default()
        };
        assert!(snap.is_system_idle());
    }
}
