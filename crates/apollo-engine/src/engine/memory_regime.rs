//! Capacity-normalized Apple Silicon memory evidence.
//!
//! This module is pure: it performs no I/O and emits no actions. Callers feed
//! one observation per background-collector generation and reuse the result on
//! faster daemon cycles.

use std::time::{Duration, Instant};

const GIB: u64 = 1024 * 1024 * 1024;
const MIN_PHYSICAL_MEMORY_BYTES: u64 = GIB;
const MAX_PHYSICAL_MEMORY_BYTES: u64 = 1024 * GIB;
const MIN_PAGE_SIZE_BYTES: u64 = 4 * 1024;
const MAX_PAGE_SIZE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityConfidence {
    Observed,
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryCapabilities {
    pub physical_memory_bytes: u64,
    pub page_size_bytes: u64,
    pub memory_confidence: CapabilityConfidence,
    pub page_size_confidence: CapabilityConfidence,
    /// Bytes per second of refault traffic this host can service before the
    /// cost starts landing on the user as stall. `None` means unknown, and an
    /// unknown reference yields no saturation at all rather than a zero.
    ///
    /// This is the denominator that makes the rate half of the evidence
    /// comparable across hosts. RAM is the wrong denominator for it: a
    /// decompression costs CPU time on the faulting thread whether the machine
    /// has 8 GiB or 64 GiB.
    ///
    /// ponytail: the ceiling is a *reference*, not a measurement. Callers seed
    /// it from `HARD_REFAULT_GUARD_BPS`, the value already used in production
    /// by `adaptive_overhead` and `adaptive_stutter`. Upgrade path: time a
    /// bounded decompression probe at startup and store the observed rate,
    /// which is why this is a capability field and not a constant.
    pub fault_throughput_reference_bytes_per_second: Option<u64>,
}

impl MemoryCapabilities {
    pub fn new(physical_memory_bytes: u64, page_size_bytes: u64) -> Option<Self> {
        if !(MIN_PHYSICAL_MEMORY_BYTES..=MAX_PHYSICAL_MEMORY_BYTES).contains(&physical_memory_bytes)
            || !(MIN_PAGE_SIZE_BYTES..=MAX_PAGE_SIZE_BYTES).contains(&page_size_bytes)
            || !page_size_bytes.is_power_of_two()
        {
            return None;
        }
        Some(Self {
            physical_memory_bytes,
            page_size_bytes,
            memory_confidence: CapabilityConfidence::Observed,
            page_size_confidence: CapabilityConfidence::Observed,
            fault_throughput_reference_bytes_per_second: None,
        })
    }

    pub fn apple_silicon_fallback() -> Self {
        Self {
            physical_memory_bytes: 8 * GIB,
            page_size_bytes: 16 * 1024,
            memory_confidence: CapabilityConfidence::Fallback,
            page_size_confidence: CapabilityConfidence::Fallback,
            fault_throughput_reference_bytes_per_second: None,
        }
    }

    pub fn from_partial(physical_memory_bytes: Option<u64>, page_size_bytes: Option<u64>) -> Self {
        let fallback = Self::apple_silicon_fallback();
        let (physical_memory_bytes, memory_confidence) = physical_memory_bytes
            .filter(|value| (MIN_PHYSICAL_MEMORY_BYTES..=MAX_PHYSICAL_MEMORY_BYTES).contains(value))
            .map(|value| (value, CapabilityConfidence::Observed))
            .unwrap_or((
                fallback.physical_memory_bytes,
                CapabilityConfidence::Fallback,
            ));
        let (page_size_bytes, page_size_confidence) = page_size_bytes
            .filter(|value| {
                (MIN_PAGE_SIZE_BYTES..=MAX_PAGE_SIZE_BYTES).contains(value)
                    && value.is_power_of_two()
            })
            .map(|value| (value, CapabilityConfidence::Observed))
            .unwrap_or((fallback.page_size_bytes, CapabilityConfidence::Fallback));

        Self {
            physical_memory_bytes,
            page_size_bytes,
            memory_confidence,
            page_size_confidence,
            fault_throughput_reference_bytes_per_second: None,
        }
    }

    /// Seed the refault-throughput reference. A zero or non-representable
    /// value clears it rather than producing a division that means nothing.
    pub fn with_fault_throughput_reference(mut self, bytes_per_second: u64) -> Self {
        self.fault_throughput_reference_bytes_per_second =
            (bytes_per_second > 0).then_some(bytes_per_second);
        self
    }

    pub fn with_observed_page_size(self, page_size_bytes: u64) -> Self {
        Self::new(self.physical_memory_bytes, page_size_bytes)
            .map(|mut capabilities| {
                capabilities.memory_confidence = self.memory_confidence;
                capabilities.fault_throughput_reference_bytes_per_second =
                    self.fault_throughput_reference_bytes_per_second;
                capabilities
            })
            .unwrap_or(self)
    }
}

#[derive(Debug, Clone)]
pub struct MemoryObservation {
    pub generation: u64,
    pub observed_at: Instant,
    pub pressure: f64,
    pub pressure_velocity_per_second: f64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_source_valid: bool,
    pub swap_delta_bytes_per_second: f64,
    pub compressions_per_second: f64,
    pub decompressions_per_second: f64,
    pub purges_per_second: f64,
    pub swapouts_per_second: f64,
    /// Pages per second the machine had already released and had to fetch
    /// back: page-ins + swap-ins + decompressions. Already computed by the
    /// collector as `VmRate::refaults_per_sec`; this is the same number, not
    /// a new kernel read.
    pub refaults_per_second: f64,
    pub page_size_bytes: u64,
    pub vm_source_valid: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedMemoryState {
    pub generation: u64,
    pub observed_at: Instant,
    pub sample_age: Duration,
    pub valid: bool,
    pub confidence: f64,
    pub pressure: f64,
    pub pressure_velocity_per_second: f64,
    pub swap_fraction_of_ram: f64,
    pub dynamic_swap_fraction: Option<f64>,
    pub swap_growth_fraction_per_minute: f64,
    pub compression_fraction_per_second: f64,
    pub reclaim_fraction_per_second: f64,
    pub swapout_fraction_per_second: f64,
    /// Fraction of physical memory refaulted per second — how fast the working
    /// set is churning. Scales with capacity, like every other fraction here.
    pub refault_fraction_per_second: f64,
    /// Refault bytes/sec against the host's throughput reference, clamped to
    /// `[0, 1]`. `None` when no reference is known: absence of a denominator
    /// is not evidence of quiet.
    pub vm_work_saturation: Option<f64>,
}

pub struct MemoryNormalizer;

impl MemoryNormalizer {
    pub const MAX_SAMPLE_AGE: Duration = Duration::from_secs(2);

    pub fn normalize(
        capabilities: &MemoryCapabilities,
        observation: &MemoryObservation,
        now: Instant,
    ) -> NormalizedMemoryState {
        let timestamp_ordered = now
            .checked_duration_since(observation.observed_at)
            .is_some();
        let sample_age = now.saturating_duration_since(observation.observed_at);
        let memory_capacity_valid = (MIN_PHYSICAL_MEMORY_BYTES..=MAX_PHYSICAL_MEMORY_BYTES)
            .contains(&capabilities.physical_memory_bytes);
        let page_size_valid = (MIN_PAGE_SIZE_BYTES..=MAX_PAGE_SIZE_BYTES)
            .contains(&observation.page_size_bytes)
            && observation.page_size_bytes.is_power_of_two();
        let finite = [
            observation.pressure,
            observation.pressure_velocity_per_second,
            observation.swap_delta_bytes_per_second,
            observation.compressions_per_second,
            observation.decompressions_per_second,
            observation.purges_per_second,
            observation.swapouts_per_second,
            observation.refaults_per_second,
        ]
        .into_iter()
        .all(f64::is_finite);
        let non_negative_rates = observation.compressions_per_second >= 0.0
            && observation.decompressions_per_second >= 0.0
            && observation.purges_per_second >= 0.0
            && observation.swapouts_per_second >= 0.0
            && observation.refaults_per_second >= 0.0;
        let ram = if memory_capacity_valid {
            capabilities.physical_memory_bytes as f64
        } else {
            1.0
        };
        let page = if page_size_valid {
            observation.page_size_bytes as f64
        } else {
            1.0
        };
        let swap_fraction_of_ram = observation.swap_used_bytes as f64 / ram;
        let dynamic_swap_fraction = (observation.swap_total_bytes > 0)
            .then(|| observation.swap_used_bytes as f64 / observation.swap_total_bytes as f64);
        let swap_growth_fraction_per_minute = observation.swap_delta_bytes_per_second / ram * 60.0;
        let compression_fraction_per_second = observation.compressions_per_second * page / ram;
        let reclaim_fraction_per_second =
            (observation.decompressions_per_second + observation.purges_per_second) * page / ram;
        let swapout_fraction_per_second = observation.swapouts_per_second * page / ram;
        let refault_fraction_per_second = observation.refaults_per_second * page / ram;
        let refault_bytes_per_second = observation.refaults_per_second * page;
        let derived_finite = [
            swap_fraction_of_ram,
            swap_growth_fraction_per_minute,
            compression_fraction_per_second,
            reclaim_fraction_per_second,
            swapout_fraction_per_second,
            refault_fraction_per_second,
        ]
        .into_iter()
        .all(f64::is_finite)
            && dynamic_swap_fraction.is_none_or(f64::is_finite);
        let valid = finite
            && derived_finite
            && non_negative_rates
            && observation.vm_source_valid
            && observation.swap_source_valid
            && memory_capacity_valid
            && page_size_valid
            && timestamp_ordered
            && observation.pressure >= 0.0
            && observation.pressure <= 1.0
            && sample_age <= Self::MAX_SAMPLE_AGE;

        let confidence = if capabilities.memory_confidence == CapabilityConfidence::Observed
            && capabilities.page_size_confidence == CapabilityConfidence::Observed
            && observation.page_size_bytes == capabilities.page_size_bytes
        {
            1.0
        } else {
            0.5
        };

        NormalizedMemoryState {
            generation: observation.generation,
            observed_at: observation.observed_at,
            sample_age,
            valid,
            confidence: if valid { confidence } else { 0.0 },
            pressure: if observation.pressure.is_finite() {
                observation.pressure.clamp(0.0, 1.0)
            } else {
                0.0
            },
            pressure_velocity_per_second: finite_or_zero(observation.pressure_velocity_per_second),
            swap_fraction_of_ram: finite_or_zero(swap_fraction_of_ram).max(0.0),
            dynamic_swap_fraction: dynamic_swap_fraction
                .map(|value| finite_or_zero(value).max(0.0)),
            swap_growth_fraction_per_minute: finite_or_zero(swap_growth_fraction_per_minute),
            compression_fraction_per_second: finite_or_zero(compression_fraction_per_second),
            reclaim_fraction_per_second: finite_or_zero(reclaim_fraction_per_second),
            swapout_fraction_per_second: finite_or_zero(swapout_fraction_per_second),
            refault_fraction_per_second: finite_or_zero(refault_fraction_per_second).max(0.0),
            // Only a valid sample with a known reference produces a saturation.
            // Every other path yields `None`, which consumers must not read as
            // zero — that is the whole point of the Option.
            vm_work_saturation: capabilities
                .fault_throughput_reference_bytes_per_second
                .filter(|_| valid)
                .and_then(|reference| {
                    let ceiling = reference as f64;
                    (ceiling > 0.0 && refault_bytes_per_second.is_finite())
                        .then(|| (refault_bytes_per_second / ceiling).clamp(0.0, 1.0))
                }),
        }
    }
}

/// Escalation order, so the two axes can be compared without either being
/// privileged. `Recovering` outranks `Calm` only in the sense that it is a
/// deliberate hold-down; it must never outrank live contention.
fn severity(regime: MemoryRegime) -> u8 {
    match regime {
        MemoryRegime::Unknown => 0,
        MemoryRegime::Calm => 1,
        MemoryRegime::Recovering => 2,
        MemoryRegime::Building => 3,
        MemoryRegime::Contended => 4,
        MemoryRegime::Crisis => 5,
    }
}

#[inline]
fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryRegime {
    Unknown,
    Calm,
    Building,
    Contended,
    Crisis,
    Recovering,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRegimeEvidence {
    pub regime: MemoryRegime,
    pub generation: u64,
    pub confidence: f64,
    pub normalized_score: f64,
    pub swap_fraction_of_ram: f64,
    pub swap_growth_fraction_per_minute: f64,
    pub adverse_flow: bool,
    pub sustained: bool,
    /// The rate reading behind this evidence, `None` when the host offers no
    /// throughput reference. Carried so consumers can tell "quiet" from
    /// "unmeasurable" without re-deriving it.
    pub vm_work_saturation: Option<f64>,
}

impl Default for MemoryRegimeEvidence {
    fn default() -> Self {
        Self {
            regime: MemoryRegime::Unknown,
            generation: 0,
            confidence: 0.0,
            normalized_score: 0.0,
            swap_fraction_of_ram: 0.0,
            swap_growth_fraction_per_minute: 0.0,
            adverse_flow: false,
            sustained: false,
            vm_work_saturation: None,
        }
    }
}

impl MemoryRegimeEvidence {
    pub fn physically_correlated_crisis(&self) -> bool {
        self.regime == MemoryRegime::Crisis
            && self.sustained
            && self.adverse_flow
            && self.confidence > 0.0
    }
}

#[derive(Debug, Clone)]
pub struct MemoryRegimePolicy {
    pub building_growth_fraction_per_minute: f64,
    pub strong_growth_fraction_per_minute: f64,
    pub draining_fraction_per_minute: f64,
    pub contended_pressure: f64,
    pub crisis_pressure: f64,
    pub recovery_pressure: f64,
    pub swap_envelope_fraction_of_ram: f64,
    pub compression_flow_fraction_per_second: f64,
    /// Rate-side counterparts of `contended_pressure` / `crisis_pressure`,
    /// expressed as a fraction of the host's refault throughput reference.
    ///
    /// Fitted to one operator-labelled episode, 2026-08-23 on the development
    /// host, an Android emulator plus a cold release build:
    ///
    /// ```text
    ///   heavy load, no stutter reported   vm_work_saturation peaked 0.409
    ///   at the reported stutter           1.000 raw, ~0.59-1.00 smoothed
    /// ```
    ///
    /// 0.50 falls in that gap. It is not an inherited constant any more, but
    /// it rests on **one** labelled episode from **one** host: N=1 separates
    /// these two readings and nothing more. It agrees with
    /// `HARD_REFAULT_GUARD_BPS` — the 384 MiB/s at which `adaptive_overhead`
    /// and `adaptive_stutter` already consider this machine guarded, which is
    /// where crisis sits — and that agreement is corroboration, not a second
    /// measurement.
    ///
    /// ponytail: widen before trusting. More labelled episodes, and at least
    /// one host that is not this one, would turn a separation into a
    /// threshold. Capture with `~/.apollo-audit/memory-episode-capture.py`;
    /// its ENTER marker is what produces the label.
    pub contended_vm_saturation: f64,
    pub crisis_vm_saturation: f64,
    /// Time constant for smoothing the rate axis before it is thresholded.
    ///
    /// Refault traffic is bursty in a way pressure is not. Captured on the
    /// development host 2026-08-23 under an Android emulator plus a cold
    /// release build, consecutive one-second readings of `vm_work_saturation`:
    ///
    /// ```text
    /// 0.935  1.000  0.008  0.186  0.373  0.075  1.000
    /// ```
    ///
    /// One sample read 140010 pages/s, the next 198. Fed straight into the
    /// dwell machinery the candidate regime changed almost every sample,
    /// `candidate_since` reset each time, and `sustained` never accumulated —
    /// the detector reported `calm` with saturation pegged at 1.000 while the
    /// operator was reporting a stutter. The level axis needs no equivalent
    /// because pressure is already smoothed upstream by the collector and the
    /// Kalman filter; the rate axis has to smooth its own.
    ///
    /// 5 s holds the average of a burst train across its gaps while still
    /// decaying a lone spike well below the contention threshold.
    pub vm_saturation_tau: Duration,
    /// Fraction of an escalation threshold at which the rate axis *releases*.
    ///
    /// The level axis has had hysteresis all along — `recovery_pressure` sits
    /// well below `contended_pressure` — because a signal that oscillates
    /// across a single threshold flips the candidate regime on every sample
    /// and `sustained` never accumulates. Smoothing alone was not enough here:
    /// the captured burst train averages 0.59 against a 0.50 gate, which is
    /// above it but not clear of it, and the detector still reported `calm`.
    pub vm_saturation_release_ratio: f64,
    /// Pressure at which the level axis escalates on its own, with no flow to
    /// corroborate it, once it has been held for `stuck_dwell`.
    ///
    /// Every other path here needs something to be *moving*. That is right for
    /// a machine still getting worse and wrong for one that has already
    /// arrived: observed 2026-08-23 at `memory_pressure` 1.000 with swap at
    /// 3965 MB, the compressor holding 20.7%, `swap_delta_bps` 0.0 and 462
    /// refaults/s — 264 consecutive cycles of it, reported as `calm`. Nothing
    /// was getting worse because there was nothing left to give.
    ///
    /// Set above `crisis_pressure` so it cannot undercut the corroborated
    /// paths, and paired with a dwell long enough that an ordinary excursion
    /// does not qualify.
    pub stuck_pressure: f64,
    pub stuck_dwell: Duration,
    pub building_dwell: Duration,
    pub contended_dwell: Duration,
    pub crisis_dwell: Duration,
    pub recovery_dwell: Duration,
}

impl Default for MemoryRegimePolicy {
    fn default() -> Self {
        Self {
            building_growth_fraction_per_minute: 0.001,
            strong_growth_fraction_per_minute: 0.005,
            draining_fraction_per_minute: -0.001,
            contended_pressure: 0.65,
            crisis_pressure: 0.82,
            recovery_pressure: 0.60,
            swap_envelope_fraction_of_ram: 0.50,
            compression_flow_fraction_per_second: 0.000_01,
            contended_vm_saturation: 0.50,
            crisis_vm_saturation: 1.00,
            vm_saturation_tau: Duration::from_secs(5),
            vm_saturation_release_ratio: 0.70,
            stuck_pressure: 0.90,
            stuck_dwell: Duration::from_secs(15),
            building_dwell: Duration::from_secs(2),
            contended_dwell: Duration::from_secs(2),
            crisis_dwell: Duration::from_secs(3),
            recovery_dwell: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MemoryRegimeDetector {
    policy: MemoryRegimePolicy,
    regime: MemoryRegime,
    candidate: MemoryRegime,
    candidate_since: Option<Instant>,
    last_generation: Option<u64>,
    last_evidence: MemoryRegimeEvidence,
    accepted_samples: u64,
    /// Elapsed-time-aware EMA of `vm_work_saturation`, and when it last moved.
    /// `None` until a valid sample with a throughput reference arrives, so an
    /// unmeasurable rate stays unmeasurable rather than decaying toward zero.
    vm_saturation_ema: Option<f64>,
    vm_saturation_at: Option<Instant>,
    /// Whether the rate axis is currently escalated, so it can be held there
    /// by the lower release threshold rather than dropped by one dip.
    rate_elevated: bool,
}

impl Default for MemoryRegimeDetector {
    fn default() -> Self {
        Self::new(MemoryRegimePolicy::default())
    }
}

impl MemoryRegimeDetector {
    pub fn new(policy: MemoryRegimePolicy) -> Self {
        Self {
            policy,
            regime: MemoryRegime::Unknown,
            candidate: MemoryRegime::Unknown,
            candidate_since: None,
            last_generation: None,
            last_evidence: MemoryRegimeEvidence::default(),
            accepted_samples: 0,
            vm_saturation_ema: None,
            vm_saturation_at: None,
            rate_elevated: false,
        }
    }

    pub fn accepted_samples(&self) -> u64 {
        self.accepted_samples
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.policy.clone());
    }

    pub fn update(&mut self, state: &NormalizedMemoryState, now: Instant) -> MemoryRegimeEvidence {
        if !state.valid {
            self.last_generation = Some(state.generation);
            self.regime = MemoryRegime::Unknown;
            self.candidate = MemoryRegime::Unknown;
            self.candidate_since = None;
            self.last_evidence = MemoryRegimeEvidence {
                generation: state.generation,
                ..MemoryRegimeEvidence::default()
            };
            return self.last_evidence.clone();
        }
        if self.last_generation == Some(state.generation) {
            return self.last_evidence.clone();
        }
        self.last_generation = Some(state.generation);
        self.accepted_samples = self.accepted_samples.saturating_add(1);

        let compression_net =
            state.compression_fraction_per_second - state.reclaim_fraction_per_second;
        let adverse_flow = state.swap_growth_fraction_per_minute
            >= self.policy.building_growth_fraction_per_minute
            || state.swapout_fraction_per_second > 0.0
            || compression_net >= self.policy.compression_flow_fraction_per_second;
        let strong_flow = state.swap_growth_fraction_per_minute
            >= self.policy.strong_growth_fraction_per_minute
            || state.swapout_fraction_per_second > 0.0
            // Swap is not the only way a machine can be in adverse flow. On a
            // host that absorbs demand into the compressor there is no swap to
            // grow, and this was the term that made the level path unreachable.
            || state
                .vm_work_saturation
                .is_some_and(|s| s >= self.policy.crisis_vm_saturation);
        let exhausted_envelope = state.swap_fraction_of_ram
            >= self.policy.swap_envelope_fraction_of_ram
            && state.pressure >= self.policy.recovery_pressure;

        // ── The rate axis ────────────────────────────────────────────────
        // `None` means the host offers no throughput reference, and an unknown
        // denominator must never escalate — the same fail-closed rule the
        // level axis follows for an invalid sample.
        //
        // Smoothed before thresholding: see `vm_saturation_tau`. The raw
        // reading stays on `NormalizedMemoryState` for telemetry; what drives
        // a decision is the average, because a single fault burst is not a
        // regime and a gap between bursts is not recovery.
        let saturation = match state.vm_work_saturation {
            Some(raw) => {
                let dt = self
                    .vm_saturation_at
                    .map(|prev| now.saturating_duration_since(prev))
                    .unwrap_or(Duration::ZERO);
                let tau = self.policy.vm_saturation_tau.as_secs_f64().max(1e-3);
                // Elapsed-time-aware, so a collector gap or a long sleep
                // decays the average by real time rather than by sample count.
                let alpha = if dt.is_zero() {
                    1.0
                } else {
                    1.0 - (-dt.as_secs_f64() / tau).exp()
                };
                let smoothed = match self.vm_saturation_ema {
                    Some(prev) => prev + alpha * (raw - prev),
                    None => raw,
                };
                let smoothed = if smoothed.is_finite() {
                    smoothed.clamp(0.0, 1.0)
                } else {
                    raw
                };
                self.vm_saturation_ema = Some(smoothed);
                self.vm_saturation_at = Some(now);
                Some(smoothed)
            }
            None => {
                // Unmeasurable stays unmeasurable; do not let the average
                // coast on a value the host can no longer produce.
                self.vm_saturation_ema = None;
                self.vm_saturation_at = None;
                None
            }
        };
        let release = self.policy.vm_saturation_release_ratio.clamp(0.0, 1.0);
        let (crisis_gate, contended_gate) = if self.rate_elevated {
            (
                self.policy.crisis_vm_saturation * release,
                self.policy.contended_vm_saturation * release,
            )
        } else {
            (
                self.policy.crisis_vm_saturation,
                self.policy.contended_vm_saturation,
            )
        };
        let rate_target = match saturation {
            Some(s) if s >= crisis_gate => MemoryRegime::Crisis,
            Some(s) if s >= contended_gate => MemoryRegime::Contended,
            _ => MemoryRegime::Calm,
        };
        self.rate_elevated = matches!(rate_target, MemoryRegime::Contended | MemoryRegime::Crisis);

        let level_target = if (state.pressure >= self.policy.crisis_pressure && strong_flow)
            || exhausted_envelope
        {
            MemoryRegime::Crisis
        } else if state.pressure >= self.policy.contended_pressure && adverse_flow {
            MemoryRegime::Contended
        } else if adverse_flow || state.pressure_velocity_per_second > 0.005 {
            MemoryRegime::Building
        } else if matches!(
            self.regime,
            MemoryRegime::Building | MemoryRegime::Contended | MemoryRegime::Crisis
        ) && state.swap_growth_fraction_per_minute
            <= self.policy.draining_fraction_per_minute
        {
            MemoryRegime::Recovering
        } else {
            MemoryRegime::Calm
        };

        // Level and rate are independent paths to the same states, and the
        // stronger evidence wins. Neither is privileged: a machine can be in
        // trouble because it committed too much memory, or because it is doing
        // too much work to keep what it committed, and on a host that absorbs
        // demand into the compressor only the second one ever shows.
        //
        // `Recovering` is a level-side story about swap draining, so it is not
        // something the rate axis can assert — but it must not be able to mask
        // a live rate escalation either, which severity ordering handles.
        // A third reading, and the only one that does not ask what is moving:
        // pressure this high, held this long, is contention whether or not
        // anything is still flowing. Deliberately capped at `Contended` —
        // `Crisis` keeps requiring corroboration, because acting hardest on a
        // level alone is exactly how a quiet-but-full machine gets strangled.
        let stuck_target = if state.pressure >= self.policy.stuck_pressure {
            MemoryRegime::Contended
        } else {
            MemoryRegime::Calm
        };

        let target = [level_target, rate_target, stuck_target]
            .into_iter()
            .max_by_key(|regime| severity(*regime))
            .unwrap_or(MemoryRegime::Calm);

        if target != self.candidate {
            self.candidate = target;
            self.candidate_since = Some(now);
        }
        let dwell = match target {
            MemoryRegime::Unknown | MemoryRegime::Calm => Duration::ZERO,
            MemoryRegime::Building => self.policy.building_dwell,
            // Reaching Contended on level alone has to be held far longer than
            // reaching it with corroboration, or a pressure spike becomes a
            // regime.
            MemoryRegime::Contended
                if stuck_target == MemoryRegime::Contended
                    && severity(level_target) < severity(MemoryRegime::Contended)
                    && severity(rate_target) < severity(MemoryRegime::Contended) =>
            {
                self.policy.stuck_dwell
            }
            MemoryRegime::Contended => self.policy.contended_dwell,
            MemoryRegime::Crisis => self.policy.crisis_dwell,
            MemoryRegime::Recovering => self.policy.recovery_dwell,
        };
        let sustained = self
            .candidate_since
            .is_some_and(|since| now.saturating_duration_since(since) >= dwell);
        if sustained {
            self.regime = target;
        }

        let flow_score = (state.swap_growth_fraction_per_minute
            / self.policy.strong_growth_fraction_per_minute)
            .clamp(0.0, 1.0);
        // The rate term carries real weight, or the score would keep reporting
        // a quiet machine through a refault storm the way it used to.
        let rate_score = state.vm_work_saturation.unwrap_or(0.0).clamp(0.0, 1.0);
        let normalized_score = (0.45 * state.pressure
            + 0.15 * flow_score
            + 0.10 * state.swap_fraction_of_ram
            + 0.30 * rate_score)
            .clamp(0.0, 1.0);
        self.last_evidence = MemoryRegimeEvidence {
            regime: self.regime,
            generation: state.generation,
            confidence: state.confidence,
            normalized_score,
            swap_fraction_of_ram: state.swap_fraction_of_ram,
            swap_growth_fraction_per_minute: state.swap_growth_fraction_per_minute,
            adverse_flow,
            sustained: self.regime == target && sustained,
            vm_work_saturation: saturation,
        };
        self.last_evidence.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn capabilities(ram_gib: u64, page_size_bytes: u64) -> MemoryCapabilities {
        MemoryCapabilities::new(ram_gib * GIB, page_size_bytes).expect("valid capabilities")
    }

    fn observation(
        generation: u64,
        observed_at: Instant,
        ram_gib: u64,
        swap_gib: f64,
        swap_growth_fraction_per_minute: f64,
        pressure: f64,
    ) -> MemoryObservation {
        let ram = ram_gib as f64 * GIB as f64;
        MemoryObservation {
            generation,
            observed_at,
            pressure,
            pressure_velocity_per_second: 0.0,
            swap_used_bytes: (swap_gib * GIB as f64) as u64,
            swap_total_bytes: 2 * GIB,
            swap_source_valid: true,
            swap_delta_bytes_per_second: swap_growth_fraction_per_minute * ram / 60.0,
            compressions_per_second: 0.0,
            decompressions_per_second: 0.0,
            purges_per_second: 0.0,
            swapouts_per_second: 0.0,
            refaults_per_second: 0.0,
            page_size_bytes: 16 * 1024,
            vm_source_valid: true,
        }
    }

    fn saturated(
        gen: u64,
        now: Instant,
        saturation: f64,
        pressure: f64,
    ) -> (MemoryCapabilities, MemoryObservation) {
        let mut caps = capabilities(16, 16 * 1024);
        caps.fault_throughput_reference_bytes_per_second = Some(384 * 1024 * 1024);
        let mut obs = observation(gen, now, 16, 0.0, 0.0, pressure);
        obs.refaults_per_second = saturation * (384.0 * 1024.0 * 1024.0) / (16.0 * 1024.0);
        (caps, obs)
    }

    fn settle(
        detector: &mut MemoryRegimeDetector,
        caps: &MemoryCapabilities,
        obs: &MemoryObservation,
        now: Instant,
        for_secs: u64,
    ) -> MemoryRegimeEvidence {
        let mut last = MemoryRegimeEvidence::default();
        for i in 0..=for_secs {
            let t = now + Duration::from_secs(i);
            let mut o = obs.clone();
            o.generation = obs.generation + i;
            o.observed_at = t;
            let state = MemoryNormalizer::normalize(caps, &o, t);
            last = detector.update(&state, t);
        }
        last
    }

    /// A machine that has finished committing everything and stopped moving is
    /// not calm; it is stuck in the worst place it can be.
    ///
    /// Observed live 2026-08-23 while the operator was compiling with an
    /// emulator up: `memory_pressure` 1.000, swap 3965 MB of 5368,
    /// `compressed_memory_ratio` 0.207, `cycles_high_pressure` 264 — and the
    /// regime read `calm`. Both axes require *flow* to escalate, and there was
    /// none: `swap_delta_bps` 0.0, refaults 462 pages/s. Nothing was getting
    /// worse because there was nothing left to give.
    #[test]
    fn maximum_pressure_holding_still_is_not_calm() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let caps = capabilities(16, 16 * 1024);
        let mut last = MemoryRegimeEvidence::default();
        for i in 0..30u64 {
            let t = now + Duration::from_secs(i);
            // Pegged, and perfectly still: no swap growth, no compression, no
            // refaults. Exactly the live sample above.
            let mut o = observation(i + 1, t, 16, 3.87, 0.0, 1.0);
            o.compressions_per_second = 0.0;
            o.decompressions_per_second = 0.0;
            o.swapouts_per_second = 0.0;
            o.refaults_per_second = 0.0;
            let state = MemoryNormalizer::normalize(&caps, &o, t);
            last = d.update(&state, t);
        }
        assert!(
            matches!(last.regime, MemoryRegime::Contended | MemoryRegime::Crisis),
            "sustained maximum pressure must escalate on its own, got {:?}",
            last.regime
        );
    }

    /// But a brief excursion to high pressure is still not a regime, and an
    /// ordinarily busy machine must stay out of it.
    #[test]
    fn a_short_pressure_excursion_does_not_escalate_on_level_alone() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let caps = capabilities(16, 16 * 1024);
        let mut last = MemoryRegimeEvidence::default();
        for i in 0..4u64 {
            let t = now + Duration::from_secs(i);
            let mut o = observation(i + 1, t, 16, 0.5, 0.0, 0.95);
            o.refaults_per_second = 0.0;
            let state = MemoryNormalizer::normalize(&caps, &o, t);
            last = d.update(&state, t);
        }
        assert!(
            !matches!(last.regime, MemoryRegime::Contended | MemoryRegime::Crisis),
            "four seconds of high pressure is an excursion, not a regime: {:?}",
            last.regime
        );
    }

    /// Captured live on the development host 2026-08-23 under an Android
    /// emulator plus a cold release build. Consecutive `vm_work_saturation`
    /// readings, one second apart:
    ///
    ///     0.935  1.000  0.008  0.186  0.373  0.075  1.000
    ///
    /// Refault traffic is bursty in a way pressure never is — one sample read
    /// 140010 pages/s, the next 198. Feeding that straight into the dwell
    /// machinery meant the candidate regime changed almost every sample,
    /// `candidate_since` reset each time, and `sustained` never accumulated:
    /// the detector reported `calm` with saturation pegged at 1.000.
    ///
    /// The level axis does not need this because pressure is already smoothed
    /// upstream. The rate axis has to smooth its own.
    #[test]
    fn a_bursty_rate_still_establishes_a_regime() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let mut caps = capabilities(16, 16 * 1024);
        caps.fault_throughput_reference_bytes_per_second = Some(384 * 1024 * 1024);

        // The observed sequence, repeated: heavy on average, wildly spiky.
        let observed = [0.935, 1.000, 0.008, 0.186, 0.373, 0.075, 1.000, 0.900];
        let mut last = MemoryRegimeEvidence::default();
        for i in 0..24u64 {
            let t = now + Duration::from_secs(i);
            let mut o = observation(i + 1, t, 16, 0.0, 0.0, 0.30);
            o.refaults_per_second = observed[(i as usize) % observed.len()]
                * (384.0 * 1024.0 * 1024.0)
                / (16.0 * 1024.0);
            let state = MemoryNormalizer::normalize(&caps, &o, t);
            last = d.update(&state, t);
        }
        assert!(
            matches!(last.regime, MemoryRegime::Contended | MemoryRegime::Crisis),
            "a sustained-on-average refault storm must establish a regime, got {:?} \
             (saturation={:?})",
            last.regime,
            last.vm_work_saturation
        );
        assert!(last.sustained, "and it must be sustained, not flapping");
    }

    /// Smoothing must not turn a single spike into a regime.
    #[test]
    fn smoothing_does_not_manufacture_a_regime_from_one_spike() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let mut caps = capabilities(16, 16 * 1024);
        caps.fault_throughput_reference_bytes_per_second = Some(384 * 1024 * 1024);
        let mut last = MemoryRegimeEvidence::default();
        for i in 0..20u64 {
            let t = now + Duration::from_secs(i);
            let mut o = observation(i + 1, t, 16, 0.0, 0.0, 0.30);
            // One spike at i == 3, quiet everywhere else.
            let sat = if i == 3 { 1.0 } else { 0.01 };
            o.refaults_per_second = sat * (384.0 * 1024.0 * 1024.0) / (16.0 * 1024.0);
            let state = MemoryNormalizer::normalize(&caps, &o, t);
            last = d.update(&state, t);
        }
        assert_eq!(
            last.regime,
            MemoryRegime::Calm,
            "one spike in twenty quiet samples is not contention"
        );
    }

    /// The whole point of the campaign. A host whose memory demand is absorbed
    /// by the compressor never produces the swap flow or the pressure level the
    /// level-side thresholds require, so before this the regime was capped at
    /// `Building` no matter how hard the machine was thrashing.
    #[test]
    fn sustained_vm_work_alone_reaches_contended() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        // Half the host's refault throughput reference, pressure untouched.
        let (caps, obs) = saturated(1, now, 0.60, 0.30);
        let e = settle(&mut d, &caps, &obs, now, 6);
        assert_eq!(
            e.regime,
            MemoryRegime::Contended,
            "rate alone must escalate; score={} saturation={:?}",
            e.normalized_score,
            e.vm_work_saturation
        );
        assert!(e.sustained);
    }

    #[test]
    fn overwhelming_vm_work_alone_reaches_crisis() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let (caps, obs) = saturated(1, now, 1.00, 0.30);
        let e = settle(&mut d, &caps, &obs, now, 8);
        assert_eq!(
            e.regime,
            MemoryRegime::Crisis,
            "score={}",
            e.normalized_score
        );
    }

    /// The level path must keep working exactly as before. This is an added
    /// axis, not a replacement.
    #[test]
    fn the_level_path_still_escalates_on_its_own() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let caps = capabilities(16, 16 * 1024);
        let obs = observation(1, now, 16, 4.0, 0.02, 0.70);
        let e = settle(&mut d, &caps, &obs, now, 6);
        assert!(
            matches!(e.regime, MemoryRegime::Contended | MemoryRegime::Crisis),
            "level evidence alone must still escalate, got {:?}",
            e.regime
        );
    }

    /// One spike is not a regime, on either axis.
    #[test]
    fn a_single_rate_burst_cannot_establish_contended() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let (caps, obs) = saturated(1, now, 1.00, 0.30);
        let state = MemoryNormalizer::normalize(&caps, &obs, now);
        let e = d.update(&state, now);
        assert!(
            !e.sustained,
            "a first sample cannot be sustained, got {:?}",
            e.regime
        );
    }

    /// Fail closed: no reference means no saturation means no rate escalation.
    #[test]
    fn without_a_throughput_reference_the_rate_axis_cannot_escalate() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        let caps = capabilities(16, 16 * 1024); // no reference
        let mut obs = observation(1, now, 16, 0.0, 0.0, 0.30);
        obs.refaults_per_second = 400_000.0;
        let e = settle(&mut d, &caps, &obs, now, 8);
        assert!(
            !matches!(e.regime, MemoryRegime::Contended | MemoryRegime::Crisis),
            "an unknown denominator must not escalate, got {:?}",
            e.regime
        );
    }

    /// A quiet machine stays quiet. Guards against a rate axis that reads
    /// noise as contention.
    #[test]
    fn ordinary_background_churn_stays_calm() {
        let now = Instant::now();
        let mut d = MemoryRegimeDetector::default();
        // ~2 MiB/s of refaults: a browser doing its job.
        let (caps, obs) = saturated(1, now, 2.0 / 384.0, 0.25);
        let e = settle(&mut d, &caps, &obs, now, 8);
        assert_eq!(e.regime, MemoryRegime::Calm, "score={}", e.normalized_score);
    }

    /// A refault is a page the machine had already given up and has to fetch
    /// back — a page-in, a swap-in, or a decompression. Its cost lands on the
    /// faulting thread, so the quantity that matters is bytes per second, not
    /// pages per second: the same stall measured on a 4 KiB-page host and a
    /// 64 KiB-page host must normalize to the same saturation.
    #[test]
    fn refault_saturation_is_page_size_independent() {
        let now = Instant::now();
        let reference = 384 * 1024 * 1024; // bytes/sec
        let mut caps4 = capabilities(16, 4 * 1024);
        caps4.fault_throughput_reference_bytes_per_second = Some(reference);
        let mut caps64 = capabilities(16, 64 * 1024);
        caps64.fault_throughput_reference_bytes_per_second = Some(reference);

        // 192 MiB/s of refault traffic, expressed in each host's own pages.
        let mut small = observation(1, now, 16, 0.0, 0.0, 0.30);
        small.page_size_bytes = 4 * 1024;
        small.refaults_per_second = (192.0 * 1024.0 * 1024.0) / (4.0 * 1024.0);
        let mut large = observation(1, now, 16, 0.0, 0.0, 0.30);
        large.page_size_bytes = 64 * 1024;
        large.refaults_per_second = (192.0 * 1024.0 * 1024.0) / (64.0 * 1024.0);

        let a = MemoryNormalizer::normalize(&caps4, &small, now);
        let b = MemoryNormalizer::normalize(&caps64, &large, now);
        let (sa, sb) = (
            a.vm_work_saturation.expect("saturation"),
            b.vm_work_saturation.expect("saturation"),
        );
        assert!(
            (sa - sb).abs() < 1e-9,
            "same bytes/sec must saturate equally: 4K={sa} 64K={sb}"
        );
        assert!(
            (sa - 0.5).abs() < 1e-9,
            "192 MiB/s of a 384 MiB/s ceiling = 0.5, got {sa}"
        );
    }

    /// The RAM-relative view answers a different question — how fast the
    /// working set is churning — and must scale with capacity, the way every
    /// other fraction in this module already does.
    #[test]
    fn refault_fraction_is_relative_to_physical_memory() {
        let now = Instant::now();
        let rate = 12_000.0; // pages/sec, identical on both hosts
        let mut small = observation(1, now, 8, 0.0, 0.0, 0.30);
        small.refaults_per_second = rate;
        let mut large = observation(1, now, 16, 0.0, 0.0, 0.30);
        large.refaults_per_second = rate;

        let a = MemoryNormalizer::normalize(&capabilities(8, 16 * 1024), &small, now);
        let b = MemoryNormalizer::normalize(&capabilities(16, 16 * 1024), &large, now);
        assert!(
            (a.refault_fraction_per_second - 2.0 * b.refault_fraction_per_second).abs() < 1e-12,
            "the same absolute churn is twice the fraction on half the RAM: {} vs {}",
            a.refault_fraction_per_second,
            b.refault_fraction_per_second
        );
    }

    /// Fail closed. Without a throughput reference there is no saturation to
    /// report, and `None` must never be read as "quiet".
    #[test]
    fn saturation_is_unknown_without_a_throughput_reference() {
        let now = Instant::now();
        let caps = capabilities(16, 16 * 1024); // reference not set
        assert_eq!(caps.fault_throughput_reference_bytes_per_second, None);
        let mut obs = observation(1, now, 16, 0.0, 0.0, 0.30);
        obs.refaults_per_second = 40_000.0;
        let state = MemoryNormalizer::normalize(&caps, &obs, now);
        assert!(state.valid, "a missing reference is not an invalid sample");
        assert_eq!(state.vm_work_saturation, None);
        assert!(
            state.refault_fraction_per_second > 0.0,
            "the fraction is still derivable"
        );
    }

    #[test]
    fn a_nonsense_refault_rate_invalidates_the_sample() {
        let now = Instant::now();
        let caps = capabilities(16, 16 * 1024);
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            let mut obs = observation(1, now, 16, 0.0, 0.0, 0.30);
            obs.refaults_per_second = bad;
            let state = MemoryNormalizer::normalize(&caps, &obs, now);
            assert!(!state.valid, "refaults_per_second={bad} must fail closed");
            assert_eq!(state.vm_work_saturation, None);
        }
    }

    /// A refault storm can outrun any reference. Saturation is a ratio, not a
    /// probability, but consumers compare it against thresholds in [0,1], so
    /// it is clamped — and the clamp must not hide that it was exceeded.
    #[test]
    fn saturation_clamps_at_one() {
        let now = Instant::now();
        let mut caps = capabilities(16, 16 * 1024);
        caps.fault_throughput_reference_bytes_per_second = Some(384 * 1024 * 1024);
        let mut obs = observation(1, now, 16, 0.0, 0.0, 0.30);
        obs.refaults_per_second = 400_000.0; // ~6.1 GiB/s at 16 KiB pages
        let state = MemoryNormalizer::normalize(&caps, &obs, now);
        assert_eq!(state.vm_work_saturation, Some(1.0));
    }

    #[test]
    fn capabilities_reject_invalid_ram_and_page_sizes() {
        assert!(MemoryCapabilities::new(0, 16 * 1024).is_none());
        assert!(MemoryCapabilities::new(8 * GIB, 0).is_none());
        assert!(MemoryCapabilities::new(8 * GIB, 12 * 1024).is_none());
        assert!(MemoryCapabilities::new(8 * GIB, 16 * 1024).is_some());
    }

    #[test]
    fn normalization_is_equivalent_across_ram_capacities() {
        let now = Instant::now();
        let m1 = MemoryNormalizer::normalize(
            &capabilities(8, 16 * 1024),
            &observation(1, now, 8, 2.0, 0.01, 0.70),
            now,
        );
        let m4 = MemoryNormalizer::normalize(
            &capabilities(16, 16 * 1024),
            &observation(1, now, 16, 4.0, 0.01, 0.70),
            now,
        );

        assert!(m1.valid && m4.valid);
        assert!((m1.swap_fraction_of_ram - m4.swap_fraction_of_ram).abs() < 1e-12);
        assert!(
            (m1.swap_growth_fraction_per_minute - m4.swap_growth_fraction_per_minute).abs() < 1e-12
        );
    }

    #[test]
    fn page_flow_uses_the_observed_native_page_size() {
        let now = Instant::now();
        let mut four_k = observation(1, now, 8, 0.0, 0.0, 0.50);
        four_k.page_size_bytes = 4 * 1024;
        four_k.compressions_per_second = 1_000.0;
        let mut sixteen_k = four_k.clone();
        sixteen_k.page_size_bytes = 16 * 1024;

        let a = MemoryNormalizer::normalize(&capabilities(8, 4 * 1024), &four_k, now);
        let b = MemoryNormalizer::normalize(&capabilities(8, 16 * 1024), &sixteen_k, now);

        assert!(
            (b.compression_fraction_per_second / a.compression_fraction_per_second - 4.0).abs()
                < 1e-12
        );
    }

    #[test]
    fn stale_and_non_finite_observations_fail_closed() {
        let now = Instant::now();
        let stale = observation(1, now - Duration::from_secs(3), 8, 1.0, 0.0, 0.70);
        let mut invalid = observation(2, now, 8, 1.0, 0.0, 0.70);
        invalid.swap_delta_bytes_per_second = f64::NAN;

        let stale_state = MemoryNormalizer::normalize(&capabilities(8, 16 * 1024), &stale, now);
        let invalid_state = MemoryNormalizer::normalize(&capabilities(8, 16 * 1024), &invalid, now);

        assert!(!stale_state.valid);
        assert!(!invalid_state.valid);
        assert_eq!(
            MemoryRegimeDetector::default()
                .update(&invalid_state, now)
                .regime,
            MemoryRegime::Unknown
        );
    }

    #[test]
    fn a_single_burst_cannot_establish_crisis() {
        let now = Instant::now();
        let state = MemoryNormalizer::normalize(
            &capabilities(8, 16 * 1024),
            &observation(1, now, 8, 4.5, 0.20, 0.90),
            now,
        );
        let mut detector = MemoryRegimeDetector::default();

        let evidence = detector.update(&state, now);

        assert_ne!(evidence.regime, MemoryRegime::Crisis);
        assert!(!evidence.physically_correlated_crisis());
    }

    #[test]
    fn sustained_evidence_uses_wall_clock_not_update_count() {
        let start = Instant::now();
        let caps = capabilities(8, 16 * 1024);
        let mut detector = MemoryRegimeDetector::default();

        for (generation, millis) in [(1, 0), (2, 500), (3, 1_000), (4, 2_500), (5, 3_500)] {
            let at = start + Duration::from_millis(millis);
            let state = MemoryNormalizer::normalize(
                &caps,
                &observation(generation, at, 8, 4.5, 0.02, 0.88),
                at,
            );
            let evidence = detector.update(&state, at);
            if millis < 3_000 {
                assert_ne!(evidence.regime, MemoryRegime::Crisis);
            } else {
                assert_eq!(evidence.regime, MemoryRegime::Crisis);
                assert!(evidence.physically_correlated_crisis());
            }
        }
    }

    #[test]
    fn duplicate_generation_returns_cached_evidence() {
        let now = Instant::now();
        let caps = capabilities(8, 16 * 1024);
        let state =
            MemoryNormalizer::normalize(&caps, &observation(7, now, 8, 2.0, 0.01, 0.70), now);
        let mut detector = MemoryRegimeDetector::default();
        let first = detector.update(&state, now);
        let duplicate = detector.update(&state, now + Duration::from_millis(100));

        assert_eq!(first, duplicate);
        assert_eq!(detector.accepted_samples(), 1);
    }

    #[test]
    fn stale_duplicate_generation_invalidates_cached_crisis() {
        let start = Instant::now();
        let caps = capabilities(8, 16 * 1024);
        let mut detector = MemoryRegimeDetector::default();
        let mut latest = MemoryRegimeEvidence::default();

        for (generation, seconds) in [(1, 0), (2, 1), (3, 2), (4, 4)] {
            let at = start + Duration::from_secs(seconds);
            let state = MemoryNormalizer::normalize(
                &caps,
                &observation(generation, at, 8, 4.5, 0.02, 0.90),
                at,
            );
            latest = detector.update(&state, at);
        }
        assert_eq!(latest.regime, MemoryRegime::Crisis);

        let stale = MemoryNormalizer::normalize(
            &caps,
            &observation(4, start + Duration::from_secs(4), 8, 4.5, 0.02, 0.90),
            start + Duration::from_secs(7),
        );
        let evidence = detector.update(&stale, start + Duration::from_secs(7));

        assert_eq!(evidence.regime, MemoryRegime::Unknown);
        assert!(!evidence.sustained);
    }

    #[test]
    fn derived_overflow_fails_closed_and_stays_finite() {
        let now = Instant::now();
        let mut extreme = observation(1, now, 8, 1.0, 0.0, 0.70);
        extreme.compressions_per_second = f64::MAX;

        let state = MemoryNormalizer::normalize(&capabilities(8, 64 * 1024), &extreme, now);

        assert!(!state.valid);
        assert!(state.compression_fraction_per_second.is_finite());
        assert_eq!(
            MemoryRegimeDetector::default().update(&state, now).regime,
            MemoryRegime::Unknown
        );
    }

    #[test]
    fn partial_kernel_sources_never_become_fresh_regime_evidence() {
        let now = Instant::now();
        let caps = capabilities(8, 16 * 1024);
        let mut partial = observation(1, now, 8, 4.5, 0.02, 0.90);
        partial.swap_source_valid = false;

        let state = MemoryNormalizer::normalize(&caps, &partial, now);

        assert!(!state.valid);
        assert_eq!(
            MemoryRegimeDetector::default().update(&state, now).regime,
            MemoryRegime::Unknown
        );
    }

    #[test]
    #[ignore = "run explicitly in release mode for the latency gate"]
    fn memory_pipeline_latency_probe() {
        use crate::engine::swap_predictor::SwapPredictor;
        use crate::engine::swap_reclaim::{SwapReclaimModel, VmFlowSample};

        fn percentile(mut values: Vec<u128>, percentile: usize) -> u128 {
            values.sort_unstable();
            values[(values.len() - 1) * percentile / 100]
        }

        let start = Instant::now();
        let caps = capabilities(8, 16 * 1024);
        let mut detector = MemoryRegimeDetector::default();
        let mut predictor = SwapPredictor::new();
        let mut reclaim = SwapReclaimModel::new();
        let mut fresh_ns = Vec::with_capacity(20_000);
        let mut duplicate_ns = Vec::with_capacity(20_000);

        for index in 1..=20_000_u64 {
            let at = start + Duration::from_millis(index * 500);
            let obs = observation(index, at, 8, 1.0, 0.002, 0.68);
            let flow = VmFlowSample {
                compressions_per_sec: 100.0,
                decompressions_per_sec: 80.0,
                purges_per_sec: 5.0,
                swapouts_per_sec: 2.0,
                swap_used_bytes: obs.swap_used_bytes,
                swap_total_bytes: obs.swap_total_bytes,
            };

            let timer = Instant::now();
            let normalized = MemoryNormalizer::normalize(&caps, &obs, at);
            std::hint::black_box(detector.update(&normalized, at));
            std::hint::black_box(predictor.update_at(
                index,
                at,
                obs.swap_used_bytes,
                obs.swap_total_bytes,
                caps.physical_memory_bytes,
            ));
            std::hint::black_box(reclaim.update_at(
                &flow,
                index,
                at,
                caps.page_size_bytes,
                caps.physical_memory_bytes,
            ));
            fresh_ns.push(timer.elapsed().as_nanos());

            let timer = Instant::now();
            std::hint::black_box(detector.update(&normalized, at));
            std::hint::black_box(predictor.update_at(
                index,
                at,
                obs.swap_used_bytes,
                obs.swap_total_bytes,
                caps.physical_memory_bytes,
            ));
            std::hint::black_box(reclaim.update_at(
                &flow,
                index,
                at,
                caps.page_size_bytes,
                caps.physical_memory_bytes,
            ));
            duplicate_ns.push(timer.elapsed().as_nanos());
        }

        let fresh_p50 = percentile(fresh_ns.clone(), 50);
        let fresh_p95 = percentile(fresh_ns.clone(), 95);
        let fresh_max = fresh_ns.into_iter().max().unwrap_or(0);
        let duplicate_p50 = percentile(duplicate_ns.clone(), 50);
        let duplicate_p95 = percentile(duplicate_ns.clone(), 95);
        let duplicate_max = duplicate_ns.into_iter().max().unwrap_or(0);
        eprintln!(
            "memory-pipeline-ns fresh[p50={fresh_p50} p95={fresh_p95} max={fresh_max}] duplicate[p50={duplicate_p50} p95={duplicate_p95} max={duplicate_max}]"
        );

        assert!(fresh_p95 <= 50_000, "fresh p95 {fresh_p95}ns exceeds 50us");
    }
}
