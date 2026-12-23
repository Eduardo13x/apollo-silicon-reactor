use crate::engine::{perceptual_experience::ExperienceGranularity, world_state::WorldIdentity};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExperienceSignalId(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceUnit {
    Fraction,
    Percent,
    Milliseconds,
    BytesPerSecond,
    Count,
    Watts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperiencePrecision {
    Direct,
    Correlated,
    Sampled,
    Proxy,
    Aggregate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperiencePreference {
    Lower,
    Higher,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceSignalDescriptor {
    pub schema_version: u16,
    pub id: ExperienceSignalId,
    pub version: u16,
    pub unit: ExperienceUnit,
    pub precision: ExperiencePrecision,
    pub direction: ExperiencePreference,
    pub minimum: f64,
    pub maximum: f64,
    pub max_age_ns: u64,
    pub cost_class: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryChange {
    Inserted,
    Updated,
    Unchanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExperienceError {
    InvalidDescriptor,
    IncompatibleDescriptor,
    Capacity,
    UnknownSignal,
    InvalidFrame,
    InvalidValue,
    WrongUnit,
    WrongPrecision,
    WrongVersion,
    Identity,
    Replay,
    NonForwardTime,
    UnknownOrigin,
    UnsupportedSchema,
    InvalidCheckpoint,
    OversizedCheckpoint,
    Exhausted,
    InvalidTrace,
    ClockMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExperienceContextKey {
    pub foreground: u64,
    pub workload: u64,
    pub source: [u8; 16],
    pub surface: Option<[u8; 16]>,
    pub activity: Option<[u8; 16]>,
    pub mode: u8,
    pub granularity: ExperienceGranularity,
    pub hardware: [u32; 3],
    pub source_version: u16,
    pub policy_version: u16,
    /// 0=unknown/legacy; 1=low, 2=elevated, 3=high. Never merge
    /// stage normality from different memory-pressure regimes.
    #[serde(default)]
    pub pressure_band: u8,
    /// 0=unknown/legacy; 1=nominal, 2=elevated, 3=constrained.
    #[serde(default)]
    pub thermal_band: u8,
}

impl ExperienceContextKey {
    pub(super) fn valid(self) -> bool {
        self.foreground != 0
            && self.source != [0; 16]
            && self.surface != Some([0; 16])
            && self.activity != Some([0; 16])
            && self.mode <= 3
            && self.hardware[0].saturating_add(self.hardware[1]) > 0
            && self.hardware[2] > 0
            && self.source_version > 0
            && self.policy_version > 0
            && self.pressure_band <= 3
            && self.thermal_band <= 3
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceValue {
    /// Individual stage completion; absent legacy/window values use frame time.
    #[serde(default)]
    pub observed_at_ns: Option<u64>,
    pub id: ExperienceSignalId,
    pub version: u16,
    pub unit: ExperienceUnit,
    pub precision: ExperiencePrecision,
    pub value: f64,
    pub aggregation_ns: u64,
    pub clock_error_ns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExperienceFrame {
    pub schema_version: u16,
    pub identity: WorldIdentity,
    pub context: ExperienceContextKey,
    pub source_epoch: u64,
    pub sequence: u64,
    pub observed_at_ns: u64,
    pub received_at_ns: u64,
    pub quality: f64,
    pub values: Vec<ExperienceValue>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ExperienceScaleSummary {
    #[serde(default)]
    pub reference: Option<ExperienceScaleReference>,
    pub observed_at_ns: u64,
    pub expires_at_ns: u64,
    pub mean: f64,
    pub absolute_deviation: f64,
    pub live_samples: u32,
    pub supported: bool,
    pub surprise: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceScaleReference {
    pub mean: f64,
    pub absolute_deviation: f64,
    pub live_samples: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceSignalSummary {
    pub id: ExperienceSignalId,
    pub version: u16,
    pub unit: ExperienceUnit,
    pub precision: ExperiencePrecision,
    pub scales: [Option<ExperienceScaleSummary>; 3],
    pub current: f64,
    pub quality: f64,
    /// Older checkpoints had no clock confidence; None is not exact zero.
    #[serde(default)]
    pub clock_error_ns: Option<u64>,
    pub observed_at_ns: u64,
    pub expires_at_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceSnapshot {
    pub schema_version: u16,
    pub identity: WorldIdentity,
    pub context: ExperienceContextKey,
    pub registry_revision: u64,
    pub created_at_ns: u64,
    pub signals: [Option<ExperienceSignalSummary>; super::MAX_FRAME_SIGNALS],
}

impl ExperienceSnapshot {
    /// Optional observational context, never a substitute for actuator authority.
    pub fn valid_for(&self, current: WorldIdentity, now_ns: u64) -> bool {
        self.schema_version == 1
            && self.registry_revision != 0
            && self.context.valid()
            && self.context.workload == current.workload_id
            && self.created_at_ns != 0
            && self.identity.daemon_epoch != 0
            && self.identity.revision != 0
            && self.identity.accepts_recent_result_for(current, 2)
            && !current.kill_switch
            && !current.sleeping
            && now_ns >= self.created_at_ns
            && self.signals.iter().flatten().next().is_some()
            && self.signals.iter().flatten().all(|signal| {
                signal.current.is_finite()
                    && signal.quality.is_finite()
                    && (0.0..=1.0).contains(&signal.quality)
                    && signal
                        .clock_error_ns
                        .is_none_or(|error| error <= super::EXPERIENCE_SCALE_NS[2])
                    && signal.observed_at_ns <= now_ns
                    && now_ns <= signal.expires_at_ns
                    && signal.scales.iter().flatten().all(|scale| {
                        scale.mean.is_finite()
                            && scale.absolute_deviation.is_finite()
                            && scale.observed_at_ns != 0
                            && scale.observed_at_ns <= now_ns
                            && now_ns <= scale.expires_at_ns
                            && scale.absolute_deviation >= 0.0
                            && scale.reference.is_none_or(|reference| {
                                reference.mean.is_finite()
                                    && reference.absolute_deviation.is_finite()
                                    && reference.absolute_deviation >= 0.0
                                    && reference.live_samples <= scale.live_samples
                            })
                            && scale.supported == (scale.live_samples >= 8)
                            && (scale.surprise.is_none() || scale.supported)
                            && scale
                                .surprise
                                .is_none_or(|x| x.is_finite() && (0.0..=1.0).contains(&x))
                    })
            })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExperienceDynamicsStatus {
    pub schema_version: u16,
    pub frames: u64,
    pub refused: u64,
    pub cells_examined: u64,
    pub cells_updated: u64,
    pub cells_evicted: u64,
    pub cohorts_evicted: u64,
    pub streams_evicted: u64,
    pub scope_resets: u64,
    pub descriptors: u16,
    pub cohorts: u16,
    pub cells: u16,
    pub streams: u16,
    pub restore_quarantined: bool,
    /// Observational trace evidence only; these do not grant actuation/Gold.
    pub traces: u64,
    pub trace_refused: u64,
    pub trace_unaligned: u64,
    /// Aligned trace withheld from online baselines (unknown regime/test source).
    pub trace_withheld: u64,
    pub trace_replayed: u64,
    pub trace_evicted: u64,
    pub trace_streams: u16,
    pub latest_chain: Option<super::ExperienceChainSummary>,
}
