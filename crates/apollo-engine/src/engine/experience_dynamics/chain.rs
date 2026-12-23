//! Bounded temporal traces provided by cooperating applications and trials.
//! Timing and explicit lineage are observations, never causal policy evidence.
use super::{
    ExperienceContextKey, ExperienceError, ExperienceFrame, ExperiencePrecision,
    ExperiencePreference, ExperienceSignalDescriptor, ExperienceSignalId, ExperienceUnit,
    ExperienceValue,
};
use crate::engine::{perceptual_experience::ExperienceGranularity, world_state::WorldIdentity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_CHAIN_STAGES: usize = 16;
pub const MAX_CHAIN_DURATION_NS: u64 = 120_000_000_000;
pub const MAX_CHAIN_AGE_NS: u64 = 30_000_000_000;
pub const MAX_CHAIN_CLOCK_ERROR_NS: u64 = 5_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceTraceSource {
    NativeCooperative,
    BrowserCooperative,
    ShellCooperative,
    DaemonSelf,
    SyntheticTest,
    PassiveObserver,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceStageKind {
    Network,
    StorageIo,
    Decompression,
    SchedulerWait,
    CpuWork,
    MainThread,
    Gpu,
    Presentation,
    AppLaunch,
    ContentReady,
    AudioDeadline,
    DispatchQueue,
    WorkerElapsed,
    CoreObservation,
    /// Registered by the existing ExperienceRegistry before any observation.
    /// IDs below 1000 belong to built-in semantics and cannot be overridden.
    Registered {
        id: ExperienceSignalId,
        version: u16,
    },
}
impl ExperienceStageKind {
    pub const fn signal_id(self, precision: ExperiencePrecision) -> Option<ExperienceSignalId> {
        if let Self::Registered { id, version } = self {
            return if id.0 >= 1_000
                && version != 0
                && matches!(
                    precision,
                    ExperiencePrecision::Direct | ExperiencePrecision::Correlated
                ) {
                Some(id)
            } else {
                None
            };
        }
        let number = match self {
            Self::Network => 1,
            Self::StorageIo => 2,
            Self::Decompression => 3,
            Self::SchedulerWait => 4,
            Self::CpuWork => 5,
            Self::MainThread => 6,
            Self::Gpu => 7,
            Self::Presentation => 8,
            Self::AppLaunch => 9,
            Self::ContentReady => 10,
            Self::AudioDeadline => 11,
            Self::DispatchQueue => 12,
            Self::WorkerElapsed => 13,
            Self::CoreObservation => 14,
            Self::Registered { .. } => return None,
        };
        match precision {
            ExperiencePrecision::Direct => Some(ExperienceSignalId(200 + number)),
            ExperiencePrecision::Correlated => Some(ExperienceSignalId(220 + number)),
            _ => None,
        }
    }

    pub const fn signal_version(self) -> u16 {
        match self {
            Self::Registered { version, .. } => version,
            _ => 1,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceStageEvidence {
    Direct,
    Correlated,
    Hypothetical,
}
impl ExperienceStageEvidence {
    fn precision(self) -> Option<ExperiencePrecision> {
        match self {
            Self::Direct => Some(ExperiencePrecision::Direct),
            Self::Correlated => Some(ExperiencePrecision::Correlated),
            Self::Hypothetical => None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceParentLink {
    ExplicitTrace,
    Hypothesis,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperienceStage {
    pub id: u8,
    pub parent: Option<u8>,
    pub parent_link: ExperienceParentLink,
    pub kind: ExperienceStageKind,
    pub evidence: ExperienceStageEvidence,
    pub started_ns: Option<u64>,
    pub finished_ns: Option<u64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceClock {
    ProducerLocal,
    HostMonotonic {
        error_ns: u64,
    },
    Calibrated {
        host_offset_ns: i64,
        error_ns: u64,
        calibrated_at_host_ns: u64,
    },
}
impl ExperienceClock {
    pub fn error_ns(self) -> Option<u64> {
        match self {
            Self::ProducerLocal => None,
            Self::HostMonotonic { error_ns } | Self::Calibrated { error_ns, .. } => Some(error_ns),
        }
    }
    pub fn host_time(self, value: u64) -> Option<u64> {
        let offset = match self {
            Self::ProducerLocal => return None,
            Self::HostMonotonic { .. } => 0,
            Self::Calibrated { host_offset_ns, .. } => i128::from(host_offset_ns),
        };
        u64::try_from(i128::from(value) + offset).ok()
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct ExperienceTrace {
    pub schema_version: u16,
    pub identity: WorldIdentity,
    pub context: ExperienceContextKey,
    pub source_epoch: u64,
    pub sequence: u64,
    pub episode_id: [u8; 16],
    pub clock_domain: [u8; 16],
    pub source: ExperienceTraceSource,
    pub clock: ExperienceClock,
    pub started_ns: u64,
    pub finished_ns: u64,
    pub received_at_host_ns: u64,
    pub quality: f64,
    pub stages: Vec<ExperienceStage>,
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExperienceChainSummary {
    pub stages_measured: u8,
    pub stages_hypothesized: u8,
    pub explicit_links: u8,
    pub hypothetical_links: u8,
    pub total_duration_ns: u64,
    pub measured_union_ns: u64,
    pub longest_measured_kind: Option<ExperienceStageKind>,
    pub longest_measured_ns: Option<u64>,
    pub aligned_to_host: bool,
    pub quality: f64,
}
#[derive(Debug, Clone, PartialEq)]
pub struct ExperienceChain {
    pub trace: ExperienceTrace,
    pub summary: ExperienceChainSummary,
}

impl ExperienceTrace {
    pub fn interpret(self) -> Result<ExperienceChain, ExperienceError> {
        if self.schema_version != 1 {
            return Err(ExperienceError::UnsupportedSchema);
        }
        if self.context.granularity != ExperienceGranularity::Individual
            || !self.context.valid()
            || self.context.workload != self.identity.workload_id
            || self.source == ExperienceTraceSource::PassiveObserver
            || self.episode_id == [0; 16]
            || self.clock_domain == [0; 16]
            || self.sequence == 0
            || self.source_epoch == 0
            || self.started_ns == 0
            || self.finished_ns <= self.started_ns
            || self.finished_ns - self.started_ns > MAX_CHAIN_DURATION_NS
            || self.received_at_host_ns == 0
            || !self.quality.is_finite()
            || !(0.0..=1.0).contains(&self.quality)
            || self.quality == 0.0
            || self.stages.is_empty()
            || self.stages.len() > MAX_CHAIN_STAGES
        {
            return Err(ExperienceError::InvalidTrace);
        }
        if self
            .clock
            .error_ns()
            .is_some_and(|error| error > MAX_CHAIN_DURATION_NS)
        {
            return Err(ExperienceError::InvalidTrace);
        }
        // Chromium and its native bridge have distinct clock origins. They
        // cannot declare the daemon's monotonic epoch without calibration.
        if self.source == ExperienceTraceSource::BrowserCooperative
            && matches!(self.clock, ExperienceClock::HostMonotonic { .. })
        {
            return Err(ExperienceError::ClockMismatch);
        }
        let host_end = self.clock.host_time(self.finished_ns);
        if !matches!(self.clock, ExperienceClock::ProducerLocal) && host_end.is_none() {
            return Err(ExperienceError::ClockMismatch);
        }
        if let Some(end) = host_end {
            let start = self
                .clock
                .host_time(self.started_ns)
                .ok_or(ExperienceError::ClockMismatch)?;
            let error = self.clock.error_ns().unwrap_or(u64::MAX);
            if start == 0
                || end <= start
                || end > self.received_at_host_ns
                || self.received_at_host_ns - end > MAX_CHAIN_AGE_NS
                || error > MAX_CHAIN_CLOCK_ERROR_NS
            {
                return Err(ExperienceError::ClockMismatch);
            }
            if let ExperienceClock::Calibrated {
                calibrated_at_host_ns,
                ..
            } = self.clock
            {
                if calibrated_at_host_ns == 0
                    || calibrated_at_host_ns > self.received_at_host_ns
                    || calibrated_at_host_ns.abs_diff(end) > MAX_CHAIN_AGE_NS
                {
                    return Err(ExperienceError::ClockMismatch);
                }
            }
        }
        let mut by_id = BTreeMap::<u8, usize>::new();
        let mut intervals = Vec::<(u64, u64)>::new();
        let mut longest: Option<(ExperienceStageKind, u64)> = None;
        let mut hypothetical = 0u8;
        let mut measured = 0u8;
        for (index, stage) in self.stages.iter().enumerate() {
            if matches!(stage.kind, ExperienceStageKind::Registered { id, version }
                if id.0 < 1_000 || version == 0)
            {
                return Err(ExperienceError::InvalidTrace);
            }
            if stage.id == 0 || by_id.insert(stage.id, index).is_some() {
                return Err(ExperienceError::InvalidTrace);
            }
            if stage.evidence.precision().is_some() {
                let (Some(start), Some(end)) = (stage.started_ns, stage.finished_ns) else {
                    return Err(ExperienceError::InvalidTrace);
                };
                if start < self.started_ns || end > self.finished_ns || end <= start {
                    return Err(ExperienceError::InvalidTrace);
                }
                intervals.push((start, end));
                measured += 1;
                if longest.is_none_or(|(_, value)| end - start > value) {
                    longest = Some((stage.kind, end - start));
                }
            } else {
                if stage.started_ns.is_some() || stage.finished_ns.is_some() {
                    return Err(ExperienceError::InvalidTrace);
                }
                hypothetical += 1;
            }
        }
        if measured == 0 {
            return Err(ExperienceError::InvalidTrace);
        }
        let mut explicit_links = 0u8;
        let mut hypothetical_links = 0u8;
        for stage in &self.stages {
            if let Some(parent_id) = stage.parent {
                let Some(&index) = by_id.get(&parent_id) else {
                    return Err(ExperienceError::InvalidTrace);
                };
                if stage.id == parent_id {
                    return Err(ExperienceError::InvalidTrace);
                }
                let parent = &self.stages[index];
                match stage.parent_link {
                    ExperienceParentLink::ExplicitTrace => {
                        let (Some(p), Some(s)) = (parent.started_ns, stage.started_ns) else {
                            return Err(ExperienceError::InvalidTrace);
                        };
                        if p > s {
                            return Err(ExperienceError::InvalidTrace);
                        }
                        explicit_links += 1;
                    }
                    ExperienceParentLink::Hypothesis => hypothetical_links += 1,
                }
            }
        }
        // Three-color validation visits each ancestor at most once over the
        // entire episode (O(K log K) including indexed parent lookups).
        let mut colors = [0u8; MAX_CHAIN_STAGES];
        for index in 0..self.stages.len() {
            if colors[index] == 2 {
                continue;
            }
            let mut cursor = Some(index);
            let mut path = Vec::new();
            while let Some(i) = cursor {
                match colors[i] {
                    1 => return Err(ExperienceError::InvalidTrace),
                    2 => break,
                    _ => {
                        colors[i] = 1;
                        path.push(i);
                        cursor = self.stages[i].parent.map(|id| by_id[&id]);
                    }
                }
            }
            for i in path {
                colors[i] = 2;
            }
        }
        intervals.sort_unstable();
        let mut union = 0u64;
        let mut last_end = 0u64;
        for (start, end) in intervals {
            if end > last_end {
                union += end - start.max(last_end);
                last_end = end;
            }
        }
        let summary = ExperienceChainSummary {
            stages_measured: measured,
            stages_hypothesized: hypothetical,
            explicit_links,
            hypothetical_links,
            total_duration_ns: self.finished_ns - self.started_ns,
            measured_union_ns: union,
            longest_measured_kind: longest.map(|x| x.0),
            longest_measured_ns: longest.map(|x| x.1),
            aligned_to_host: host_end.is_some(),
            quality: self.quality,
        };
        Ok(ExperienceChain {
            trace: self,
            summary,
        })
    }
}

impl ExperienceChain {
    /// Optional, one-stage-maximum-per-kind descriptive baseline; no Gold.
    pub fn to_frame(&self) -> Option<ExperienceFrame> {
        if !self.summary.aligned_to_host
            || self.trace.source == ExperienceTraceSource::SyntheticTest
            || self.trace.context.pressure_band == 0
            || self.trace.context.thermal_band == 0
        {
            return None;
        }
        let observed_at_ns = self.trace.clock.host_time(self.trace.finished_ns)?;
        let clock_error_ns = self.trace.clock.error_ns()?;
        let mut values = BTreeMap::<ExperienceSignalId, ExperienceValue>::new();
        for stage in &self.trace.stages {
            let Some(precision) = stage.evidence.precision() else {
                continue;
            };
            let id = stage.kind.signal_id(precision)?;
            let duration = stage.finished_ns?.checked_sub(stage.started_ns?)?;
            let completed_at_ns = self.trace.clock.host_time(stage.finished_ns?)?;
            if self
                .trace
                .received_at_host_ns
                .checked_sub(completed_at_ns)?
                > MAX_CHAIN_AGE_NS
            {
                continue;
            }
            let sample = ExperienceValue {
                observed_at_ns: Some(completed_at_ns),
                id,
                version: stage.kind.signal_version(),
                unit: ExperienceUnit::Milliseconds,
                precision,
                value: duration as f64 / 1_000_000.0,
                // An individually timed duration is a point observation, not
                // an average over that duration. Clock error limits resolution.
                aggregation_ns: 1,
                clock_error_ns,
            };
            let current = values.entry(id).or_insert(sample);
            if sample.value > current.value
                || (sample.value == current.value && sample.observed_at_ns > current.observed_at_ns)
            {
                *current = sample;
            }
        }
        (!values.is_empty()).then(|| ExperienceFrame {
            schema_version: 1,
            identity: self.trace.identity,
            context: self.trace.context,
            source_epoch: self.trace.source_epoch,
            sequence: self.trace.sequence,
            observed_at_ns,
            received_at_ns: self.trace.received_at_host_ns,
            quality: self.trace.quality,
            values: values.into_values().collect(),
        })
    }
    pub fn descriptors(&self) -> Vec<ExperienceSignalDescriptor> {
        let mut by_id = BTreeMap::new();
        for stage in &self.trace.stages {
            if matches!(stage.kind, ExperienceStageKind::Registered { .. }) {
                continue;
            }
            let Some(precision) = stage.evidence.precision() else {
                continue;
            };
            let Some(id) = stage.kind.signal_id(precision) else {
                continue;
            };
            by_id.insert(
                id,
                ExperienceSignalDescriptor {
                    schema_version: 1,
                    id,
                    version: 1,
                    unit: ExperienceUnit::Milliseconds,
                    precision,
                    direction: ExperiencePreference::Lower,
                    minimum: 0.0,
                    maximum: 120_000.0,
                    max_age_ns: MAX_CHAIN_AGE_NS,
                    cost_class: 1,
                },
            );
        }
        by_id.into_values().collect()
    }
}
