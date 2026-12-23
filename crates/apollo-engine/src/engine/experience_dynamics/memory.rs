use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::engine::{installation_identity::InstallationId, world_state::WorldIdentity};

use super::*;

pub const NATIVE_SLUGGISHNESS: ExperienceSignalId = ExperienceSignalId(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveScope(u64, u64, u64);

impl From<WorldIdentity> for LiveScope {
    fn from(world: WorldIdentity) -> Self {
        Self(
            world.daemon_epoch,
            world.session_revision,
            world.capability_revision,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct CellKey {
    pub context: ExperienceContextKey,
    pub signal: ExperienceSignalId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct StreamKey {
    source: [u8; 16],
    surface: Option<[u8; 16]>,
    activity: Option<[u8; 16]>,
    source_epoch: u64,
}

impl From<&ExperienceFrame> for StreamKey {
    fn from(frame: &ExperienceFrame) -> Self {
        Self {
            source: frame.context.source,
            surface: frame.context.surface,
            activity: frame.context.activity,
            source_epoch: frame.source_epoch,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Stream {
    pub sequence: u64,
    pub observed_at_ns: u64,
    pub daemon_epoch: u64,
    pub access: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ChainStreamKey {
    context: ExperienceContextKey,
    source_epoch: u64,
    clock_domain: [u8; 16],
}

const CHAIN_RECENT_EPISODES: usize = 32;

#[derive(Debug, Clone)]
struct ChainStream {
    sequence: u64,
    recent_episodes: VecDeque<[u8; 16]>,
    access: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Scale {
    #[serde(skip)]
    pub reference: Option<ExperienceScaleReference>,
    #[serde(with = "identity_tuple")]
    pub identity: WorldIdentity,
    pub mean: f64,
    pub mad: f64,
    pub live_samples: u32,
    pub last_ns: u64,
    pub surprise: Option<f64>,
}

impl Scale {
    fn update(&mut self, value: f64, at_ns: u64, half_life: u64, range: f64) {
        self.reference =
            (self.last_ns != 0 && self.live_samples > 0).then_some(ExperienceScaleReference {
                mean: self.mean,
                absolute_deviation: self.mad,
                live_samples: self.live_samples,
            });
        let distance = (value - self.mean).abs();
        self.live_samples = self.live_samples.saturating_add(1);
        self.surprise = (self.live_samples >= 8)
            .then(|| (distance / (6.0 * self.mad.max(range * 0.01))).clamp(0.0, 1.0));
        let alpha = if self.last_ns == 0 {
            0.1
        } else {
            1.0 - 2.0_f64.powf(-((at_ns - self.last_ns) as f64) / half_life as f64)
        };
        self.mean += alpha * (value - self.mean);
        self.mad += alpha * (distance - self.mad);
        self.last_ns = at_ns;
    }

    fn reset_live(&mut self) {
        self.reference = None;
        self.live_samples = 0;
        self.last_ns = 0;
        self.surprise = None;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Cell {
    pub live_generation: u64,
    pub source_epoch: u64,
    pub version: u16,
    pub scales: [Option<Scale>; 3],
    pub current: f64,
    pub quality: f64,
    #[serde(default)]
    pub clock_error_ns: Option<u64>,
    pub observed_at_ns: u64,
    #[serde(with = "identity_tuple")]
    pub identity: WorldIdentity,
    pub access: u64,
}

#[derive(Debug, Default)]
struct Cohort {
    signals: BTreeSet<ExperienceSignalId>,
    access: u64,
    source_epoch: u64,
}

#[derive(Debug)]
pub struct ExperienceDynamics {
    pub(super) installation: InstallationId,
    pub(super) registry: ExperienceRegistry,
    pub(super) registry_revision: u64,
    pub(super) access: u64,
    pub(super) cells: BTreeMap<CellKey, Cell>,
    cohorts: BTreeMap<ExperienceContextKey, Cohort>,
    cell_lru: BTreeSet<(u64, CellKey)>,
    cohort_lru: BTreeSet<(u64, ExperienceContextKey)>,
    pub(super) streams: BTreeMap<StreamKey, Stream>,
    stream_lru: BTreeSet<(u64, StreamKey)>,
    chain_streams: BTreeMap<ChainStreamKey, ChainStream>,
    chain_access: u64,
    live_scope: Option<LiveScope>,
    live_generation: u64,
    stats: ExperienceDynamicsStatus,
}

impl ExperienceDynamics {
    pub fn new(installation: InstallationId) -> Self {
        let mut result = Self {
            installation,
            registry: ExperienceRegistry::default(),
            registry_revision: 0,
            access: 0,
            cells: BTreeMap::new(),
            cohorts: BTreeMap::new(),
            cell_lru: BTreeSet::new(),
            cohort_lru: BTreeSet::new(),
            streams: BTreeMap::new(),
            stream_lru: BTreeSet::new(),
            chain_streams: BTreeMap::new(),
            chain_access: 0,
            live_scope: None,
            live_generation: 1,
            stats: ExperienceDynamicsStatus::default(),
        };
        // Native perception is explicitly a window proxy, not input-to-display latency.
        let _ = result.register(ExperienceSignalDescriptor {
            schema_version: 1,
            id: NATIVE_SLUGGISHNESS,
            version: 1,
            unit: ExperienceUnit::Fraction,
            precision: ExperiencePrecision::Proxy,
            direction: ExperiencePreference::Lower,
            minimum: 0.0,
            maximum: 1.0,
            max_age_ns: 20_000_000_000,
            cost_class: 0,
        });
        result
    }

    pub fn register(
        &mut self,
        descriptor: ExperienceSignalDescriptor,
    ) -> Result<RegistryChange, ExperienceError> {
        let next = self
            .registry_revision
            .checked_add(1)
            .ok_or(ExperienceError::Exhausted)?;
        let change = self.registry.register(descriptor)?;
        if change != RegistryChange::Unchanged {
            self.registry_revision = next;
        }
        if change == RegistryChange::Updated {
            // Schema changes are a cold path; normal ingestion never scans the registry/cells.
            let removed: Vec<_> = self
                .cells
                .keys()
                .filter(|key| key.signal == descriptor.id)
                .copied()
                .collect();
            for key in removed {
                self.remove_cell(key);
            }
        }
        Ok(change)
    }

    pub fn ingest(
        &mut self,
        frame: &ExperienceFrame,
        current: WorldIdentity,
    ) -> Result<(), ExperienceError> {
        match self.ingest_validated(frame, current) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.stats.refused = self.stats.refused.saturating_add(1);
                Err(error)
            }
        }
    }

    /// Admit a cooperative temporal trace under the existing world identity.
    /// Hypothetical and producer-local evidence may be described but cannot
    /// update measured stage baselines or grant authority to the Core.
    pub fn observe_chain(
        &mut self,
        trace: &ExperienceTrace,
        current: WorldIdentity,
    ) -> Result<ExperienceChainSummary, ExperienceError> {
        let result = self.observe_chain_validated(trace, current);
        if result.is_err() {
            self.stats.trace_refused = self.stats.trace_refused.saturating_add(1);
        }
        result
    }

    fn observe_chain_validated(
        &mut self,
        trace: &ExperienceTrace,
        current: WorldIdentity,
    ) -> Result<ExperienceChainSummary, ExperienceError> {
        if !self.installation.is_known()
            || current.daemon_epoch == 0
            || current.capability_revision == 0
            || current.revision == 0
            || trace.identity != current
        {
            return Err(ExperienceError::Identity);
        }
        if current.kill_switch || current.sleeping {
            self.invalidate_live();
            return Err(ExperienceError::Identity);
        }
        let chain = trace.clone().interpret()?;
        // A new scope is a new replay domain, but reject malformed/unknown
        // frames *before* touching the previously valid scope. The aligned
        // frame will perform the transition in ingest_validated; unaligned
        // traces commit that boundary only after all trace checks pass.
        let scope_changed = self.live_scope != Some(current.into());
        if scope_changed && self.live_scope.is_some() && self.live_generation == u64::MAX {
            return Err(ExperienceError::Exhausted);
        }
        let key = ChainStreamKey {
            context: trace.context,
            source_epoch: trace.source_epoch,
            clock_domain: trace.clock_domain,
        };
        if !scope_changed {
            if let Some(previous) = self.chain_streams.get(&key) {
                if previous.sequence >= trace.sequence
                    || previous.recent_episodes.contains(&trace.episode_id)
                {
                    self.stats.trace_replayed = self.stats.trace_replayed.saturating_add(1);
                    return Err(ExperienceError::Replay);
                }
            }
        }
        let next_access = self
            .chain_access
            .checked_add(1)
            .ok_or(ExperienceError::Exhausted)?;
        if let Some(frame) = chain.to_frame() {
            // Validate the stage registry before any descriptor mutation. The
            // existing ingest path owns all lifecycle and stream replay gates.
            let descriptors: Vec<_> = chain
                .descriptors()
                .into_iter()
                .filter(|descriptor| frame.values.iter().any(|value| value.id == descriptor.id))
                .collect();
            let new_count = descriptors
                .iter()
                .filter(|d| self.registry.get(d.id).is_none())
                .count();
            if self.registry.len() + new_count > MAX_EXPERIENCE_SIGNALS {
                return Err(ExperienceError::Capacity);
            }
            if self.access == u64::MAX
                || self.live_generation == 0
                || self.registry_revision > u64::MAX - new_count as u64
            {
                return Err(ExperienceError::Exhausted);
            }
            for descriptor in &descriptors {
                if self
                    .registry
                    .get(descriptor.id)
                    .is_some_and(|prior| prior != descriptor)
                {
                    return Err(ExperienceError::IncompatibleDescriptor);
                }
            }
            // Dynamic stages are never self-authorizing. Producers may use a
            // registered numeric capability but cannot create unknown ones.
            for value in &frame.values {
                let observed_at_ns = value.observed_at_ns.unwrap_or(frame.observed_at_ns);
                let descriptor = self
                    .registry
                    .get(value.id)
                    .or_else(|| descriptors.iter().find(|d| d.id == value.id))
                    .ok_or(ExperienceError::UnknownSignal)?;
                if value.version != descriptor.version {
                    return Err(ExperienceError::WrongVersion);
                }
                if value.unit != descriptor.unit {
                    return Err(ExperienceError::WrongUnit);
                }
                if value.precision != descriptor.precision {
                    return Err(ExperienceError::WrongPrecision);
                }
                if !value.value.is_finite()
                    || value.value < descriptor.minimum
                    || value.value > descriptor.maximum
                {
                    return Err(ExperienceError::InvalidValue);
                }
                if value.clock_error_ns > EXPERIENCE_SCALE_NS[2]
                    || value.aggregation_ns == 0
                    || value.aggregation_ns > EXPERIENCE_SCALE_NS[2]
                    || observed_at_ns == 0
                    || observed_at_ns > frame.observed_at_ns
                    || frame.received_at_ns < observed_at_ns
                    || frame.received_at_ns - observed_at_ns > descriptor.max_age_ns
                {
                    return Err(ExperienceError::InvalidFrame);
                }
            }
            // Frame freshness/clock and monotonically increasing sequence must
            // be valid before expanding the registry with newly observed types.
            if !scope_changed {
                if let Some(stream) = self.streams.get(&StreamKey::from(&frame)) {
                    if frame.sequence <= stream.sequence {
                        return Err(ExperienceError::Replay);
                    }
                    if stream.daemon_epoch == current.daemon_epoch
                        && frame.observed_at_ns <= stream.observed_at_ns
                    {
                        return Err(ExperienceError::NonForwardTime);
                    }
                }
            }
            if frame.values.iter().any(|v| {
                v.aggregation_ns == 0
                    || frame.received_at_ns < frame.observed_at_ns
                    || frame.received_at_ns - frame.observed_at_ns > MAX_CHAIN_AGE_NS
            }) {
                return Err(ExperienceError::InvalidTrace);
            }
            for value in &frame.values {
                let observed_at_ns = value.observed_at_ns.unwrap_or(frame.observed_at_ns);
                let key = CellKey {
                    context: frame.context,
                    signal: value.id,
                };
                if !scope_changed
                    && self.cells.get(&key).is_some_and(|cell| {
                        cell.live_generation == self.live_generation
                            && cell.source_epoch == frame.source_epoch
                            && observed_at_ns <= cell.observed_at_ns
                    })
                {
                    return Err(ExperienceError::NonForwardTime);
                }
            }
            for descriptor in descriptors {
                if self.registry.get(descriptor.id).is_none() {
                    self.register(descriptor)?;
                }
            }
            self.ingest(&frame, current)?;
        } else {
            if scope_changed {
                self.invalidate_live();
                self.streams.clear();
                self.stream_lru.clear();
                self.live_scope = Some(current.into());
            }
            if chain.summary.aligned_to_host {
                self.stats.trace_withheld = self.stats.trace_withheld.saturating_add(1);
            } else {
                self.stats.trace_unaligned = self.stats.trace_unaligned.saturating_add(1);
            }
        }
        if self.chain_streams.len() == MAX_EXPERIENCE_STREAMS
            && !self.chain_streams.contains_key(&key)
        {
            if let Some((&victim, _)) = self
                .chain_streams
                .iter()
                .min_by_key(|(_, stream)| stream.access)
            {
                self.chain_streams.remove(&victim);
                self.stats.trace_evicted = self.stats.trace_evicted.saturating_add(1);
            }
        }
        let mut recent_episodes = self
            .chain_streams
            .remove(&key)
            .map(|previous| previous.recent_episodes)
            .unwrap_or_default();
        if recent_episodes.len() == CHAIN_RECENT_EPISODES {
            recent_episodes.pop_front();
        }
        recent_episodes.push_back(trace.episode_id);
        self.chain_streams.insert(
            key,
            ChainStream {
                sequence: trace.sequence,
                recent_episodes,
                access: next_access,
            },
        );
        self.chain_access = next_access;
        self.stats.traces = self.stats.traces.saturating_add(1);
        self.stats.latest_chain = Some(chain.summary);
        Ok(chain.summary)
    }

    fn ingest_validated(
        &mut self,
        frame: &ExperienceFrame,
        current: WorldIdentity,
    ) -> Result<(), ExperienceError> {
        if !self.installation.is_known() {
            return Err(ExperienceError::UnknownOrigin);
        }
        if frame.identity != current
            || current.daemon_epoch == 0
            || current.revision == 0
            || current.capability_revision == 0
            || current.kill_switch
            || current.sleeping
        {
            return Err(ExperienceError::Identity);
        }
        if frame.schema_version != 1
            || !frame.context.valid()
            || frame.context.workload != current.workload_id
            || frame.sequence == 0
            || frame.source_epoch == 0
            || frame.observed_at_ns == 0
            || frame.received_at_ns < frame.observed_at_ns
            || !frame.quality.is_finite()
            || !(0.0..=1.0).contains(&frame.quality)
            || frame.quality == 0.0
            || frame.values.is_empty()
            || frame.values.len() > MAX_FRAME_SIGNALS
        {
            return Err(ExperienceError::InvalidFrame);
        }
        let access = self
            .access
            .checked_add(1)
            .ok_or(ExperienceError::Exhausted)?;
        if self.live_generation == 0 {
            return Err(ExperienceError::Exhausted);
        }
        let scope_changed = self.live_scope != Some(LiveScope::from(current));
        let stream_key = StreamKey::from(frame);
        if !scope_changed {
            if let Some(stream) = self.streams.get(&stream_key) {
                if frame.sequence <= stream.sequence {
                    return Err(ExperienceError::Replay);
                }
                if stream.daemon_epoch == current.daemon_epoch
                    && frame.observed_at_ns <= stream.observed_at_ns
                {
                    return Err(ExperienceError::NonForwardTime);
                }
            }
        }
        let mut ids = BTreeSet::new();
        // Validate the entire frame before consuming its sequence or updating any baseline.
        for value in &frame.values {
            let observed_at_ns = value.observed_at_ns.unwrap_or(frame.observed_at_ns);
            self.stats.cells_examined = self.stats.cells_examined.saturating_add(1);
            if !ids.insert(value.id) {
                return Err(ExperienceError::InvalidFrame);
            }
            let descriptor = self
                .registry
                .get(value.id)
                .ok_or(ExperienceError::UnknownSignal)?;
            if value.version != descriptor.version {
                return Err(ExperienceError::WrongVersion);
            }
            if value.unit != descriptor.unit {
                return Err(ExperienceError::WrongUnit);
            }
            if value.precision != descriptor.precision {
                return Err(ExperienceError::WrongPrecision);
            }
            if !value.value.is_finite()
                || value.value < descriptor.minimum
                || value.value > descriptor.maximum
            {
                return Err(ExperienceError::InvalidValue);
            }
            if observed_at_ns == 0
                || observed_at_ns > frame.observed_at_ns
                || frame.received_at_ns - observed_at_ns > descriptor.max_age_ns
                || value.aggregation_ns == 0
                || value.aggregation_ns > EXPERIENCE_SCALE_NS[2]
                || value.clock_error_ns > EXPERIENCE_SCALE_NS[2]
            {
                return Err(ExperienceError::InvalidFrame);
            }
            let key = CellKey {
                context: frame.context,
                signal: value.id,
            };
            if !scope_changed
                && self.cells.get(&key).is_some_and(|cell| {
                    cell.live_generation == self.live_generation
                        && cell.source_epoch == frame.source_epoch
                        && observed_at_ns <= cell.observed_at_ns
                })
            {
                return Err(ExperienceError::NonForwardTime);
            }
        }
        if scope_changed {
            if self.live_scope.is_some() && self.live_generation == u64::MAX {
                return Err(ExperienceError::Exhausted);
            }
            self.invalidate_live();
            self.streams.clear();
            self.stream_lru.clear();
            self.live_scope = Some(current.into());
        }
        self.access = access;
        if !self.cohorts.contains_key(&frame.context)
            && self.cohorts.len() == MAX_EXPERIENCE_COHORTS
        {
            if let Some((_, context)) = self.cohort_lru.first().copied() {
                let signals: Vec<_> = self.cohorts[&context].signals.iter().copied().collect();
                for signal in signals {
                    self.remove_cell(CellKey { context, signal });
                }
                self.stats.cohorts_evicted = self.stats.cohorts_evicted.saturating_add(1);
            }
        }
        for value in &frame.values {
            let observed_at_ns = value.observed_at_ns.unwrap_or(frame.observed_at_ns);
            let key = CellKey {
                context: frame.context,
                signal: value.id,
            };
            if !self.cells.contains_key(&key) && self.cells.len() == MAX_EXPERIENCE_CELLS {
                let victim = self.cell_lru.iter().find_map(|(_, candidate)| {
                    self.stats.cells_examined = self.stats.cells_examined.saturating_add(1);
                    (candidate.context != frame.context || !ids.contains(&candidate.signal))
                        .then_some(*candidate)
                });
                if let Some(victim) = victim {
                    self.remove_cell(victim);
                }
            }
            let descriptor = *self
                .registry
                .get(value.id)
                .ok_or(ExperienceError::UnknownSignal)?;
            let cell = self.cells.entry(key).or_insert_with(|| Cell {
                live_generation: self.live_generation,
                source_epoch: frame.source_epoch,
                version: value.version,
                scales: [None; 3],
                current: value.value,
                quality: frame.quality,
                clock_error_ns: Some(value.clock_error_ns),
                observed_at_ns: 0,
                identity: current,
                access,
            });
            self.cell_lru.remove(&(cell.access, key));
            if cell.live_generation != self.live_generation
                || cell.source_epoch != frame.source_epoch
            {
                for scale in cell.scales.iter_mut().flatten() {
                    scale.reset_live();
                }
                cell.live_generation = self.live_generation;
                cell.source_epoch = frame.source_epoch;
            }
            for (i, half_life) in EXPERIENCE_SCALE_NS.into_iter().enumerate() {
                if value.aggregation_ns.max(value.clock_error_ns) > half_life {
                    if let Some(scale) = &mut cell.scales[i] {
                        scale.reference = None;
                    }
                    continue;
                }
                match &mut cell.scales[i] {
                    Some(scale) => {
                        if scale.last_ns != 0
                            && observed_at_ns.saturating_sub(scale.last_ns) > descriptor.max_age_ns
                        {
                            scale.reset_live();
                        }
                        scale.update(
                            value.value,
                            observed_at_ns,
                            half_life,
                            descriptor.maximum - descriptor.minimum,
                        );
                        scale.identity = current;
                    }
                    slot @ None => {
                        *slot = Some(Scale {
                            reference: None,
                            identity: current,
                            mean: value.value,
                            mad: 0.0,
                            live_samples: 1,
                            last_ns: observed_at_ns,
                            surprise: None,
                        })
                    }
                }
            }
            cell.current = value.value;
            cell.quality = frame.quality;
            cell.clock_error_ns = Some(value.clock_error_ns);
            cell.observed_at_ns = observed_at_ns;
            cell.identity = current;
            cell.access = access;
            self.cell_lru.insert((access, key));
            let cohort = self.cohorts.entry(frame.context).or_default();
            self.cohort_lru.remove(&(cohort.access, frame.context));
            cohort.access = access;
            cohort.source_epoch = frame.source_epoch;
            cohort.signals.insert(value.id);
            self.cohort_lru.insert((access, frame.context));
            self.stats.cells_updated = self.stats.cells_updated.saturating_add(1);
        }
        if let Some(previous) = self.streams.remove(&stream_key) {
            self.stream_lru.remove(&(previous.access, stream_key));
        }
        if self.streams.len() == MAX_EXPERIENCE_STREAMS {
            if let Some((at, key)) = self.stream_lru.first().copied() {
                self.stream_lru.remove(&(at, key));
                self.streams.remove(&key);
                self.stats.streams_evicted = self.stats.streams_evicted.saturating_add(1);
            }
        }
        self.streams.insert(
            stream_key,
            Stream {
                sequence: frame.sequence,
                observed_at_ns: frame.observed_at_ns,
                daemon_epoch: current.daemon_epoch,
                access,
            },
        );
        self.stream_lru.insert((access, stream_key));
        self.stats.frames = self.stats.frames.saturating_add(1);
        Ok(())
    }

    fn remove_cell(&mut self, key: CellKey) {
        if let Some(cell) = self.cells.remove(&key) {
            self.cell_lru.remove(&(cell.access, key));
            self.stats.cells_evicted = self.stats.cells_evicted.saturating_add(1);
            if let Some(cohort) = self.cohorts.get_mut(&key.context) {
                cohort.signals.remove(&key.signal);
                if cohort.signals.is_empty() {
                    self.cohort_lru.remove(&(cohort.access, key.context));
                    self.cohorts.remove(&key.context);
                }
            }
        }
    }

    /// Lifecycle boundary only. Historical means survive, but live support does not.
    pub fn invalidate_live(&mut self) {
        self.stats.latest_chain = None;
        self.chain_streams.clear();
        if self.live_scope.is_none() {
            return;
        }
        self.live_generation = self.live_generation.checked_add(1).unwrap_or(0);
        self.live_scope = None;
        self.stats.scope_resets = self.stats.scope_resets.saturating_add(1);
    }

    pub fn snapshot(
        &self,
        current: WorldIdentity,
        context: ExperienceContextKey,
        now_ns: u64,
    ) -> Option<ExperienceSnapshot> {
        if self.live_scope != Some(current.into()) || current.sleeping || current.kill_switch {
            return None;
        }
        let cohort = self.cohorts.get(&context)?;
        let mut snapshot = ExperienceSnapshot {
            schema_version: 1,
            identity: current,
            context,
            registry_revision: self.registry_revision,
            created_at_ns: 0,
            signals: [None; MAX_FRAME_SIGNALS],
        };
        let mut count = 0;
        for signal in &cohort.signals {
            let descriptor = self.registry.get(*signal)?;
            let cell = self.cells.get(&CellKey {
                context,
                signal: *signal,
            })?;
            if cell.live_generation != self.live_generation
                || cell.source_epoch != cohort.source_epoch
                || cell.observed_at_ns == 0
                || cell.observed_at_ns > now_ns
                || now_ns - cell.observed_at_ns > descriptor.max_age_ns
                || !cell.identity.accepts_recent_result_for(current, 2)
            {
                continue;
            }
            if count == MAX_FRAME_SIGNALS {
                break;
            }
            let scales = cell.scales.map(|scale| {
                scale
                    .filter(|s| {
                        s.last_ns != 0
                            && s.last_ns <= now_ns
                            && now_ns - s.last_ns <= descriptor.max_age_ns
                            && s.identity.accepts_recent_result_for(current, 2)
                    })
                    .map(|s| {
                        if s.identity.revision < snapshot.identity.revision {
                            snapshot.identity = s.identity;
                        }
                        ExperienceScaleSummary {
                            reference: s.reference,
                            observed_at_ns: s.last_ns,
                            expires_at_ns: s.last_ns.saturating_add(descriptor.max_age_ns),
                            mean: s.mean,
                            absolute_deviation: s.mad,
                            live_samples: s.live_samples,
                            supported: s.live_samples >= 8,
                            surprise: s.surprise,
                        }
                    })
            });
            snapshot.signals[count] = Some(ExperienceSignalSummary {
                id: *signal,
                version: cell.version,
                unit: descriptor.unit,
                precision: descriptor.precision,
                scales,
                current: cell.current,
                quality: cell.quality,
                clock_error_ns: cell.clock_error_ns,
                observed_at_ns: cell.observed_at_ns,
                expires_at_ns: cell.observed_at_ns.saturating_add(descriptor.max_age_ns),
            });
            snapshot.created_at_ns = snapshot.created_at_ns.max(cell.observed_at_ns);
            if cell.identity.revision < snapshot.identity.revision {
                snapshot.identity = cell.identity;
            }
            count += 1;
        }
        (count > 0).then_some(snapshot)
    }

    pub fn status(&self) -> ExperienceDynamicsStatus {
        ExperienceDynamicsStatus {
            schema_version: 1,
            descriptors: self.registry.len() as u16,
            cohorts: self.cohorts.len() as u16,
            cells: self.cells.len() as u16,
            streams: self.streams.len() as u16,
            trace_streams: self.chain_streams.len() as u16,
            ..self.stats
        }
    }

    pub fn checkpoint(&self) -> Result<ExperienceCheckpoint, ExperienceError> {
        super::checkpoint::encode(self)
    }

    pub fn restore(
        installation: InstallationId,
        checkpoint: &ExperienceCheckpoint,
    ) -> Result<Self, ExperienceError> {
        super::checkpoint::decode(installation, checkpoint)
    }

    pub(super) fn rebuild_indexes(&mut self) -> Result<(), ExperienceError> {
        self.cohorts.clear();
        self.cell_lru.clear();
        self.cohort_lru.clear();
        self.stream_lru.clear();
        for (key, cell) in &mut self.cells {
            cell.live_generation = 0;
            for scale in cell.scales.iter_mut().flatten() {
                scale.reset_live();
            }
            cell.observed_at_ns = 0;
            let cohort = self.cohorts.entry(key.context).or_default();
            if cell.access >= cohort.access {
                cohort.access = cell.access;
                cohort.source_epoch = cell.source_epoch;
            }
            cohort.signals.insert(key.signal);
            self.cell_lru.insert((cell.access, *key));
        }
        if self.cohorts.len() > MAX_EXPERIENCE_COHORTS {
            return Err(ExperienceError::InvalidCheckpoint);
        }
        for (context, cohort) in &self.cohorts {
            self.cohort_lru.insert((cohort.access, *context));
        }
        for (key, stream) in &self.streams {
            self.stream_lru.insert((stream.access, *key));
        }
        Ok(())
    }
}

mod identity_tuple {
    use crate::engine::world_state::WorldIdentity;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(id: &WorldIdentity, serializer: S) -> Result<S::Ok, S::Error> {
        (
            id.daemon_epoch,
            id.revision,
            id.workload_id,
            id.capability_revision,
            id.thermal_revision,
            id.process_revision,
            id.session_revision,
            id.kill_switch,
            id.sleeping,
        )
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<WorldIdentity, D::Error> {
        let (
            daemon_epoch,
            revision,
            workload_id,
            capability_revision,
            thermal_revision,
            process_revision,
            session_revision,
            kill_switch,
            sleeping,
        ) = Deserialize::deserialize(deserializer)?;
        Ok(WorldIdentity {
            daemon_epoch,
            revision,
            workload_id,
            capability_revision,
            thermal_revision,
            process_revision,
            session_revision,
            kill_switch,
            sleeping,
        })
    }
}
