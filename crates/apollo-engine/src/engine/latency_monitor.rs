//! Perceptual Latency Monitor — composite score for UI responsiveness.
//!
//! Instead of direct HID event tracking (requires IOHIDManager + CFRunLoop,
//! fragile in root daemon context), this module combines existing signals
//! into a perceptual latency score:
//!
//!   1. Schedule jitter (from hw_predictor): high jitter = CPU contention
//!   2. WindowServer CPU%: high = compositing backlog, frame drops
//!   3. Foreground app CPU usage: very low = starved, very high = overloaded
//!   4. Context switch rate: high = scheduler thrashing
//!
//! Score interpretation (Card, Moran & Newell 1983):
//!   0.0–0.3: responsive (<100ms perceived latency)
//!   0.3–0.6: noticeable (100–300ms)
//!   0.6–0.8: sluggish (300ms–1s)
//!   0.8–1.0: broken (>1s)
//!
//! When score > 0.5, Apollo should immediately boost the foreground app
//! and throttle background noise more aggressively.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Minimum number of valid observations required for a measured assessment.
pub const LATENCY_MIN_SAMPLES: u64 = 3;

/// Context switches per second between two samples of the same counter.
///
/// The task counter is cumulative. Dividing it by process uptime keeps an old
/// burst, or a one-second-old process, looking like the rate the user feels
/// now. A missing interval, a non-positive interval, or a counter reset stays
/// absent. [`LATENCY_MIN_SAMPLES`] is unchanged.
pub fn switch_rate(
    previous_cumulative: u64,
    current_cumulative: u64,
    elapsed_secs: f64,
) -> Option<f64> {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 || current_cumulative < previous_cumulative
    {
        return None;
    }
    let rate = (current_cumulative - previous_cumulative) as f64 / elapsed_secs;
    rate.is_finite().then_some(rate)
}

#[derive(Default)]
pub struct ForegroundSwitchTracker {
    previous: Option<((u32, u64, u64), u64, Instant)>,
}

impl ForegroundSwitchTracker {
    pub fn observe(
        &mut self,
        pid: Option<u32>,
        sample: Option<(u64, u64, u64)>,
        now: Instant,
    ) -> Option<f64> {
        let previous = self.previous.take();
        let (sec, usec, counter) = sample?;
        let identity = (pid?, sec, usec);
        if identity.0 == 0 || sec == 0 || usec >= 1_000_000 {
            return None;
        }
        self.previous = Some((identity, counter, now));
        let (old, before, at) = previous?;
        let dt = now.checked_duration_since(at)?;
        if old != identity || dt > LATENCY_MAX_SAMPLE_AGE {
            return None;
        }
        switch_rate(before, counter, dt.as_secs_f64())
    }
}

/// Record one hardware-probe jitter observation.
///
/// A completed probe is a sample even when the measured jitter is zero.
/// `None` means the probe did not run and must not become a zero sample.
/// The minimum in [`LATENCY_MIN_SAMPLES`] is unchanged.
pub fn push_schedule_jitter_sample(
    samples: &mut VecDeque<u64>,
    probe_jitter_us: Option<u64>,
    capacity: usize,
) -> bool {
    let Some(jitter_us) = probe_jitter_us else {
        return false;
    };
    samples.push_back(jitter_us);
    let capacity = capacity.max(1);
    while samples.len() > capacity {
        samples.pop_front();
    }
    true
}
/// Maximum accepted age of the newest observation.
pub const LATENCY_MAX_SAMPLE_AGE: Duration = Duration::from_secs(15);

/// Per-process CPU and scheduler thresholds. These inputs use macOS-normalized
/// units and are independent of the number of physical cores.
const JITTER_NOMINAL_US: f64 = 50.0;
const JITTER_BAD_US: f64 = 2000.0;
const WS_CPU_NOMINAL: f64 = 15.0;
const WS_CPU_BAD: f64 = 60.0;
const CSW_NOMINAL: f64 = 500.0; // context switches/s
const CSW_BAD: f64 = 5000.0;

/// Input signals for latency estimation.
#[derive(Debug, Clone)]
pub struct LatencySignals {
    /// Schedule jitter in microseconds (from hw_predictor).
    pub jitter_us: f64,
    /// WindowServer CPU usage (0–100).
    pub windowserver_cpu: f64,
    /// Foreground app CPU usage (0–100). 0 if no foreground.
    pub foreground_cpu: f64,
    /// Foreground app context switches per second.
    pub foreground_csw_per_sec: f64,
    /// True if there is an active foreground app.
    pub has_foreground: bool,
}

/// Result of latency analysis.
#[derive(Debug, Clone)]
pub struct LatencyScore {
    /// Composite latency score [0.0, 1.0]. Higher = worse.
    pub score: f64,
    /// True if immediate foreground boost is recommended.
    pub needs_boost: bool,
    /// Human-readable category.
    pub category: LatencyCategory,
}

/// Evidence-aware health state for a perceptual latency observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyHealth {
    Healthy,
    Degraded,
    Broken,
    Unknown,
    InsufficientSamples,
}

impl LatencyHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Broken => "broken",
            Self::Unknown => "unknown",
            Self::InsufficientSamples => "insufficient-samples",
        }
    }
}

/// Optional inputs and evidence metadata for an honest latency assessment.
///
/// `sample_age` is the age of the newest scheduler observation. Missing input,
/// stale evidence, and non-finite values are not converted to numeric zero.
#[derive(Debug, Clone)]
pub struct LatencyObservation {
    pub jitter_us: Option<f64>,
    pub windowserver_cpu: Option<f64>,
    pub foreground_cpu: Option<f64>,
    pub foreground_csw_per_sec: Option<f64>,
    pub has_foreground: bool,
    pub sample_count: u64,
    pub sample_age: Option<Duration>,
}

/// Result of evidence-aware latency assessment.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyAssessment {
    /// Present only when all required evidence is sufficient and fresh.
    pub score: Option<f64>,
    /// Always false for unknown or insufficient evidence.
    pub needs_boost: bool,
    pub health: LatencyHealth,
}

impl LatencyAssessment {
    /// A score of zero is a measured responsive moment. Absence is the only
    /// unmeasured state.
    pub fn measured(&self) -> bool {
        self.score.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyCategory {
    /// <100ms perceived: no action needed.
    Responsive,
    /// 100–300ms: user notices slight delay.
    Noticeable,
    /// 300ms–1s: user perceives sluggishness.
    Sluggish,
    /// >1s: UI feels broken.
    Broken,
}

impl LatencyCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responsive => "responsive",
            Self::Noticeable => "noticeable",
            Self::Sluggish => "sluggish",
            Self::Broken => "broken",
        }
    }
}

/// Compute the perceptual latency score from available signals.
pub fn compute_latency(signals: &LatencySignals) -> LatencyScore {
    if !signals.has_foreground {
        return LatencyScore {
            score: 0.0,
            needs_boost: false,
            category: LatencyCategory::Responsive,
        };
    }

    // Normalize each signal to [0, 1].
    let jitter_norm = ((signals.jitter_us - JITTER_NOMINAL_US)
        / (JITTER_BAD_US - JITTER_NOMINAL_US))
        .clamp(0.0, 1.0);

    let ws_norm = ((signals.windowserver_cpu - WS_CPU_NOMINAL) / (WS_CPU_BAD - WS_CPU_NOMINAL))
        .clamp(0.0, 1.0);

    let csw_norm =
        ((signals.foreground_csw_per_sec - CSW_NOMINAL) / (CSW_BAD - CSW_NOMINAL)).clamp(0.0, 1.0);

    // Low foreground CPU is ambiguous: most GUI applications legitimately
    // sleep while waiting for input. Infer starvation only when the
    // foreground process itself shows contention. Compositor activity is
    // scored independently; it does not prove this process has runnable work.
    //
    // `jitter_us` is the `yield` delay of Apollo's hardware probe. Normal
    // preemption on this host is 100–2000µs, which saturates `JITTER_BAD_US`.
    // That is Apollo's scheduling cost, not a frame the user missed, so it
    // must not turn an idle foreground into `broken`.
    let runnable_pressure = csw_norm > 0.10;
    let fg_starved = if signals.foreground_cpu < 5.0 && runnable_pressure {
        (5.0 - signals.foreground_cpu) / 5.0
    } else {
        0.0
    };

    // Weighted composite:
    //   jitter: 32% — most direct signal of scheduler contention
    //   foreground starvation: 30% — most user-visible (app frozen/unresponsive)
    //   WindowServer: 25% — frame compositing backlog
    //   context switches: 13% — scheduler thrashing (least directly visible)
    let linear = jitter_norm * 0.32 + ws_norm * 0.25 + fg_starved * 0.30 + csw_norm * 0.13;

    // Starvation severity: when fg_starved > 0.8 (cpu < 1%), the app is
    // effectively frozen — this alone should trigger boost regardless of
    // other signals. Add an extra 0.25 for severe starvation.
    let starvation_severity = if fg_starved > 0.8 { 0.25 } else { 0.0 };

    // Synergy bonus: multiple elevated signals compound perceptual impact.
    // Two moderate problems feel worse than one bad problem (Card et al. 1983).
    // Count signals above 0.3 and add a bonus that scales with count.
    let elevated_count = [jitter_norm, ws_norm, fg_starved, csw_norm]
        .iter()
        .filter(|&&v| v > 0.3)
        .count();
    let synergy = if elevated_count >= 2 {
        0.12 * (elevated_count - 1) as f64
    } else {
        0.0
    };

    let score = (linear + starvation_severity + synergy).clamp(0.0, 1.0);

    let category = if score < 0.3 {
        LatencyCategory::Responsive
    } else if score < 0.6 {
        LatencyCategory::Noticeable
    } else if score < 0.8 {
        LatencyCategory::Sluggish
    } else {
        LatencyCategory::Broken
    };

    LatencyScore {
        score,
        // Boost threshold at 0.45: for 90-120fps consistency, we need to act
        // earlier than the Noticeable/Sluggish boundary. At 0.45 we catch
        // compound degradations (jitter + WS backlog) before they become visible.
        needs_boost: score > 0.45,
        category,
    }
}

/// Why an observation cannot be scored. `None` means the minimum and the
/// sensors are all present. The minimum in [`LATENCY_MIN_SAMPLES`] is unchanged.
pub fn latency_withhold_reason(observation: &LatencyObservation) -> Option<&'static str> {
    if !observation.has_foreground {
        return Some("no-foreground");
    }
    if observation.sample_count < LATENCY_MIN_SAMPLES {
        return Some("below-minimum");
    }
    match observation.sample_age {
        None => return Some("no-timestamp"),
        Some(age) if age > LATENCY_MAX_SAMPLE_AGE => return Some("stale"),
        Some(_) => {}
    }
    if observation.jitter_us.is_none() {
        return Some("no-jitter");
    }
    if observation.windowserver_cpu.is_none() {
        return Some("no-windowserver");
    }
    if observation.foreground_cpu.is_none() {
        return Some("no-foreground-cpu");
    }
    if observation.foreground_csw_per_sec.is_none() {
        return Some("no-context-switches");
    }
    let finite = [
        observation.jitter_us,
        observation.windowserver_cpu,
        observation.foreground_cpu,
        observation.foreground_csw_per_sec,
    ]
    .into_iter()
    .flatten()
    .all(|value| value.is_finite());
    if !finite {
        return Some("non-finite");
    }
    None
}

/// What this cycle contributed to the unchanged minimum of [`LATENCY_MIN_SAMPLES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencySampleDisposition {
    /// The hardware probe did not finish this cycle.
    ProbeAbsent,
    /// A probe was stored and the count is still under the minimum.
    Accumulating,
    /// The observation can be scored.
    Eligible,
    /// A completed probe cannot be scored. The reason is not "too few samples".
    Ineligible(&'static str),
}

pub fn latency_sample_disposition(
    probe_completed: bool,
    observation: &LatencyObservation,
) -> LatencySampleDisposition {
    if !probe_completed {
        return LatencySampleDisposition::ProbeAbsent;
    }
    match latency_withhold_reason(observation) {
        None => LatencySampleDisposition::Eligible,
        Some("below-minimum") => LatencySampleDisposition::Accumulating,
        Some(reason) => LatencySampleDisposition::Ineligible(reason),
    }
}

/// Assess perceptual latency only when the observation is complete and fresh.
///
/// This is additive to [`compute_latency`], which retains its legacy contract.
pub fn assess_latency(observation: &LatencyObservation) -> LatencyAssessment {
    if !observation.has_foreground {
        return unavailable_assessment(LatencyHealth::Unknown);
    }

    if observation.sample_count < LATENCY_MIN_SAMPLES {
        return unavailable_assessment(LatencyHealth::InsufficientSamples);
    }

    let Some(sample_age) = observation.sample_age else {
        return unavailable_assessment(LatencyHealth::Unknown);
    };
    if sample_age > LATENCY_MAX_SAMPLE_AGE {
        return unavailable_assessment(LatencyHealth::Unknown);
    }

    let (
        Some(jitter_us),
        Some(windowserver_cpu),
        Some(foreground_cpu),
        Some(foreground_csw_per_sec),
    ) = (
        observation.jitter_us,
        observation.windowserver_cpu,
        observation.foreground_cpu,
        observation.foreground_csw_per_sec,
    )
    else {
        return unavailable_assessment(LatencyHealth::Unknown);
    };

    if ![
        jitter_us,
        windowserver_cpu,
        foreground_cpu,
        foreground_csw_per_sec,
    ]
    .iter()
    .all(|value| value.is_finite())
    {
        return unavailable_assessment(LatencyHealth::Unknown);
    }

    let latency = compute_latency(&LatencySignals {
        jitter_us,
        windowserver_cpu,
        foreground_cpu,
        foreground_csw_per_sec,
        has_foreground: true,
    });
    let health = match latency.category {
        LatencyCategory::Responsive => LatencyHealth::Healthy,
        LatencyCategory::Noticeable | LatencyCategory::Sluggish => LatencyHealth::Degraded,
        LatencyCategory::Broken => LatencyHealth::Broken,
    };

    LatencyAssessment {
        score: Some(latency.score),
        needs_boost: latency.needs_boost,
        health,
    }
}

fn unavailable_assessment(health: LatencyHealth) -> LatencyAssessment {
    LatencyAssessment {
        score: None,
        needs_boost: false,
        health,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreground_intervals_require_the_same_lifetime_and_unbroken_observations() {
        let mut tracker = ForegroundSwitchTracker::default();
        let start = Instant::now();
        let mut read =
            |t, pid, counter| tracker.observe(Some(pid), counter, start + Duration::from_secs(t));
        assert_eq!(read(0, 81, Some((2, 4, 10))), None);
        assert_eq!(read(1, 81, Some((2, 4, 30))), Some(20.0));
        assert_eq!(read(2, 81, Some((2, 5, 9000))), None);
        assert_eq!(read(3, 82, Some((2, 5, 9500))), None);
        assert_eq!(read(4, 82, None), None);
        assert_eq!(read(5, 82, Some((2, 5, 9600))), None);
        assert_eq!(read(25, 82, Some((2, 5, 9700))), None);
        assert_eq!(read(26, 82, Some((2, 5, 9700))), Some(0.0));
        assert_eq!(read(27, 82, Some((2, 5, 0))), None);
    }

    fn nominal_signals() -> LatencySignals {
        LatencySignals {
            jitter_us: 30.0,
            windowserver_cpu: 10.0,
            foreground_cpu: 15.0,
            foreground_csw_per_sec: 200.0,
            has_foreground: true,
        }
    }

    #[test]
    fn a_responsive_zero_is_measured_and_a_missing_sensor_is_not() {
        let quiet = LatencyObservation {
            jitter_us: Some(30.0),
            windowserver_cpu: Some(10.0),
            foreground_cpu: Some(15.0),
            foreground_csw_per_sec: Some(200.0),
            has_foreground: true,
            sample_count: LATENCY_MIN_SAMPLES,
            sample_age: Some(Duration::from_millis(100)),
        };
        let assessment = assess_latency(&quiet);
        assert_eq!(assessment.score, Some(0.0));
        assert!(assessment.measured());
        assert_eq!(assessment.health, LatencyHealth::Healthy);
        assert!(!assessment.needs_boost);

        let mut missing = quiet;
        missing.foreground_cpu = None;
        let missing = assess_latency(&missing);
        assert!(missing.score.is_none());
        assert!(!missing.measured());
        assert_ne!(missing.health, LatencyHealth::Healthy);
    }

    #[test]
    fn nominal_is_responsive() {
        let score = compute_latency(&nominal_signals());
        assert_eq!(score.category, LatencyCategory::Responsive);
        assert!(!score.needs_boost);
        assert!(score.score < 0.3, "score {} should be < 0.3", score.score);
    }

    #[test]
    fn high_jitter_raises_score() {
        let mut signals = nominal_signals();
        signals.jitter_us = 3000.0; // Way above threshold
        let score = compute_latency(&signals);
        assert!(
            score.score > 0.3,
            "high jitter should raise score above 0.3: {}",
            score.score
        );
    }

    #[test]
    fn contended_starved_foreground_raises_score() {
        let mut signals = nominal_signals();
        signals.foreground_cpu = 0.5;
        // The foreground itself is being rescheduled, unlike the yield probe.
        signals.foreground_csw_per_sec = 2_000.0;
        let score = compute_latency(&signals);
        assert!(
            score.score > 0.1,
            "starved foreground should raise score: {}",
            score.score
        );
    }

    #[test]
    fn recent_switch_delta_is_not_the_lifetime_counter() {
        let current = 4_000_000_u64;
        let rate = switch_rate(current - 20, current, 1.0).expect("one quiet second");
        assert!((rate - 20.0).abs() < 1e-9);
        let lifetime = current as f64 / 7_200.0;
        assert!(rate < lifetime);
        assert!(switch_rate(current, current - 1, 1.0).is_none());
        assert!(switch_rate(current - 20, current, 0.0).is_none());
    }

    #[test]
    fn quiet_recent_switches_keep_idle_probe_jitter_out_of_broken() {
        let mut quiet = nominal_signals();
        quiet.foreground_cpu = 0.5;
        quiet.jitter_us = 2_000.0;
        quiet.foreground_csw_per_sec = switch_rate(4_000_000 - 20, 4_000_000, 1.0).unwrap();
        assert_ne!(compute_latency(&quiet).category, LatencyCategory::Broken);

        let mut lifetime_as_rate = quiet;
        lifetime_as_rate.foreground_csw_per_sec = 8_000.0;
        assert_eq!(
            compute_latency(&lifetime_as_rate).category,
            LatencyCategory::Broken
        );
        assert_eq!(LATENCY_MIN_SAMPLES, 3);
    }

    #[test]
    fn idle_foreground_plus_probe_jitter_is_not_a_broken_experience() {
        let mut signals = nominal_signals();
        signals.foreground_cpu = 0.5;
        signals.jitter_us = 2_000.0;
        let score = compute_latency(&signals);
        assert_ne!(score.category, LatencyCategory::Broken);
        assert!(
            score.score < 0.8,
            "probe jitter must not read as a broken UI: {}",
            score.score
        );
    }

    #[test]
    fn combined_stress_is_sluggish_or_broken() {
        let signals = LatencySignals {
            jitter_us: 5000.0,
            windowserver_cpu: 70.0,
            foreground_cpu: 0.5,
            foreground_csw_per_sec: 8000.0,
            has_foreground: true,
        };
        let score = compute_latency(&signals);
        assert!(
            score.category == LatencyCategory::Sluggish
                || score.category == LatencyCategory::Broken,
            "combined stress should be sluggish or broken: {:?} ({})",
            score.category,
            score.score,
        );
        assert!(score.needs_boost);
        assert!(score.needs_boost);
    }

    #[test]
    fn no_foreground_is_responsive() {
        let mut signals = nominal_signals();
        signals.has_foreground = false;
        let score = compute_latency(&signals);
        assert_eq!(score.category, LatencyCategory::Responsive);
        assert!(!score.needs_boost);
    }

    #[test]
    fn quiet_foreground_is_not_mistaken_for_cpu_starvation() {
        let signals = LatencySignals {
            jitter_us: 0.0,
            windowserver_cpu: 44.0,
            foreground_cpu: 0.7,
            foreground_csw_per_sec: 120.0,
            has_foreground: true,
        };

        let score = compute_latency(&signals);

        assert!(!score.needs_boost);
        assert_ne!(score.category, LatencyCategory::Sluggish);
        assert_ne!(score.category, LatencyCategory::Broken);
    }

    #[test]
    fn compositor_load_alone_does_not_make_quiet_foreground_starved() {
        for windowserver_cpu in [15.0, 44.0, 60.0, 100.0] {
            let signals = LatencySignals {
                jitter_us: 0.0,
                windowserver_cpu,
                foreground_cpu: 0.7,
                foreground_csw_per_sec: 120.0,
                has_foreground: true,
            };
            let score = compute_latency(&signals);
            assert!(!score.needs_boost, "WindowServer CPU: {windowserver_cpu}");
            assert!(score.score <= 0.25);
        }
    }

    #[test]
    fn fresh_assessment_distinguishes_compositor_load_from_foreground_contention() {
        let mut observation = fresh_observation();
        observation.jitter_us = Some(0.0);
        observation.windowserver_cpu = Some(44.0);
        observation.foreground_cpu = Some(0.7);
        observation.foreground_csw_per_sec = Some(120.0);
        let quiet = assess_latency(&observation);
        assert_eq!(quiet.health, LatencyHealth::Healthy);
        assert!(!quiet.needs_boost);

        observation.windowserver_cpu = Some(10.0);
        observation.foreground_csw_per_sec = Some(2_000.0);
        assert!(assess_latency(&observation).needs_boost);
    }

    fn fresh_observation() -> LatencyObservation {
        LatencyObservation {
            jitter_us: Some(30.0),
            windowserver_cpu: Some(10.0),
            foreground_cpu: Some(15.0),
            foreground_csw_per_sec: Some(200.0),
            has_foreground: true,
            sample_count: LATENCY_MIN_SAMPLES,
            sample_age: Some(Duration::from_secs(1)),
        }
    }

    #[test]
    fn withhold_names_the_gap_without_lowering_the_minimum() {
        let mut observation = fresh_observation();
        assert_eq!(latency_withhold_reason(&observation), None);
        assert_eq!(LATENCY_MIN_SAMPLES, 3);

        observation.sample_count = 2;
        assert_eq!(latency_withhold_reason(&observation), Some("below-minimum"));
        assert_eq!(
            assess_latency(&observation).health,
            LatencyHealth::InsufficientSamples
        );

        observation.sample_count = LATENCY_MIN_SAMPLES;
        observation.foreground_csw_per_sec = None;
        assert_eq!(
            latency_withhold_reason(&observation),
            Some("no-context-switches")
        );
        assert_eq!(assess_latency(&observation).health, LatencyHealth::Unknown);

        observation.foreground_csw_per_sec = Some(200.0);
        observation.sample_age = Some(Duration::from_secs(16));
        assert_eq!(latency_withhold_reason(&observation), Some("stale"));
        assert_eq!(assess_latency(&observation).health, LatencyHealth::Unknown);

        observation.has_foreground = false;
        assert_eq!(latency_withhold_reason(&observation), Some("no-foreground"));
    }

    #[test]
    fn sample_disposition_names_a_missing_probe_without_lowering_the_minimum() {
        let ready = fresh_observation();
        assert_eq!(LATENCY_MIN_SAMPLES, 3);
        assert_eq!(
            latency_sample_disposition(false, &ready),
            LatencySampleDisposition::ProbeAbsent
        );
        let mut accumulating = ready.clone();
        accumulating.sample_count = 2;
        assert_eq!(
            latency_sample_disposition(true, &accumulating),
            LatencySampleDisposition::Accumulating
        );
        assert_eq!(
            latency_sample_disposition(true, &ready),
            LatencySampleDisposition::Eligible
        );
        let mut missing = ready.clone();
        missing.foreground_csw_per_sec = None;
        assert_eq!(
            latency_sample_disposition(true, &missing),
            LatencySampleDisposition::Ineligible("no-context-switches")
        );
    }

    #[test]
    fn zero_samples_are_insufficient() {
        let mut observation = fresh_observation();
        observation.sample_count = 0;
        observation.sample_age = None;

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::InsufficientSamples);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn a_measured_zero_jitter_counts_toward_the_unchanged_minimum() {
        let mut samples = VecDeque::new();
        assert!(!push_schedule_jitter_sample(&mut samples, None, 120));
        assert!(samples.is_empty());
        assert!(push_schedule_jitter_sample(&mut samples, Some(0), 120));
        assert!(push_schedule_jitter_sample(&mut samples, Some(0), 120));
        assert_eq!(samples.len() as u64, LATENCY_MIN_SAMPLES - 1);
        let mut short = fresh_observation();
        short.jitter_us = Some(0.0);
        short.sample_count = samples.len() as u64;
        assert_eq!(
            assess_latency(&short).health,
            LatencyHealth::InsufficientSamples
        );

        assert!(push_schedule_jitter_sample(&mut samples, Some(0), 120));
        assert_eq!(samples.len() as u64, LATENCY_MIN_SAMPLES);
        let mut ready = fresh_observation();
        ready.jitter_us = Some(0.0);
        ready.sample_count = samples.len() as u64;
        let assessment = assess_latency(&ready);
        assert_ne!(assessment.health, LatencyHealth::InsufficientSamples);
        assert!(assessment.score.is_some());
    }

    #[test]
    fn one_sample_is_insufficient() {
        let mut observation = fresh_observation();
        observation.sample_count = 1;

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::InsufficientSamples);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn three_fresh_samples_are_healthy() {
        let assessment = assess_latency(&fresh_observation());

        assert_eq!(assessment.health, LatencyHealth::Healthy);
        assert!(assessment.score.is_some());
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn noticeable_or_sluggish_score_is_degraded() {
        let mut observation = fresh_observation();
        observation.jitter_us = Some(3000.0);

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Degraded);
        assert!(assessment.score.is_some());
    }

    #[test]
    fn broken_score_is_broken() {
        let observation = LatencyObservation {
            jitter_us: Some(5000.0),
            windowserver_cpu: Some(70.0),
            foreground_cpu: Some(0.5),
            foreground_csw_per_sec: Some(8000.0),
            has_foreground: true,
            sample_count: LATENCY_MIN_SAMPLES,
            sample_age: Some(Duration::from_secs(1)),
        };

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Broken);
        assert_eq!(assessment.score, Some(1.0));
        assert!(assessment.needs_boost);
    }

    #[test]
    fn no_foreground_is_unknown_for_observation_assessment() {
        let mut observation = fresh_observation();
        observation.has_foreground = false;

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Unknown);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn partial_observation_is_unknown() {
        let mut observation = fresh_observation();
        observation.foreground_cpu = None;

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Unknown);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn stale_observation_is_unknown() {
        let mut observation = fresh_observation();
        observation.sample_age = Some(LATENCY_MAX_SAMPLE_AGE + Duration::from_millis(1));

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Unknown);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn non_finite_observation_is_unknown() {
        let mut observation = fresh_observation();
        observation.jitter_us = Some(f64::INFINITY);

        let assessment = assess_latency(&observation);

        assert_eq!(assessment.health, LatencyHealth::Unknown);
        assert_eq!(assessment.score, None);
        assert!(!assessment.needs_boost);
    }

    #[test]
    fn production_regression_stale_jitter_or_absent_cpu_never_boosts() {
        let stale = LatencyObservation {
            jitter_us: Some(5000.0),
            windowserver_cpu: Some(70.0),
            foreground_cpu: Some(0.5),
            foreground_csw_per_sec: Some(8000.0),
            has_foreground: true,
            sample_count: 120,
            sample_age: Some(Duration::from_secs(60)),
        };
        let stale_assessment = assess_latency(&stale);

        assert_eq!(stale_assessment.health, LatencyHealth::Unknown);
        assert_eq!(stale_assessment.score, None);
        assert!(!stale_assessment.needs_boost);

        let fresh_but_partial = LatencyObservation {
            foreground_cpu: None,
            sample_age: Some(Duration::from_secs(1)),
            ..stale
        };
        let partial_assessment = assess_latency(&fresh_but_partial);

        assert_eq!(partial_assessment.health, LatencyHealth::Unknown);
        assert_eq!(partial_assessment.score, None);
        assert!(!partial_assessment.needs_boost);
    }
}
