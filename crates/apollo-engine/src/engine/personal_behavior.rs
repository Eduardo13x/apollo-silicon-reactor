//! An opt-in, user-session-owned model of *demonstrated* working approaches.
//!
//! This is a pure advisory library. Creating it does not start a collector;
//! nothing here executes a plan, grants OS permissions or publishes to root.
//! A future authenticated per-UID broker is responsible for creating runtime
//! grants and for handling personal persistence.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub const BEHAVIOR_SCHEMA: u16 = 1;
pub const MAX_BEHAVIOR_SOURCES: usize = 32;
pub const MAX_BEHAVIOR_EVENTS: usize = 512;
pub const MAX_BEHAVIOR_CORRECTIONS: usize = 64;
pub const MAX_BEHAVIOR_STATE_BYTES: usize = 256 * 1024;
const MAX_SOURCE_BYTES: usize = 64;
const MAX_EVIDENCE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkTask {
    Plan,
    Research,
    Implement,
    Debug,
    Review,
    Communicate,
    Learn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkContext {
    Normal,
    Ambiguous,
    TimeConstrained,
    Incident,
    Collaborative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkStrategy {
    Explore,
    GatherEvidence,
    Outline,
    Prototype,
    Implement,
    Test,
    Consult,
    Delegate,
    Pause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Feedback {
    Helpful,
    Unhelpful,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExampleOrigin {
    UserDemonstration,
    ApolloSuggested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorExample {
    pub event_id: u64,
    pub source_id: String,
    pub source_revision: u64,
    pub source_sequence: u64,
    pub task: WorkTask,
    pub context: WorkContext,
    pub strategy: WorkStrategy,
    pub origin: ExampleOrigin,
    pub feedback: Feedback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CorrectionKind {
    Prefer,
    Avoid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorCorrection {
    pub source_id: String,
    pub source_revision: u64,
    pub task: WorkTask,
    pub context: WorkContext,
    pub strategy: WorkStrategy,
    pub kind: CorrectionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceState {
    id: String,
    revision: u64,
    last_sequence: u64,
}

/// A grant is held *only* in memory. Deserializing observations does not
/// reactivate collection, learning, or disclosure across a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeGrant {
    revision: u64,
    learn: bool,
    recommend: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BehaviorError {
    InvalidSource,
    InvalidRevision,
    ScopeDenied,
    SourceRevisionMismatch,
    ReplayedEvent,
    InvalidEvent,
    CapacityExceeded,
    UnsupportedSchema,
    InvalidState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorModel {
    schema_version: u16,
    sources: Vec<SourceState>,
    events: Vec<BehaviorExample>,
    corrections: Vec<BehaviorCorrection>,
    #[serde(skip)]
    runtime_grants: HashMap<String, RuntimeGrant>,
}

impl Default for BehaviorModel {
    fn default() -> Self {
        Self {
            schema_version: BEHAVIOR_SCHEMA,
            sources: Vec::new(),
            events: Vec::new(),
            corrections: Vec::new(),
            runtime_grants: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdviceBasis {
    Demonstrated,
    ExplicitPreference,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Imitation {
    pub strategy: WorkStrategy,
    pub basis: AdviceBasis,
    pub demonstrations: u16,
    pub helpful_feedback: u16,
    pub unhelpful_feedback: u16,
    pub evidence_ids: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentSuggestion {
    pub strategy: WorkStrategy,
    /// Descriptive user feedback only, never a causal improvement estimate.
    pub favorable_feedback: u16,
    pub evidence_ids: Vec<u64>,
    pub hypothesis_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorAdvice {
    pub task: WorkTask,
    pub context: WorkContext,
    pub imitation: Option<Imitation>,
    pub experiment: Option<ExperimentSuggestion>,
    pub insufficient_evidence: bool,
}

impl BehaviorModel {
    /// Must be invoked by a trusted, authenticated user-session owner after
    /// checking a specific source/purpose grant. This method does not perform
    /// macOS identity verification itself.
    pub fn authorize_source(
        &mut self,
        source_id: &str,
        source_revision: u64,
        learn: bool,
        recommend: bool,
    ) -> Result<(), BehaviorError> {
        validate_source(source_id)?;
        if source_revision == 0 {
            return Err(BehaviorError::InvalidRevision);
        }
        if let Some(existing) = self.sources.iter().find(|s| s.id == source_id) {
            if existing.revision != source_revision {
                return Err(BehaviorError::SourceRevisionMismatch);
            }
        } else {
            if self.sources.len() >= MAX_BEHAVIOR_SOURCES {
                return Err(BehaviorError::CapacityExceeded);
            }
            self.sources.push(SourceState {
                id: source_id.to_owned(),
                revision: source_revision,
                last_sequence: 0,
            });
        }
        self.runtime_grants.insert(
            source_id.to_owned(),
            RuntimeGrant {
                revision: source_revision,
                learn,
                recommend,
            },
        );
        Ok(())
    }

    pub fn learn(&mut self, event: BehaviorExample) -> Result<(), BehaviorError> {
        let idx = self.allowed_source(&event.source_id, event.source_revision, true, false)?;
        if event.event_id == 0 || event.source_sequence == 0 {
            return Err(BehaviorError::InvalidEvent);
        }
        if event.source_sequence <= self.sources[idx].last_sequence
            || self
                .events
                .iter()
                .any(|sample| sample.event_id == event.event_id)
        {
            return Err(BehaviorError::ReplayedEvent);
        }
        if self.events.len() >= MAX_BEHAVIOR_EVENTS {
            return Err(BehaviorError::CapacityExceeded);
        }
        self.sources[idx].last_sequence = event.source_sequence;
        self.events.push(event);
        Ok(())
    }

    /// Explicit user corrections take precedence over observed frequency.
    /// They are bound to a source so forgetting a source removes its influence.
    pub fn correct(&mut self, correction: BehaviorCorrection) -> Result<(), BehaviorError> {
        self.allowed_source(
            &correction.source_id,
            correction.source_revision,
            true,
            false,
        )?;
        if let Some(slot) = self.corrections.iter_mut().find(|item| {
            item.source_id == correction.source_id
                && item.task == correction.task
                && item.context == correction.context
                && item.strategy == correction.strategy
        }) {
            *slot = correction;
            return Ok(());
        }
        if self.corrections.len() >= MAX_BEHAVIOR_CORRECTIONS {
            return Err(BehaviorError::CapacityExceeded);
        }
        self.corrections.push(correction);
        Ok(())
    }

    pub fn clear_correction(
        &mut self,
        source_id: &str,
        source_revision: u64,
        task: WorkTask,
        context: WorkContext,
        strategy: WorkStrategy,
    ) -> Result<bool, BehaviorError> {
        self.allowed_source(source_id, source_revision, true, false)?;
        let before = self.corrections.len();
        self.corrections.retain(|item| {
            !(item.source_id == source_id
                && item.task == task
                && item.context == context
                && item.strategy == strategy)
        });
        Ok(before != self.corrections.len())
    }

    /// Revoke and forget in one operation, including derived corrections.
    pub fn forget_source(&mut self, source_id: &str) -> bool {
        let before = self.sources.len();
        self.runtime_grants.remove(source_id);
        self.sources.retain(|item| item.id != source_id);
        self.events.retain(|item| item.source_id != source_id);
        self.corrections.retain(|item| item.source_id != source_id);
        before != self.sources.len()
    }

    /// Revoke a source's live permission without deleting evidence. Retained
    /// examples remain inaccessible until the current user grants it again.
    /// Neither revocation nor this runtime grant is serialized.
    pub fn revoke_source(&mut self, source_id: &str) -> bool {
        self.runtime_grants.remove(source_id).is_some()
    }

    pub fn live_grants(&self) -> usize {
        self.runtime_grants.len()
    }

    /// Broker-only purpose check for additional user-owned evidence stores.
    /// The source label itself is never an authentication credential.
    pub fn permits_learning(&self, source_id: &str, source_revision: u64) -> bool {
        self.allowed_source(source_id, source_revision, true, false)
            .is_ok()
    }

    pub fn permits_recommending(&self, source_id: &str, source_revision: u64) -> bool {
        self.allowed_source(source_id, source_revision, false, true)
            .is_ok()
    }

    /// Persistence consistency only: the registered source is not a runtime
    /// Learn or Recommend grant, and callers MUST NOT use this to authorize
    /// disclosure or behavior collection.
    pub fn has_registered_source(&self, source_id: &str, revision: u64) -> bool {
        self.sources
            .iter()
            .any(|source| source.id == source_id && source.revision == revision)
    }

    pub fn forget_all(&mut self) {
        *self = Self::default();
    }

    /// Retain recorded observations but stop any use until the source is
    /// explicitly authorized again. Call on logout, lock, or permission loss.
    pub fn suspend_all(&mut self) {
        self.runtime_grants.clear();
    }

    /// Advisory only. No recommendations are available for sources without
    /// current Recommend scope, even when their examples remain persisted.
    pub fn advise(&self, task: WorkTask, context: WorkContext) -> BehaviorAdvice {
        let accessible: HashSet<&str> = self
            .runtime_grants
            .iter()
            .filter(|(id, grant)| {
                grant.recommend
                    && self
                        .sources
                        .iter()
                        .any(|s| s.id == **id && s.revision == grant.revision)
            })
            .map(|(id, _)| id.as_str())
            .collect();
        let eligible = self
            .events
            .iter()
            .filter(|e| {
                e.task == task && e.context == context && accessible.contains(e.source_id.as_str())
            })
            .collect::<Vec<_>>();
        let overrides = self
            .corrections
            .iter()
            .filter(|c| {
                c.task == task && c.context == context && accessible.contains(c.source_id.as_str())
            })
            .collect::<Vec<_>>();
        let avoid: HashSet<WorkStrategy> = overrides
            .iter()
            .filter(|c| c.kind == CorrectionKind::Avoid)
            .map(|c| c.strategy)
            .collect();
        let prefer: HashSet<WorkStrategy> = overrides
            .iter()
            .filter(|c| c.kind == CorrectionKind::Prefer && !avoid.contains(&c.strategy))
            .map(|c| c.strategy)
            .collect();

        let mut counts: HashMap<WorkStrategy, (usize, usize, usize)> = HashMap::new();
        for event in &eligible {
            if event.origin != ExampleOrigin::UserDemonstration {
                continue;
            }
            let entry = counts.entry(event.strategy).or_default();
            entry.0 += 1;
            entry.1 += usize::from(event.feedback == Feedback::Helpful);
            entry.2 += usize::from(event.feedback == Feedback::Unhelpful);
        }
        let chosen = prefer
            .iter()
            .copied()
            .min()
            .map(|s| (s, AdviceBasis::ExplicitPreference))
            .or_else(|| {
                counts
                    .iter()
                    .filter(|(strategy, _)| !avoid.contains(strategy))
                    .max_by(|(sa, a), (sb, b)| a.0.cmp(&b.0).then_with(|| sb.cmp(sa)))
                    .map(|(strategy, _)| (*strategy, AdviceBasis::Demonstrated))
            });
        let imitation = chosen.map(|(strategy, basis)| {
            let (seen, helpful, unhelpful) = counts.get(&strategy).copied().unwrap_or_default();
            Imitation {
                strategy,
                basis,
                demonstrations: count_u16(seen),
                helpful_feedback: count_u16(helpful),
                unhelpful_feedback: count_u16(unhelpful),
                evidence_ids: evidence_for(&eligible, strategy, true),
            }
        });

        // An alternate approach is a *trial candidate* only if explicitly
        // rated helpful at least twice. Its benefit is not causally proven.
        let experiment = imitation.as_ref().and_then(|baseline| {
            let mut alternatives = counts
                .iter()
                .filter(|(strategy, (_, helpful, unhelpful))| {
                    **strategy != baseline.strategy
                        && !avoid.contains(strategy)
                        && *helpful >= 2
                        && *unhelpful == 0
                })
                .collect::<Vec<_>>();
            alternatives.sort_by(|(sa, a), (sb, b)| b.1.cmp(&a.1).then_with(|| sa.cmp(sb)));
            alternatives
                .first()
                .map(|(strategy, (_, helpful, _))| ExperimentSuggestion {
                    strategy: **strategy,
                    favorable_feedback: count_u16(*helpful),
                    evidence_ids: evidence_for(&eligible, **strategy, true),
                    hypothesis_only: true,
                })
        });
        BehaviorAdvice {
            task,
            context,
            insufficient_evidence: imitation.is_none(),
            imitation,
            experiment,
        }
    }

    /// Exact source/revision dependencies for a *fictional* routine generated
    /// from an already-filtered piece of advice. This returns no authority.
    /// The broker must independently require a separate Simulate grant for
    /// EVERY returned scope immediately before a synthetic replay.
    ///
    /// Include explicit corrections, even when the preferred strategy has no
    /// event IDs: a correction may determine/avoid a recommended strategy.
    /// Do not interpret an absent event as an anonymous/grant-free source.
    pub fn declared_advice_scopes(&self, advice: &BehaviorAdvice) -> Option<Vec<(String, u64)>> {
        if advice.insufficient_evidence || advice.imitation.is_none() {
            return None;
        }
        let mut scopes = BTreeSet::new();
        let ids = advice
            .imitation
            .iter()
            .flat_map(|item| item.evidence_ids.iter())
            .chain(
                advice
                    .experiment
                    .iter()
                    .flat_map(|item| item.evidence_ids.iter()),
            );
        for id in ids {
            let event = self.events.iter().find(|event| event.event_id == *id)?;
            if event.task != advice.task
                || event.context != advice.context
                || event.origin != ExampleOrigin::UserDemonstration
                || !self.permits_recommending(&event.source_id, event.source_revision)
            {
                return None;
            }
            scopes.insert((event.source_id.clone(), event.source_revision));
        }
        // IMPORTANT: `evidence_ids` is a DISPLAY SAMPLE capped at eight IDs,
        // whereas advise() chooses a strategy using ALL eligible historical
        // demonstrations and competing strategies in this task/context.
        // Never turn that presentation cap into an authorization cap: an old
        // source that contributed to the aggregate counts must still grant
        // Simulate, even if none of its event IDs were displayed.
        for event in self.events.iter().filter(|event| {
            event.task == advice.task
                && event.context == advice.context
                && event.origin == ExampleOrigin::UserDemonstration
                && self.permits_recommending(&event.source_id, event.source_revision)
        }) {
            scopes.insert((event.source_id.clone(), event.source_revision));
        }
        // An explicit `Avoid` may have excluded another otherwise eligible
        // strategy. Treat ALL current corrections in this task/context as
        // contributors rather than leaking the derived preference without
        // their own separate Simulate authorization.
        for correction in self.corrections.iter().filter(|correction| {
            correction.task == advice.task
                && correction.context == advice.context
                && self.permits_recommending(&correction.source_id, correction.source_revision)
        }) {
            scopes.insert((correction.source_id.clone(), correction.source_revision));
        }
        if scopes.is_empty() {
            return None;
        }
        Some(scopes.into_iter().collect())
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Read-only broker health can disclose only demonstrations whose exact
    /// source/revision currently has Recommend consent. A stored count after
    /// revoke or restart would reveal private metadata without a live grant.
    pub fn recommend_visible_event_count(&self) -> usize {
        self.events
            .iter()
            .filter(|event| self.permits_recommending(&event.source_id, event.source_revision))
            .count()
    }

    pub fn to_json(&self) -> Result<String, BehaviorError> {
        let data = serde_json::to_string(self).map_err(|_| BehaviorError::InvalidState)?;
        if data.len() > MAX_BEHAVIOR_STATE_BYTES {
            return Err(BehaviorError::CapacityExceeded);
        }
        Ok(data)
    }

    pub fn from_json(data: &str) -> Result<Self, BehaviorError> {
        if data.len() > MAX_BEHAVIOR_STATE_BYTES {
            return Err(BehaviorError::CapacityExceeded);
        }
        let mut state: Self =
            serde_json::from_str(data).map_err(|_| BehaviorError::InvalidState)?;
        if state.schema_version != BEHAVIOR_SCHEMA {
            return Err(BehaviorError::UnsupportedSchema);
        }
        state.validate_restored()?;
        // Never accept grants from imported state, including an old instance.
        state.runtime_grants.clear();
        Ok(state)
    }

    fn allowed_source(
        &self,
        source_id: &str,
        revision: u64,
        learn: bool,
        recommend: bool,
    ) -> Result<usize, BehaviorError> {
        let index = self
            .sources
            .iter()
            .position(|s| s.id == source_id)
            .ok_or(BehaviorError::ScopeDenied)?;
        let grant = self
            .runtime_grants
            .get(source_id)
            .ok_or(BehaviorError::ScopeDenied)?;
        if grant.revision != revision || self.sources[index].revision != revision {
            return Err(BehaviorError::SourceRevisionMismatch);
        }
        if (learn && !grant.learn) || (recommend && !grant.recommend) {
            return Err(BehaviorError::ScopeDenied);
        }
        Ok(index)
    }

    fn validate_restored(&self) -> Result<(), BehaviorError> {
        if self.sources.len() > MAX_BEHAVIOR_SOURCES
            || self.events.len() > MAX_BEHAVIOR_EVENTS
            || self.corrections.len() > MAX_BEHAVIOR_CORRECTIONS
        {
            return Err(BehaviorError::CapacityExceeded);
        }
        let mut sources = HashMap::new();
        for source in &self.sources {
            validate_source(&source.id)?;
            if source.revision == 0
                || sources
                    .insert(source.id.as_str(), (source.revision, source.last_sequence))
                    .is_some()
            {
                return Err(BehaviorError::InvalidState);
            }
        }
        let mut event_ids = HashSet::new();
        let mut last_seen = HashMap::<&str, u64>::new();
        for event in &self.events {
            let Some((revision, max_sequence)) = sources.get(event.source_id.as_str()) else {
                return Err(BehaviorError::InvalidState);
            };
            if event.event_id == 0
                || event.source_sequence == 0
                || event.source_revision != *revision
                || event.source_sequence > *max_sequence
                || !event_ids.insert(event.event_id)
                || event.source_sequence <= *last_seen.get(event.source_id.as_str()).unwrap_or(&0)
            {
                return Err(BehaviorError::InvalidState);
            }
            last_seen.insert(event.source_id.as_str(), event.source_sequence);
        }
        let mut unique_corrections = HashSet::new();
        for correction in &self.corrections {
            if sources.get(correction.source_id.as_str()).map(|(r, _)| *r)
                != Some(correction.source_revision)
                || !unique_corrections.insert((
                    correction.source_id.as_str(),
                    correction.task,
                    correction.context,
                    correction.strategy,
                ))
            {
                return Err(BehaviorError::InvalidState);
            }
        }
        Ok(())
    }
}

fn validate_source(source_id: &str) -> Result<(), BehaviorError> {
    if source_id.is_empty()
        || source_id.len() > MAX_SOURCE_BYTES
        || !source_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(BehaviorError::InvalidSource);
    }
    Ok(())
}

fn count_u16(value: usize) -> u16 {
    value.min(u16::MAX as usize) as u16
}

fn evidence_for(
    eligible: &[&BehaviorExample],
    strategy: WorkStrategy,
    only_human: bool,
) -> Vec<u64> {
    eligible
        .iter()
        .rev()
        .filter(|event| {
            event.strategy == strategy
                && (!only_human || event.origin == ExampleOrigin::UserDemonstration)
        })
        .take(MAX_EVIDENCE)
        .map(|event| event.event_id)
        .collect()
}
