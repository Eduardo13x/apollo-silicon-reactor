//! Receipt-context history. Associations here never claim execution-time cause.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::engine::perceptual::types::{PerceptualId, PerceptualObservation};
use crate::engine::perceptual_regime::{
    analyze_associations, AssociationAnalysis, AssociationAnalysisMetrics, ContentionSnapshot,
    PerceptualRegimeEvidence, MAX_ASSOCIATION_INPUTS, MAX_CONTEXT_CONTENDERS,
};

pub const EXPERIENCE_CONTEXT_TTL_MS: u64 = 15 * 60 * 1_000;
pub const MAX_EXPERIENCE_PRODUCERS: usize = 16;
pub const MAX_EXPERIENCE_STREAMS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExperienceGranularity {
    Individual,
    ReportAggregate,
    ProxyWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CaptureStreamKey {
    producer: PerceptualId,
    surface: Option<PerceptualId>,
    activity: Option<PerceptualId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerceptualCaptureScope {
    pub daemon_epoch: u64,
    pub session_revision: Option<u64>,
    pub capability_revision: u64,
    pub permissions_bits: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerceptualExperienceMetrics {
    pub schema_version: u16,
    pub ingested: u64,
    pub captured: u64,
    pub refused: u64,
    pub replayed: u64,
    pub expired: u64,
    pub evicted: u64,
    pub scope_clears: u64,
    pub retained: u32,
    pub individual_captured: u64,
    pub report_aggregate_captured: u64,
    pub proxy_window_captured: u64,
    pub missing_context: u64,
    pub invalidation_revision: u64,
    pub analysis: AssociationAnalysisMetrics,
}

struct CapturedEvidence {
    received_at_ms: u64,
    granularity: ExperienceGranularity,
    evidence: PerceptualRegimeEvidence,
}

#[derive(Default)]
pub struct PerceptualEvidenceHistory {
    scope: Option<PerceptualCaptureScope>,
    suspended: bool,
    last_now_ms: Option<u64>,
    entries: VecDeque<CapturedEvidence>,
    producers: BTreeMap<PerceptualId, u64>,
    streams: BTreeMap<CaptureStreamKey, (u64, u64)>,
    pub metrics: PerceptualExperienceMetrics,
}

impl PerceptualEvidenceHistory {
    /// Call every cycle, including empty cycles. Restored observations are not
    /// inserted here: their original machine context was not captured.
    pub fn begin_scope(
        &mut self,
        scope: PerceptualCaptureScope,
        now_ms: u64,
        suspended: bool,
    ) -> bool {
        self.metrics.schema_version = 1;
        if suspended {
            return self.suspend();
        }
        let changed = self.scope != Some(scope)
            || self.suspended
            || self.last_now_ms.is_some_and(|last| now_ms < last);
        if changed {
            self.clear();
        }
        self.scope = Some(scope);
        self.suspended = false;
        self.last_now_ms = Some(now_ms);
        self.expire(now_ms);
        changed
    }

    pub fn suspend(&mut self) -> bool {
        if self.suspended {
            return false;
        }
        self.suspended = true;
        self.clear();
        true
    }

    pub const fn is_suspended(&self) -> bool {
        self.suspended
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.producers.clear();
        self.streams.clear();
        self.metrics.retained = 0;
        self.invalidate_analysis();
        self.metrics.scope_clears = self.metrics.scope_clears.saturating_add(1);
    }

    pub fn expire(&mut self, now_ms: u64) {
        if self.last_now_ms.is_some_and(|last| now_ms < last) {
            self.clear();
        }
        self.last_now_ms = Some(now_ms);
        let previous_len = self.entries.len();
        while self.entries.front().is_some_and(|entry| {
            now_ms.saturating_sub(entry.received_at_ms) > EXPERIENCE_CONTEXT_TTL_MS
        }) {
            self.entries.pop_front();
            self.metrics.expired = self.metrics.expired.saturating_add(1);
        }
        self.producers
            .retain(|_, at| now_ms.saturating_sub(*at) <= EXPERIENCE_CONTEXT_TTL_MS);
        self.streams
            .retain(|_, (_, at)| now_ms.saturating_sub(*at) <= EXPERIENCE_CONTEXT_TTL_MS);
        self.metrics.retained = self.entries.len() as u32;
        if self.entries.len() != previous_len {
            self.invalidate_analysis();
        }
    }

    fn invalidate_analysis(&mut self) {
        self.metrics.invalidation_revision = self.metrics.invalidation_revision.saturating_add(1);
        self.metrics.analysis = AssociationAnalysisMetrics::default();
    }

    pub fn refuse_missing_context(&mut self) {
        self.metrics.schema_version = 1;
        self.metrics.ingested = self.metrics.ingested.saturating_add(1);
        self.metrics.refused = self.metrics.refused.saturating_add(1);
        self.metrics.missing_context = self.metrics.missing_context.saturating_add(1);
    }

    pub fn record_at_receipt(
        &mut self,
        observation: PerceptualObservation,
        sequence: u64,
        mut contention: ContentionSnapshot,
        scope: PerceptualCaptureScope,
        now_ms: u64,
        granularity: ExperienceGranularity,
    ) -> bool {
        self.metrics.ingested = self.metrics.ingested.saturating_add(1);
        let header = observation.header();
        let valid_context = scope.daemon_epoch != 0
            && scope.capability_revision != 0
            && scope.session_revision != Some(0)
            && contention.foreground_name_hash != 0
            && contention.total_cpu_percent.is_finite()
            && contention.memory_pressure.is_finite()
            && (0.0..=1.0).contains(&contention.memory_pressure)
            && contention.thermal_level.len() <= 16;
        if self.scope != Some(scope)
            || self.suspended
            || !valid_context
            || sequence == 0
            || header.scope.producer_session_id.bytes() == [0; 16]
            || !observation.admits_to_aggregate()
            || self.last_now_ms.is_some_and(|last| now_ms < last)
            || header.observed_at_ms > now_ms
            || now_ms.saturating_sub(header.observed_at_ms) > EXPERIENCE_CONTEXT_TTL_MS
            || (granularity == ExperienceGranularity::Individual
                && !observation.is_individual_interaction())
        {
            self.metrics.refused = self.metrics.refused.saturating_add(1);
            return false;
        }
        let producer = header.scope.producer_session_id;
        let stream = CaptureStreamKey {
            producer,
            surface: header.scope.surface_session_id,
            activity: header.scope.activity_session_id,
        };
        if self
            .streams
            .get(&stream)
            .is_some_and(|(previous, _)| sequence <= *previous)
        {
            self.metrics.replayed = self.metrics.replayed.saturating_add(1);
            return false;
        }
        if (self.producers.len() == MAX_EXPERIENCE_PRODUCERS
            && !self.producers.contains_key(&producer))
            || (self.streams.len() == MAX_EXPERIENCE_STREAMS && !self.streams.contains_key(&stream))
        {
            self.metrics.refused = self.metrics.refused.saturating_add(1);
            return false;
        }
        let omitted = contention
            .contenders
            .len()
            .saturating_sub(MAX_CONTEXT_CONTENDERS);
        contention.contenders.truncate(MAX_CONTEXT_CONTENDERS);
        let retained_before = contention.contenders.len();
        contention
            .contenders
            .retain(|item| item.cpu_percent.is_finite() && item.family.len() <= 48);
        let omitted = omitted.saturating_add(retained_before - contention.contenders.len());
        if omitted > 0 {
            contention.contenders_complete = false;
            contention.contenders_omitted = contention
                .contenders_omitted
                .saturating_add(omitted.min(u32::MAX as usize) as u32);
        }
        // Analysis needs classes, never a PID that could be reused later.
        for contender in &mut contention.contenders {
            contender.pid = 0;
        }
        if self.entries.len() == MAX_ASSOCIATION_INPUTS {
            self.entries.pop_front();
            self.metrics.evicted = self.metrics.evicted.saturating_add(1);
            self.invalidate_analysis();
        }
        self.producers.insert(producer, now_ms);
        self.streams.insert(stream, (sequence, now_ms));
        self.last_now_ms = Some(now_ms);
        self.entries.push_back(CapturedEvidence {
            received_at_ms: now_ms,
            granularity,
            evidence: PerceptualRegimeEvidence {
                observation,
                contention,
            },
        });
        self.metrics.captured = self.metrics.captured.saturating_add(1);
        let counter = match granularity {
            ExperienceGranularity::Individual => &mut self.metrics.individual_captured,
            ExperienceGranularity::ReportAggregate => &mut self.metrics.report_aggregate_captured,
            ExperienceGranularity::ProxyWindow => &mut self.metrics.proxy_window_captured,
        };
        *counter = counter.saturating_add(1);
        self.metrics.retained = self.entries.len() as u32;
        true
    }

    /// Cadenced analysis over an already bounded tail, not an all-history join.
    pub fn associations(&mut self) -> AssociationAnalysis {
        let evidence: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.granularity == ExperienceGranularity::Individual)
            .map(|entry| entry.evidence.clone())
            .collect();
        let mut analysis = analyze_associations(&evidence);
        analysis.metrics.non_individual_excluded =
            self.entries.len().saturating_sub(evidence.len()) as u32;
        self.metrics.analysis = analysis.metrics;
        analysis
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::perceptual::types::*;
    use crate::engine::perceptual_regime::{AssociationVerdict, Contender};

    fn scope() -> PerceptualCaptureScope {
        PerceptualCaptureScope {
            daemon_epoch: 1,
            session_revision: Some(1),
            capability_revision: 1,
            permissions_bits: 0,
        }
    }

    fn observation(at: u64, duration: u32) -> PerceptualObservation {
        PerceptualObservation::InstrumentedInteraction(InstrumentedInteractionEpisode {
            header: ObservationHeader {
                observed_at_ms: at,
                source_kind: PerceptualSourceKind::Synthetic,
                producer_kind: ProducerKind::SyntheticTest,
                scope: InteractionScope {
                    producer_session_id: PerceptualId([3; 16]),
                    ..Default::default()
                },
                quality: PerceptualQuality::default(),
                correlation: CorrelationState::CompletedOnly,
                transport: PerceptualTransportTrace::default(),
                legacy_contract: false,
            },
            measurement: PerceptualMeasurement {
                total_duration_ms: Some(duration),
                components: vec![],
                measurement_mode: MeasurementMode::Instrumented,
            },
        })
    }

    fn context(busy: bool) -> ContentionSnapshot {
        ContentionSnapshot {
            foreground_name_hash: 42,
            contenders_complete: true,
            thermal_level: "nominal".into(),
            contenders: if busy {
                vec![Contender {
                    name_hash: 7,
                    family: "compiler".into(),
                    pid: 12345,
                    cpu_percent: 70.0,
                    thread_count: 8,
                    ineligible: None,
                }]
            } else {
                vec![]
            },
            ..Default::default()
        }
    }

    #[test]
    fn repeated_suspended_ticks_do_not_increment_scope_invalidations() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        assert!(history.suspend());
        let clears = history.metrics.scope_clears;
        let mut stale_scope = scope();
        stale_scope.permissions_bits = 1;
        for now in 2..=10 {
            assert!(!history.suspend());
            assert!(!history.begin_scope(stale_scope, now, true));
        }
        assert_eq!(history.metrics.scope_clears, clears);
        assert!(history.begin_scope(scope(), 11, false));
        assert!(!history.is_suspended());
        assert_eq!(history.metrics.scope_clears, clears + 1);
    }

    #[test]
    fn captured_context_is_immutable_and_compares_both_sides() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for sequence in 1..=24 {
            let busy = sequence % 2 == 0;
            assert!(history.record_at_receipt(
                observation(sequence, if busy { 300 } else { 100 }),
                sequence,
                context(busy),
                scope(),
                sequence,
                ExperienceGranularity::Individual
            ));
        }
        let analysis = history.associations();
        assert_eq!(analysis.associations.len(), 1);
        assert_eq!(analysis.associations[0].samples_with, 12);
        assert_eq!(analysis.associations[0].samples_without, 12);
        assert_eq!(analysis.associations[0].delta_ms, 200);
        assert_eq!(
            analysis.associations[0].verdict,
            AssociationVerdict::Observed
        );
        assert!(history
            .entries
            .iter()
            .flat_map(|e| &e.evidence.contention.contenders)
            .all(|c| c.pid == 0));
    }

    #[test]
    fn boundaries_pause_replay_and_expiry_cannot_relabel_old_experience() {
        for dimension in 0..6 {
            let mut history = PerceptualEvidenceHistory::default();
            history.begin_scope(scope(), 1, false);
            assert!(history.record_at_receipt(
                observation(1, 100),
                1,
                context(true),
                scope(),
                1,
                ExperienceGranularity::Individual
            ));
            assert!(!history.record_at_receipt(
                observation(1, 100),
                1,
                context(true),
                scope(),
                1,
                ExperienceGranularity::Individual
            ));
            let mut next = scope();
            match dimension {
                0 => next.daemon_epoch += 1,
                1 => next.session_revision = None,
                2 => next.capability_revision += 1,
                3 => next.permissions_bits = 2,
                _ => {}
            }
            assert!(history.begin_scope(next, if dimension == 5 { 0 } else { 2 }, dimension == 4));
            assert_eq!(history.metrics.retained, 0);
            assert!(history.associations().associations.is_empty());
        }
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        assert!(history.record_at_receipt(
            observation(1, 100),
            1,
            context(true),
            scope(),
            1,
            ExperienceGranularity::Individual
        ));
        history.expire(EXPERIENCE_CONTEXT_TTL_MS + 2);
        assert_eq!(history.metrics.retained, 0);
        assert_eq!(history.metrics.expired, 1);
    }

    #[test]
    fn capacity_and_invalid_inputs_are_explicit_not_unbounded() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for sequence in 1..=300 {
            assert!(history.record_at_receipt(
                observation(sequence, 100),
                sequence,
                context(false),
                scope(),
                sequence,
                ExperienceGranularity::Individual
            ));
        }
        assert_eq!(history.metrics.retained as usize, MAX_ASSOCIATION_INPUTS);
        assert_eq!(history.metrics.evicted, 300 - MAX_ASSOCIATION_INPUTS as u64);
        let mut bad = context(true);
        bad.memory_pressure = f64::NAN;
        assert!(!history.record_at_receipt(
            observation(301, 100),
            301,
            bad,
            scope(),
            301,
            ExperienceGranularity::Individual
        ));
        assert!(!history.record_at_receipt(
            observation(999, 100),
            302,
            context(true),
            scope(),
            301,
            ExperienceGranularity::Individual
        ));
        assert_eq!(
            history.metrics.ingested,
            history.metrics.captured + history.metrics.refused + history.metrics.replayed
        );
    }

    #[test]
    fn independent_surfaces_do_not_suppress_each_others_sequences() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for surface in [4, 5] {
            let mut item = observation(1, 100);
            let PerceptualObservation::InstrumentedInteraction(episode) = &mut item else {
                unreachable!()
            };
            episode.header.scope.surface_session_id = Some(PerceptualId([surface; 16]));
            assert!(history.record_at_receipt(
                item.clone(),
                1,
                context(false),
                scope(),
                1,
                ExperienceGranularity::Individual
            ));
            assert!(!history.record_at_receipt(
                item,
                1,
                context(false),
                scope(),
                1,
                ExperienceGranularity::Individual
            ));
        }
        assert_eq!(history.metrics.captured, 2);
        assert_eq!(history.metrics.replayed, 2);
    }

    #[test]
    fn aggregate_report_sums_are_not_individual_latency_evidence() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for sequence in 1..=24 {
            let busy = sequence % 2 == 0;
            assert!(history.record_at_receipt(
                observation(sequence, if busy { 90_000 } else { 100 }),
                sequence,
                context(busy),
                scope(),
                sequence,
                ExperienceGranularity::ReportAggregate
            ));
        }
        let analysis = history.associations();
        assert!(analysis.associations.is_empty());
        assert_eq!(analysis.metrics.non_individual_excluded, 24);
        assert_eq!(history.metrics.individual_captured, 0);
        assert_eq!(history.metrics.report_aggregate_captured, 24);
    }

    #[test]
    fn expiration_advances_the_clock_and_refuses_reintroduced_old_receipts() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        assert!(history.record_at_receipt(
            observation(1, 100),
            1,
            context(false),
            scope(),
            1,
            ExperienceGranularity::Individual
        ));
        history.expire(EXPERIENCE_CONTEXT_TTL_MS + 2);
        assert!(!history.record_at_receipt(
            observation(1, 100),
            1,
            context(false),
            scope(),
            1,
            ExperienceGranularity::Individual
        ));
        assert_eq!(history.metrics.retained, 0);
    }

    #[test]
    fn partial_expiry_invalidates_analysis_while_newer_aggregate_evidence_remains() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for sequence in 1..=24 {
            let busy = sequence % 2 == 0;
            assert!(history.record_at_receipt(
                observation(sequence, if busy { 300 } else { 100 }),
                sequence,
                context(busy),
                scope(),
                sequence,
                ExperienceGranularity::Individual
            ));
        }
        assert_eq!(history.associations().metrics.examined, 24);
        assert!(history.record_at_receipt(
            observation(100, 400),
            100,
            context(false),
            scope(),
            100,
            ExperienceGranularity::ReportAggregate
        ));
        history.expire(EXPERIENCE_CONTEXT_TTL_MS + 25);
        assert_eq!(history.metrics.retained, 1);
        assert_eq!(
            history.metrics.analysis.examined, 0,
            "cached support has expired"
        );
    }

    #[test]
    fn missing_context_is_counted_without_fabricating_an_observation() {
        let mut history = PerceptualEvidenceHistory::default();
        history.refuse_missing_context();
        assert_eq!(history.metrics.ingested, 1);
        assert_eq!(history.metrics.refused, 1);
        assert_eq!(history.metrics.missing_context, 1);
        assert_eq!(history.metrics.captured, 0);
        assert_eq!(history.metrics.retained, 0);
        assert!(history.associations().associations.is_empty());
    }

    #[test]
    fn producer_and_surface_cardinality_are_bounded_independently() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        for producer in 1..=MAX_EXPERIENCE_PRODUCERS + 1 {
            let mut item = observation(1, 100);
            let PerceptualObservation::InstrumentedInteraction(episode) = &mut item else {
                unreachable!()
            };
            episode.header.scope.producer_session_id = PerceptualId([producer as u8; 16]);
            assert_eq!(
                history.record_at_receipt(
                    item,
                    1,
                    context(false),
                    scope(),
                    1,
                    ExperienceGranularity::Individual
                ),
                producer <= MAX_EXPERIENCE_PRODUCERS
            );
        }
        assert_eq!(history.producers.len(), MAX_EXPERIENCE_PRODUCERS);
        assert_eq!(history.metrics.refused, 1);
        history.clear();
        for surface in 1..=MAX_EXPERIENCE_STREAMS + 1 {
            let mut item = observation(1, 100);
            let PerceptualObservation::InstrumentedInteraction(episode) = &mut item else {
                unreachable!()
            };
            episode.header.scope.surface_session_id = Some(PerceptualId([surface as u8; 16]));
            assert_eq!(
                history.record_at_receipt(
                    item,
                    1,
                    context(false),
                    scope(),
                    1,
                    ExperienceGranularity::Individual
                ),
                surface <= MAX_EXPERIENCE_STREAMS
            );
        }
        assert_eq!(history.streams.len(), MAX_EXPERIENCE_STREAMS);
        assert_eq!(history.producers.len(), 1);
        assert_eq!(history.metrics.refused, 2);
    }

    #[test]
    fn old_payloads_do_not_invent_complete_context_or_new_coverage() {
        let mut json = serde_json::to_value(context(false)).unwrap();
        json.as_object_mut().unwrap().remove("contenders_complete");
        json.as_object_mut().unwrap().remove("contenders_omitted");
        let restored: ContentionSnapshot = serde_json::from_value(json).unwrap();
        assert!(!restored.contenders_complete);
        let mut json =
            serde_json::to_value(crate::engine::types::RuntimeMetrics::default()).unwrap();
        json.as_object_mut()
            .unwrap()
            .remove("perceptual_experience");
        let old: crate::engine::types::RuntimeMetrics = serde_json::from_value(json).unwrap();
        assert_eq!(old.perceptual_experience.schema_version, 0);
        assert_eq!(old.perceptual_experience.captured, 0);
    }

    #[test]
    fn omitted_contenders_remain_visible_after_receipt_compaction() {
        let mut history = PerceptualEvidenceHistory::default();
        history.begin_scope(scope(), 1, false);
        let mut crowded = context(true);
        for index in 0..9 {
            crowded.contenders.push(Contender {
                name_hash: index,
                family: format!("other-{index}"),
                pid: 77,
                cpu_percent: 50.0,
                thread_count: 8,
                ineligible: None,
            });
        }
        assert!(history.record_at_receipt(
            observation(1, 100),
            1,
            crowded,
            scope(),
            1,
            ExperienceGranularity::Individual
        ));
        assert_eq!(history.associations().metrics.contender_truncated, 2);
    }
}
