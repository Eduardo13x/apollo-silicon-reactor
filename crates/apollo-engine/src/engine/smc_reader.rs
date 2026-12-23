//! Background SMC/Powermetrics Reader — cached hardware telemetry.
//!
//! The IOKitSensorReader blocks for ~500 ms per call (powermetrics sample).
//! This module wraps it in a background thread that polls at a configurable
//! interval and caches the latest `HardwareSnapshot` behind an `Arc<Mutex>`.
//!
//! Benefits:
//!   - Main daemon loop reads cached data in <1 μs instead of blocking 500 ms.
//!   - No more "every 5th cycle" polling — data is always fresh.
//!   - If powermetrics hangs, the background thread absorbs the timeout
//!     without affecting the daemon's optimization loop.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine::iokit_sensors::{HardwareSnapshot, IOKitSensorReader, PowerReading};
use crate::engine::ioreport::{GpuActiveResidency, GpuResidencySource};
use crate::engine::lock_ext::LockRecover;

struct PowermetricsSample {
    power: PowerReading,
    gpu_active_fraction: Option<f64>,
}

/// Lightweight powermetrics probe — runs as subprocess (~500ms), parses power watts.
/// Only called from the SmcReader background thread when IOKit/SMC are blind to power
/// (typical on Apple Silicon without developer entitlements).
fn probe_powermetrics() -> Option<PowermetricsSample> {
    use std::process::Command;
    let output = Command::new("/usr/bin/powermetrics")
        .args([
            "--samplers",
            "cpu_power,gpu_power,ane_power",
            "-i",
            "500",
            "-n",
            "1",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_powermetrics_sample(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn parse_powermetrics_sample(text: &str) -> PowermetricsSample {
    let mut cpu_mw: Option<f32> = None;
    let mut gpu_mw: Option<f32> = None;
    let mut combined_mw: Option<f32> = None;
    let mut ane_mw: Option<f32> = None;
    let mut ane_util: Option<f32> = None;
    let mut ane_tflops: Option<f32> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("CPU Power:") {
            cpu_mw = parse_mw(line);
        } else if line.starts_with("GPU Power:") && gpu_mw.is_none() {
            gpu_mw = parse_mw(line);
        } else if line.starts_with("Combined Power") {
            combined_mw = parse_mw(line);
        } else if line.starts_with("ANE Power:") {
            ane_mw = parse_mw(line);
        } else if line.starts_with("ANE utilization:") {
            ane_util = parse_percent_line(line);
        } else if line.starts_with("ANE TFLOPS:") {
            ane_tflops = line
                .split(':')
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok());
        }
    }
    // Convert mW → W
    PowermetricsSample {
        power: PowerReading {
            cpu_watts: cpu_mw.map(|v| v / 1000.0),
            gpu_watts: gpu_mw.map(|v| v / 1000.0),
            package_watts: combined_mw.map(|v| v / 1000.0),
            dram_watts: None,
            ane_watts: ane_mw.map(|v| v / 1000.0),
            ane_util_pct: ane_util,
            ane_tflops,
        },
        gpu_active_fraction: parse_gpu_active_fraction(text),
    }
}

fn parse_gpu_active_fraction(text: &str) -> Option<f64> {
    let mut lines = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("GPU HW active residency:"));
    let (value, rest) = lines.next()?.split_once('%')?;
    if lines.next().is_some() || !(rest.trim().is_empty() || rest.trim_start().starts_with('(')) {
        return None;
    }
    let percent: f64 = value.trim().parse().ok()?;
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn delayed_or_failed_power_probe_is_not_republished_as_live_ane() {
        let at = Instant::now();
        let pm = (
            at,
            parse_powermetrics_sample("ANE Power: 250 mW\nCPU Power: 1 W").power,
        );
        for (dt, source, watts) in [
            (0, Some(&pm), Some(0.25)),
            (13, Some(&pm), None),
            (0, None, None),
        ] {
            let mut raw = parse_powermetrics_sample("CPU Power: 3 W").power;
            enrich_power(&mut raw, source, at + Duration::from_secs(dt));
            assert_eq!(raw.ane_watts, watts);
            assert_eq!(raw.cpu_watts, Some(3.0));
            assert_eq!(raw.ane_util_pct, None);
        }
    }

    #[test]
    fn powermetrics_gpu_residency_parses_only_the_hardware_active_line() {
        let sample = parse_powermetrics_sample(
            "GPU Power: 250 mW\nGPU idle residency: 75.00%\n GPU HW active residency: 25.00% (state data)\n",
        );
        assert_eq!(sample.power.gpu_watts, Some(0.25));
        assert_eq!(sample.gpu_active_fraction, Some(0.25));
        assert_eq!(
            parse_gpu_active_fraction("GPU HW active residency: 0%"),
            Some(0.0)
        );
        assert_eq!(
            parse_gpu_active_fraction("GPU HW active residency: 100%"),
            Some(1.0)
        );
        for bad in [
            "GPU Power: 25 mW\nGPU idle residency: 75%",
            "GPU HW active residency: 25",
            "GPU HW active residency: NaN%",
            "GPU HW active residency: -1%",
            "GPU HW active residency: 101%",
            "GPU HW active residency: 25%%",
            "GPU HW active residency: 25%\nGPU HW active residency: 50%",
        ] {
            assert_eq!(parse_gpu_active_fraction(bad), None, "{bad}");
        }
    }
}

/// Parse "CPU Power: 767 mW" → Some(767.0)
fn parse_mw(line: &str) -> Option<f32> {
    // Find the numeric portion before "mW" or "W"
    let after_colon = line.split(':').nth(1)?.trim();
    let num_str = after_colon.split_whitespace().next()?;
    let val: f32 = num_str.parse().ok()?;
    // If the line says "W" without "mW", convert to mW
    if after_colon.contains("mW") {
        Some(val)
    } else {
        Some(val * 1000.0) // Watts → mW
    }
}

/// Parse "ANE utilization: 12.5%" → Some(12.5)
fn parse_percent_line(line: &str) -> Option<f32> {
    let after_colon = line.split(':').nth(1)?.trim();
    let num_str = after_colon
        .trim_end_matches('%')
        .split_whitespace()
        .next()?;
    num_str.parse().ok()
}

fn enrich_power(raw: &mut PowerReading, fallback: Option<&(Instant, PowerReading)>, now: Instant) {
    let Some((_, pm)) = fallback.filter(|(at, _)| {
        now.checked_duration_since(*at)
            .is_some_and(|dt| dt <= Duration::from_secs(12))
    }) else {
        return;
    };
    raw.cpu_watts = raw.cpu_watts.or(pm.cpu_watts);
    raw.gpu_watts = raw.gpu_watts.or(pm.gpu_watts);
    raw.package_watts = raw.package_watts.or(pm.package_watts);
    raw.ane_watts = raw.ane_watts.or(pm.ane_watts);
    raw.ane_util_pct = raw.ane_util_pct.or(pm.ane_util_pct);
    raw.ane_tflops = raw.ane_tflops.or(pm.ane_tflops);
}

/// Cached sensor reader with background polling thread.
pub struct SmcReader {
    /// Latest successful snapshot.
    cache: Arc<Mutex<Option<HardwareSnapshot>>>,
    // Independent of the thermal snapshot timestamp. Copying cached power
    // into a new snapshot does not refresh the GPU measurement.
    gpu_sample: Arc<Mutex<Option<(f64, Instant)>>>,
    gpu_power_sample: Arc<Mutex<Option<(f32, Instant)>>>,
    package_sample: Arc<Mutex<Option<(Instant, f64)>>>,
    /// Timestamp of last successful read.
    last_read_at: Arc<Mutex<Option<Instant>>>,
    /// Number of successful reads.
    success_count: Arc<Mutex<u64>>,
    /// Number of failed reads.
    error_count: Arc<Mutex<u64>>,
    /// Last error message.
    last_error: Arc<Mutex<Option<String>>>,
    /// Heartbeat: epoch millis of the last successful snapshot.
    heartbeat: Arc<AtomicU64>,
    interval_ms: Arc<AtomicU64>,
}

impl SmcReader {
    /// Spawn a background thread that polls powermetrics every `interval`.
    ///
    /// Returns immediately; the thread runs until the process exits.
    pub fn spawn(interval: Duration) -> Self {
        let cache: Arc<Mutex<Option<HardwareSnapshot>>> = Arc::new(Mutex::new(None));
        let gpu_sample = Arc::new(Mutex::new(None));
        let last_read_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let success_count: Arc<Mutex<u64>> = Arc::new(Mutex::new(0));
        let error_count: Arc<Mutex<u64>> = Arc::new(Mutex::new(0));
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let heartbeat = Arc::new(AtomicU64::new(0));
        let interval_ms = Arc::new(AtomicU64::new(interval.as_millis().max(250) as u64));

        let c = cache.clone();
        let gpu = gpu_sample.clone();
        let gpu_power_sample = Arc::new(Mutex::new(None));
        let gpu_power = gpu_power_sample.clone();
        let package_sample = Arc::new(Mutex::new(None));
        let package = package_sample.clone();
        let lr = last_read_at.clone();
        let sc = success_count.clone();
        let ec = error_count.clone();
        let le = last_error.clone();
        let hb = heartbeat.clone();
        let poll_interval = interval_ms.clone();

        if let Err(e) = thread::Builder::new()
            .name("smc-reader".into())
            .spawn(move || {
                let reader = IOKitSensorReader::new();
                // Track whether powermetrics fallback is needed.
                // After first snapshot, if power is all-None, try powermetrics.
                let mut needs_powermetrics = false;
                let mut pm_cycle = 0u32;
                let mut cached_pm = None;
                let mut pm_gpu_power = None;
                loop {
                    match reader.snapshot() {
                        Ok(mut hw) => {
                            // On first snapshot, check if IOKit provides power data.
                            // If not (common on Apple Silicon without entitlements),
                            // enable powermetrics fallback every 3rd cycle (~9s).
                            if !needs_powermetrics
                                && hw.power.package_watts.is_none()
                                && hw.power.cpu_watts.is_none()
                            {
                                needs_powermetrics = true;
                            }

                            // Always poll powermetrics every 3rd cycle for ANE data
                            // (IOKit never exposes ANE utilization/power — powermetrics only).
                            // Also serves as CPU/GPU fallback when IOKit is blind.
                            pm_cycle += 1;
                            if pm_cycle % 3 == 1 {
                                let acquisition_start = Instant::now();
                                let sample = probe_powermetrics();
                                // A fresh thermal publication must not renew cached power.
                                *package.lock_recover() = sample
                                    .as_ref()
                                    .and_then(|pm| pm.power.package_watts)
                                    .map(|w| (acquisition_start, f64::from(w)));
                                *gpu.lock_recover() = sample
                                    .as_ref()
                                    .and_then(|pm| pm.gpu_active_fraction)
                                    .map(|fraction| (fraction, Instant::now()));
                                pm_gpu_power = sample
                                    .as_ref()
                                    .and_then(|s| s.power.gpu_watts)
                                    .map(|w| (w, Instant::now()));
                                cached_pm = sample.map(|pm| (Instant::now(), pm.power));
                                if cached_pm.is_none() && needs_powermetrics {
                                    eprintln!("[smc-reader] powermetrics probe failed");
                                }
                            }
                            // Use the source timestamp, never the republished snapshot's age.
                            *gpu_power.lock_recover() = hw
                                .power
                                .gpu_watts
                                .map(|w| (w, hw.sampled_at))
                                .or(pm_gpu_power);
                            enrich_power(&mut hw.power, cached_pm.as_ref(), Instant::now());
                            *c.lock_recover() = Some(hw);
                            *lr.lock_recover() = Some(Instant::now());
                            *sc.lock_recover() += 1;

                            // Update heartbeat after successful snapshot.
                            hb.store(
                                SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as u64,
                                Ordering::Release,
                            );
                        }
                        Err(e) => {
                            *ec.lock_recover() += 1;
                            *le.lock_recover() = Some(e);
                        }
                    }
                    thread::sleep(Duration::from_millis(
                        poll_interval.load(Ordering::Acquire).max(250),
                    ));
                }
            })
        {
            eprintln!("warning: failed to spawn smc-reader: {e}");
        }

        Self {
            cache,
            gpu_sample,
            gpu_power_sample,
            package_sample,
            last_read_at,
            success_count,
            error_count,
            last_error,
            heartbeat,
            interval_ms,
        }
    }

    /// Adjust the next background sensor polling interval. The current IOKit
    /// call is never interrupted; the new interval applies after it returns.
    pub fn set_interval(&self, interval: Duration) {
        self.interval_ms.store(
            interval.as_millis().clamp(250, u64::MAX as u128) as u64,
            Ordering::Release,
        );
    }

    /// Get the latest cached hardware snapshot (<1 μs).
    ///
    /// Returns `None` if no successful read has occurred yet.
    pub fn latest(&self) -> Option<HardwareSnapshot> {
        self.cache.lock_recover().clone()
    }

    pub fn gpu_watts_sample(&self) -> Option<(f32, Instant)> {
        *self.gpu_power_sample.lock_recover()
    }

    pub fn package_sample(&self) -> Option<(Instant, f64)> {
        self.package_sample.try_lock().ok().and_then(|guard| *guard)
    }

    pub fn gpu_residency(&self) -> Option<GpuActiveResidency> {
        let (fraction, sampled_at) = (*self.gpu_sample.lock_recover())?;
        GpuActiveResidency::from_sample(
            fraction,
            GpuResidencySource::Powermetrics,
            sampled_at.elapsed(),
        )
    }

    /// Age of the cached data.  Returns `None` if no data yet.
    pub fn data_age(&self) -> Option<Duration> {
        self.last_read_at.lock_recover().map(|t| t.elapsed())
    }

    /// True if the cached data is stale (older than `max_age`).
    pub fn is_stale(&self, max_age: Duration) -> bool {
        self.data_age().map(|age| age > max_age).unwrap_or(true)
    }

    /// Number of successful reads.
    pub fn success_count(&self) -> u64 {
        *self.success_count.lock_recover()
    }

    /// Number of failed reads.
    pub fn error_count(&self) -> u64 {
        *self.error_count.lock_recover()
    }

    /// Get a clone of the cache Arc for sharing with other threads (e.g. resource sentinel).
    pub fn cache_arc(&self) -> Arc<Mutex<Option<HardwareSnapshot>>> {
        self.cache.clone()
    }

    /// Last error message, if any.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock_recover().clone()
    }

    /// Returns `true` if the background thread has updated within `max_stale_secs`.
    ///
    /// Returns `true` if the thread has not started yet (heartbeat == 0),
    /// since the thread may simply be in its first collection cycle.
    pub fn is_alive(&self, max_stale_secs: u64) -> bool {
        let hb = self.heartbeat.load(Ordering::Acquire);
        if hb == 0 {
            return true; // Not yet started
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        now.saturating_sub(hb) < max_stale_secs * 1000
    }
}
