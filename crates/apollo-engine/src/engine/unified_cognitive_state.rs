//! One bounded, identity-bound view of the world for every cognitive head.
//!
//! Sensors remain outside the model. They are encoded once into this value so
//! teachers cannot turn an unavailable observation into a confident zero.

use crate::engine::capability_graph::CapabilityGraph;
use crate::engine::cognitive_contract::CognitiveIdentity;
use crate::engine::jepa::LATENT_DIM;
use crate::engine::rsi::GenerationId;
use crate::engine::world_state::{WorldStateSnapshot, FEATURE_CAPACITY};

pub const UNIFIED_STATE_SCHEMA_VERSION: u16 = 1;
pub const MAX_REGION_DIMENSIONS: usize = 32;
pub const LEARNED_PROJECTION_SCHEMA_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalFreshness {
    Fresh,
    Stale,
    Unavailable,
}

impl SignalFreshness {
    const fn uncertainty(self) -> f32 {
        match self {
            Self::Fresh => 0.0,
            Self::Stale => 0.5,
            Self::Unavailable => 1.0,
        }
    }

    const fn available(self) -> bool {
        !matches!(self, Self::Unavailable)
    }
}

/// Numeric observations from one domain. Values are intentionally not padded:
/// a missing sensor must remain distinguishable from a measured zero.
#[derive(Debug, Clone, PartialEq)]
pub struct RegionInput {
    freshness: SignalFreshness,
    values: Vec<f32>,
}

impl RegionInput {
    pub fn fresh(values: Vec<f32>) -> Self {
        Self {
            freshness: SignalFreshness::Fresh,
            values,
        }
    }

    pub fn stale(values: Vec<f32>) -> Self {
        Self {
            freshness: SignalFreshness::Stale,
            values,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            freshness: SignalFreshness::Unavailable,
            values: Vec::new(),
        }
    }
}

impl Default for RegionInput {
    fn default() -> Self {
        Self::unavailable()
    }
}

/// A learned JEPA representation. Its schema is separate from raw world
/// features so a feature-schema bump cannot silently reinterpret its axes.
#[derive(Debug, Clone, PartialEq)]
pub struct LearnedProjection {
    pub schema_version: u16,
    pub values: Vec<f32>,
}

impl LearnedProjection {
    pub fn jepa(values: [f32; LATENT_DIM]) -> Self {
        Self {
            schema_version: LEARNED_PROJECTION_SCHEMA_VERSION,
            values: values.to_vec(),
        }
    }
}

/// Compatibility-only values used while `SharedZ` is removed from legacy
/// callers. `None` is preserved as unavailable, not rewritten as a zero.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LegacyCoreSignals {
    pub pressure: Option<f32>,
    pub ram_occupancy: Option<f32>,
    pub compressor: Option<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedStateInputs {
    pub generation: GenerationId,
    pub workload: RegionInput,
    pub memory: RegionInput,
    pub scheduling: RegionInput,
    pub visual: RegionInput,
    pub io_network: RegionInput,
    pub media: RegionInput,
    pub energy_thermal: RegionInput,
    pub survival: RegionInput,
    pub temporal_causal: RegionInput,
    pub learned: Option<LearnedProjection>,
    pub legacy: LegacyCoreSignals,
}

impl Default for UnifiedStateInputs {
    fn default() -> Self {
        Self {
            generation: GenerationId(0),
            workload: RegionInput::default(),
            memory: RegionInput::default(),
            scheduling: RegionInput::default(),
            visual: RegionInput::default(),
            io_network: RegionInput::default(),
            media: RegionInput::default(),
            energy_thermal: RegionInput::default(),
            survival: RegionInput::default(),
            temporal_causal: RegionInput::default(),
            learned: None,
            legacy: LegacyCoreSignals::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundedLatent {
    values: Vec<f32>,
    freshness: SignalFreshness,
}

impl BoundedLatent {
    fn from_region(name: &'static str, input: RegionInput) -> Result<Self, StateError> {
        Self::from_values(name, input.freshness, input.values, MAX_REGION_DIMENSIONS)
    }

    fn from_values(
        name: &'static str,
        freshness: SignalFreshness,
        values: Vec<f32>,
        maximum_dimensions: usize,
    ) -> Result<Self, StateError> {
        if values.len() > maximum_dimensions {
            return Err(StateError::RegionTooLarge(name));
        }
        if values.iter().any(|value| !value.is_finite()) {
            return Err(StateError::NonFiniteRegion(name));
        }
        if !freshness.available() && !values.is_empty() {
            return Err(StateError::UnavailableRegionHasValues(name));
        }
        Ok(Self { values, freshness })
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }

    pub fn freshness(&self) -> SignalFreshness {
        self.freshness
    }

    pub fn available(&self) -> bool {
        self.freshness.available()
    }
}

pub type WorkloadLatent = BoundedLatent;
pub type MemoryLatent = BoundedLatent;
pub type SchedulingLatent = BoundedLatent;
pub type VisualLatent = BoundedLatent;
pub type IoNetworkLatent = BoundedLatent;
pub type MediaLatent = BoundedLatent;
pub type EnergyThermalLatent = BoundedLatent;
pub type SurvivalLatent = BoundedLatent;
pub type TemporalCausalLatent = BoundedLatent;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FreshnessVector {
    pub workload: SignalFreshness,
    pub memory: SignalFreshness,
    pub scheduling: SignalFreshness,
    pub visual: SignalFreshness,
    pub io_network: SignalFreshness,
    pub media: SignalFreshness,
    pub energy_thermal: SignalFreshness,
    pub survival: SignalFreshness,
    pub temporal_causal: SignalFreshness,
    pub learned: SignalFreshness,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UncertaintyVector {
    pub workload: f32,
    pub memory: f32,
    pub scheduling: f32,
    pub visual: f32,
    pub io_network: f32,
    pub media: f32,
    pub energy_thermal: f32,
    pub survival: f32,
    pub temporal_causal: f32,
    pub learned: f32,
}

impl UncertaintyVector {
    fn from_freshness(freshness: FreshnessVector) -> Self {
        Self {
            workload: freshness.workload.uncertainty(),
            memory: freshness.memory.uncertainty(),
            scheduling: freshness.scheduling.uncertainty(),
            visual: freshness.visual.uncertainty(),
            io_network: freshness.io_network.uncertainty(),
            media: freshness.media.uncertainty(),
            energy_thermal: freshness.energy_thermal.uncertainty(),
            survival: freshness.survival.uncertainty(),
            temporal_causal: freshness.temporal_causal.uncertainty(),
            learned: freshness.learned.uncertainty(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedState {
    pub identity: CognitiveIdentity,
    pub schema_version: u16,
    pub feature_schema: u16,
    pub world_features: BoundedLatent,
    pub workload: WorkloadLatent,
    pub memory: MemoryLatent,
    pub scheduling: SchedulingLatent,
    pub visual: VisualLatent,
    pub io_network: IoNetworkLatent,
    pub media: MediaLatent,
    pub energy_thermal: EnergyThermalLatent,
    pub survival: SurvivalLatent,
    pub temporal_causal: TemporalCausalLatent,
    pub learned: BoundedLatent,
    pub uncertainty: UncertaintyVector,
    pub freshness: FreshnessVector,
    legacy: LegacyCoreSignals,
}

impl UnifiedState {
    pub fn encode(
        snapshot: &WorldStateSnapshot,
        capabilities: &CapabilityGraph,
        inputs: UnifiedStateInputs,
    ) -> Result<Self, StateError> {
        if snapshot.identity.capability_revision != capabilities.revision {
            return Err(StateError::CapabilityRevisionMismatch);
        }
        if snapshot.schema_version == 0 || snapshot.features.schema_version == 0 {
            return Err(StateError::UnsupportedFeatureSchema);
        }
        let identity = CognitiveIdentity::try_new(snapshot.identity, inputs.generation)
            .map_err(|_| StateError::IncompleteIdentity)?;
        let world_features = BoundedLatent::from_values(
            "world_features",
            SignalFreshness::Fresh,
            snapshot.features.values().to_vec(),
            FEATURE_CAPACITY,
        )?;
        let workload = BoundedLatent::from_region("workload", inputs.workload)?;
        let memory = BoundedLatent::from_region("memory", inputs.memory)?;
        let scheduling = BoundedLatent::from_region("scheduling", inputs.scheduling)?;
        let visual = BoundedLatent::from_region("visual", inputs.visual)?;
        let io_network = BoundedLatent::from_region("io_network", inputs.io_network)?;
        let media = BoundedLatent::from_region("media", inputs.media)?;
        let energy_thermal = BoundedLatent::from_region("energy_thermal", inputs.energy_thermal)?;
        let survival = BoundedLatent::from_region("survival", inputs.survival)?;
        let temporal_causal =
            BoundedLatent::from_region("temporal_causal", inputs.temporal_causal)?;
        let learned = match inputs.learned {
            Some(projection) => {
                if projection.schema_version != LEARNED_PROJECTION_SCHEMA_VERSION {
                    return Err(StateError::LearnedSchemaMismatch);
                }
                BoundedLatent::from_values(
                    "learned",
                    SignalFreshness::Fresh,
                    projection.values,
                    LATENT_DIM,
                )?
            }
            None => BoundedLatent::from_values(
                "learned",
                SignalFreshness::Unavailable,
                Vec::new(),
                LATENT_DIM,
            )?,
        };
        validate_legacy(inputs.legacy)?;

        let freshness = FreshnessVector {
            workload: workload.freshness(),
            memory: memory.freshness(),
            scheduling: scheduling.freshness(),
            visual: visual.freshness(),
            io_network: io_network.freshness(),
            media: media.freshness(),
            energy_thermal: energy_thermal.freshness(),
            survival: survival.freshness(),
            temporal_causal: temporal_causal.freshness(),
            learned: learned.freshness(),
        };
        Ok(Self {
            identity,
            schema_version: UNIFIED_STATE_SCHEMA_VERSION,
            feature_schema: snapshot.features.schema_version,
            world_features,
            workload,
            memory,
            scheduling,
            visual,
            io_network,
            media,
            energy_thermal,
            survival,
            temporal_causal,
            learned,
            uncertainty: UncertaintyVector::from_freshness(freshness),
            freshness,
            legacy: inputs.legacy,
        })
    }

    pub fn legacy_core_signals(&self) -> LegacyCoreSignals {
        self.legacy
    }
}

fn validate_legacy(signals: LegacyCoreSignals) -> Result<(), StateError> {
    for (name, value) in [
        ("pressure", signals.pressure),
        ("ram_occupancy", signals.ram_occupancy),
        ("compressor", signals.compressor),
    ] {
        if value.is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value)) {
            return Err(StateError::InvalidLegacySignal(name));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateError {
    CapabilityRevisionMismatch,
    IncompleteIdentity,
    UnsupportedFeatureSchema,
    LearnedSchemaMismatch,
    NonFiniteRegion(&'static str),
    RegionTooLarge(&'static str),
    UnavailableRegionHasValues(&'static str),
    InvalidLegacySignal(&'static str),
}
