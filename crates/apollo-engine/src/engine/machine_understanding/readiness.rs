//! Exact, read-only evidence prerequisites for cross-task evolutionary learning.
//! This is *not* a task verifier, intervention counterfactual, causal reward,
//! sensor adapter, Gold writer or Core decision authority.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::types::{
    prequential_direct_numeric_value, DescriptorId, EntityKind, MachineFact, ObservationQuality,
    SourceId, SourceStatus, UnderstandingIdentity, Unit, DESC_APOLLO_CYCLE,
    DESC_NETWORK_BYTES_PER_SEC, DESC_PRESSURE, DESC_PROCESS_CPU, DESC_PROCESS_MEMORY,
};

/// Names the epistemic scope, never claims a whole-machine measure from a
/// process-specific observation. Exactly one slot per technical resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResourceScope {
    ProcessCpu,
    ProcessMemory,
    HostMemoryPressure,
    ApolloCycleLatency,
    NetworkTraffic,
    StorageLatency,
    Gpu,
    Thermal,
    Energy,
    AudioLatency,
}

pub const RESOURCE_SCOPES: [ResourceScope; 10] = [
    ResourceScope::ProcessCpu,
    ResourceScope::ProcessMemory,
    ResourceScope::HostMemoryPressure,
    ResourceScope::ApolloCycleLatency,
    ResourceScope::NetworkTraffic,
    ResourceScope::StorageLatency,
    ResourceScope::Gpu,
    ResourceScope::Thermal,
    ResourceScope::Energy,
    ResourceScope::AudioLatency,
];

// The owner retains at most 16 historical reports (<=128 receipts each)
// plus one active report (<=64). A decoded snapshot must obey the same cap;
// it can never create task, machine or causal authority from these deadlines.
const MAX_TEMPORAL_BUCKET_DEADLINES: usize = 16 * 128 + 64;

fn deserialize_bounded_deadlines<'de, D>(deserializer: D) -> Result<Vec<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct BoundedDeadlines;

    impl<'de> Visitor<'de> for BoundedDeadlines {
        type Value = Vec<u64>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MAX_TEMPORAL_BUCKET_DEADLINES} original deadlines"
            )
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut deadlines = Vec::new();
            while let Some(deadline) = seq.next_element::<u64>()? {
                if deadlines.len() >= MAX_TEMPORAL_BUCKET_DEADLINES {
                    return Err(serde::de::Error::custom(
                        "too many temporal receipt deadlines",
                    ));
                }
                deadlines.push(deadline);
            }
            Ok(deadlines)
        }
    }

    deserializer.deserialize_seq(BoundedDeadlines)
}

impl ResourceScope {
    fn required_descriptor(self) -> Option<(DescriptorId, Unit)> {
        match self {
            Self::ProcessCpu => Some((DESC_PROCESS_CPU, Unit::CpuPercent)),
            Self::ProcessMemory => Some((DESC_PROCESS_MEMORY, Unit::Bytes)),
            Self::HostMemoryPressure => Some((DESC_PRESSURE, Unit::Fraction)),
            Self::ApolloCycleLatency => Some((DESC_APOLLO_CYCLE, Unit::Milliseconds)),
            Self::NetworkTraffic => Some((DESC_NETWORK_BYTES_PER_SEC, Unit::BytesPerSecond)),
            Self::StorageLatency
            | Self::Gpu
            | Self::Thermal
            | Self::Energy
            | Self::AudioLatency => None,
        }
    }

    fn expected_producer(self) -> Option<(SourceId, EntityKind)> {
        match self {
            Self::ProcessCpu | Self::ProcessMemory => {
                Some((SourceId(1), EntityKind::ProcessInstance))
            }
            Self::HostMemoryPressure => Some((SourceId(6), EntityKind::Host)),
            Self::ApolloCycleLatency => Some((SourceId(6), EntityKind::ApolloComponent)),
            Self::NetworkTraffic => Some((SourceId(8), EntityKind::Host)),
            Self::StorageLatency
            | Self::Gpu
            | Self::Thermal
            | Self::Energy
            | Self::AudioLatency => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResourceSupport {
    Direct,
    ProxyOnly,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceEvidence {
    pub resource: ResourceScope,
    pub support: ResourceSupport,
    pub required_descriptor: Option<DescriptorId>,
    pub unit: Option<Unit>,
    /// The current ForecastBook scores Direct scalar plus exact, typed
    /// per-process RSS Count(Bytes), but never Proxy or other Count metrics.
    pub prequential_forecast_eligible: bool,
    /// Technical provenance only; no PID, process name, label or value.
    pub source: Option<SourceId>,
    pub source_generation: Option<u64>,
    pub observed_host_ns: Option<u64>,
    pub expires_host_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LearningBlocker {
    NoAuthenticatedTaskBeginAndTerminal,
    NoVerifiedDistinctMachineOrigin,
    InsufficientTaskLevelHoldout,
    NoInterventionCounterfactual,
    MissingResourceDirect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TechnicalLearningHypothesis {
    pub resource: ResourceScope,
    /// The source identity is unknown until an actual permitted adapter emits
    /// Direct observations; none is silently authorized by this diagnostic.
    pub required_descriptor: Option<DescriptorId>,
    pub require_preissued_baseline: bool,
    pub require_future_direct_outcome: bool,
    pub require_independent_task_boundaries: bool,
    pub causal_benefit_verified: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct ObservedResearchCost {
    /// Last world observation for THIS immutable snapshot, not necessarily
    /// the time of each asynchronous cost sample below.
    pub sampled_world_ns: Option<u64>,
    pub own_cycle_us: Option<u64>,
    pub own_cycle_sampled_world_ns: Option<u64>,
    pub own_rss_bytes: Option<u64>,
    pub own_cpu_percent: Option<f32>,
    pub own_resources_sampled_world_ns: Option<u64>,
    /// Actual work duration only for a terminal, owner-validated technical
    /// research job. Elapsed wall time != CPU time or user benefit.
    pub research_job_wall_us: Option<u64>,
    pub research_job_observed_host_ns: Option<u64>,
    pub research_job_expires_host_ns: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvolutionaryReadiness {
    pub resources: Vec<ResourceEvidence>,
    pub hypotheses: Vec<TechnicalLearningHypothesis>,
    pub blockers: Vec<LearningBlocker>,
    pub observed_resource_scopes: u8,
    pub observed_temporal_buckets: u16,
    /// Next deadline among exact live future Direct receipts. Not task independence.
    #[serde(default)]
    pub temporal_buckets_expires_ns: Option<u64>,
    /// Original individual receipt expiry deadlines, bounded by the owner report ring.
    /// Never persisted as a credential or used as independent task evidence.
    #[serde(default, deserialize_with = "deserialize_bounded_deadlines")]
    pub temporal_bucket_deadlines_ns: Vec<u64>,
    pub verified_independent_task_attempts: u16,
    pub verified_independent_machine_origins: u16,
    pub causal_intervention_pairs: u16,
    pub task_generalization_verified: bool,
    pub cross_machine_transfer_verified: bool,
    pub causal_benefit_verified: bool,
    pub promoted_to_core: bool,
    pub cost: ObservedResearchCost,
}

impl Default for EvolutionaryReadiness {
    fn default() -> Self {
        let resources = RESOURCE_SCOPES
            .iter()
            .map(|&resource| ResourceEvidence {
                resource,
                support: ResourceSupport::Missing,
                required_descriptor: resource
                    .required_descriptor()
                    .map(|(descriptor, _)| descriptor),
                unit: resource.required_descriptor().map(|(_, unit)| unit),
                prequential_forecast_eligible: false,
                source: None,
                source_generation: None,
                observed_host_ns: None,
                expires_host_ns: None,
            })
            .collect();
        Self::with_resources(resources, 0, ObservedResearchCost::default())
    }
}

impl EvolutionaryReadiness {
    fn with_resources(
        resources: Vec<ResourceEvidence>,
        temporal_buckets: u16,
        cost: ObservedResearchCost,
    ) -> Self {
        let observed_resource_scopes = resources
            .iter()
            .filter(|r| r.support == ResourceSupport::Direct)
            .count() as u8;
        let hypotheses = resources
            .iter()
            .filter(|r| r.support != ResourceSupport::Direct)
            .map(|r| TechnicalLearningHypothesis {
                resource: r.resource,
                required_descriptor: r.required_descriptor,
                require_preissued_baseline: true,
                require_future_direct_outcome: true,
                require_independent_task_boundaries: true,
                causal_benefit_verified: false,
            })
            .collect();
        let mut blockers = vec![
            LearningBlocker::NoAuthenticatedTaskBeginAndTerminal,
            LearningBlocker::NoVerifiedDistinctMachineOrigin,
            LearningBlocker::InsufficientTaskLevelHoldout,
            LearningBlocker::NoInterventionCounterfactual,
        ];
        if observed_resource_scopes < RESOURCE_SCOPES.len() as u8 {
            blockers.push(LearningBlocker::MissingResourceDirect);
        }
        Self {
            resources,
            hypotheses,
            blockers,
            observed_resource_scopes,
            observed_temporal_buckets: temporal_buckets,
            temporal_buckets_expires_ns: None,
            temporal_bucket_deadlines_ns: Vec::new(),
            verified_independent_task_attempts: 0,
            verified_independent_machine_origins: 0,
            causal_intervention_pairs: 0,
            task_generalization_verified: false,
            cross_machine_transfer_verified: false,
            causal_benefit_verified: false,
            promoted_to_core: false,
            cost,
        }
    }

    /// Construct ONLY from owner-authenticated facts and their exact live
    /// source statuses. No snapshot client can create a fresh privileged fact.
    pub(crate) fn from_owner_facts<'a>(
        facts: impl Iterator<Item = &'a MachineFact>,
        coverage: &BTreeMap<SourceId, SourceStatus>,
        identity: UnderstandingIdentity,
        episode_began_ns: Option<u64>,
        now_host_ns: u64,
        temporal_buckets: u16,
        cost: ObservedResearchCost,
    ) -> Self {
        let mut resources = Self::default().resources;
        if now_host_ns == 0 || episode_began_ns.is_none() {
            return Self::with_resources(
                resources,
                temporal_buckets,
                ObservedResearchCost::default(),
            );
        }
        let began = episode_began_ns.unwrap_or(u64::MAX);
        for fact in facts {
            let source_status = coverage.get(&fact.source);
            let source_eligible = matches!(
                source_status,
                Some(SourceStatus::Verified | SourceStatus::Partial)
            ) || (fact.quality == ObservationQuality::Proxy
                && source_status == Some(&SourceStatus::Stale));
            if fact.value.is_none()
                || fact.observed_host_ns < began
                || fact.observed_host_ns > now_host_ns
                || fact.expires_host_ns <= now_host_ns
                || !fact.identity.shares_live_scope(&identity)
                || fact.identity.world.workload_id != identity.world.workload_id
                || !source_eligible
            {
                continue;
            }
            for record in &mut resources {
                if record.required_descriptor != Some(fact.descriptor)
                    || record.resource.expected_producer() != Some((fact.source, fact.entity_kind))
                {
                    continue;
                }
                let desired = if record.resource == ResourceScope::NetworkTraffic {
                    ResourceSupport::ProxyOnly
                } else {
                    ResourceSupport::Direct
                };
                if (desired == ResourceSupport::Direct
                    && fact.quality != ObservationQuality::Direct)
                    || (desired == ResourceSupport::ProxyOnly
                        && fact.quality != ObservationQuality::Proxy)
                    || record
                        .observed_host_ns
                        .is_some_and(|prior| prior >= fact.observed_host_ns)
                {
                    continue;
                }
                record.support = desired;
                record.prequential_forecast_eligible = desired == ResourceSupport::Direct
                    && record.unit.is_some_and(|required_unit| {
                        prequential_direct_numeric_value(fact, required_unit).is_some()
                    });
                record.source = Some(fact.source);
                record.source_generation = Some(fact.source_generation);
                record.observed_host_ns = Some(fact.observed_host_ns);
                record.expires_host_ns = Some(fact.expires_host_ns);
            }
        }
        Self::with_resources(resources, temporal_buckets, cost)
    }

    /// Recheck TTL and source downgrade on every query. A cached owner-only
    /// snapshot cannot silently renew an old process/host resource proof.
    pub fn at(
        &self,
        now_host_ns: u64,
        snapshot_stale: bool,
        coverage: &BTreeMap<SourceId, SourceStatus>,
    ) -> Self {
        let resources = self
            .resources
            .iter()
            .map(|record| {
                let valid = !snapshot_stale
                    && now_host_ns > 0
                    && record.observed_host_ns.is_some_and(|at| at <= now_host_ns)
                    && record
                        .expires_host_ns
                        .is_some_and(|until| until > now_host_ns)
                    && record.source.is_some_and(|source| {
                        matches!(
                            coverage.get(&source),
                            Some(SourceStatus::Verified | SourceStatus::Partial)
                        ) || (record.support == ResourceSupport::ProxyOnly
                            && coverage.get(&source) == Some(&SourceStatus::Stale))
                    });
                if valid {
                    record.clone()
                } else {
                    ResourceEvidence {
                        resource: record.resource,
                        support: ResourceSupport::Missing,
                        required_descriptor: record.required_descriptor,
                        unit: record.unit,
                        prequential_forecast_eligible: false,
                        source: None,
                        source_generation: None,
                        observed_host_ns: None,
                        expires_host_ns: None,
                    }
                }
            })
            .collect();
        let cost_fresh = |sampled: Option<u64>| {
            !snapshot_stale
                && sampled.is_some_and(|sampled| {
                    sampled > 0
                        && sampled <= now_host_ns
                        && now_host_ns.saturating_sub(sampled) <= 1_000_000_000
                })
        };
        let mut cost = self.cost;
        if !cost_fresh(cost.sampled_world_ns) {
            cost.sampled_world_ns = None;
        }
        if !cost_fresh(cost.own_cycle_sampled_world_ns) {
            cost.own_cycle_us = None;
            cost.own_cycle_sampled_world_ns = None;
        }
        if !cost_fresh(cost.own_resources_sampled_world_ns) {
            cost.own_rss_bytes = None;
            cost.own_cpu_percent = None;
            cost.own_resources_sampled_world_ns = None;
        }
        if snapshot_stale
            || cost.research_job_observed_host_ns.is_none_or(|at| {
                at == 0 || at > now_host_ns || now_host_ns.saturating_sub(at) >= 5_000_000_000
            })
            || cost
                .research_job_expires_host_ns
                .is_none_or(|until| until <= now_host_ns)
        {
            cost.research_job_wall_us = None;
            cost.research_job_observed_host_ns = None;
            cost.research_job_expires_host_ns = None;
        }
        let deadlines: Vec<_> = if snapshot_stale {
            Vec::new()
        } else {
            self.temporal_bucket_deadlines_ns
                .iter()
                .take(MAX_TEMPORAL_BUCKET_DEADLINES)
                .copied()
                .filter(|deadline| *deadline > now_host_ns)
                .collect()
        };
        // Old snapshots with only an aggregate deadline cannot prove which
        // individual receipts remain current. Fail closed instead of renewing.
        let mut sanitized = Self::with_resources(
            resources,
            deadlines.len().min(u16::MAX as usize) as u16,
            cost,
        );
        sanitized.temporal_buckets_expires_ns = deadlines.iter().copied().min();
        sanitized.temporal_bucket_deadlines_ns = deadlines;
        sanitized
    }
}

/// A future authenticated task-boundary producer must issue a typed, scoped
/// begin and terminal receipt BEFORE task-level learning can proceed. CURRENT
/// has no such producer. This struct describes REQUIRED evidence, not a
/// self-signed task or a new permission channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TaskExecutionEvidenceRequirements {
    pub authenticated_begin_and_terminal: bool,
    pub exact_source_incarnation: bool,
    pub precommitted_method_and_baseline: bool,
    pub future_typed_direct_outcome: bool,
    pub unique_task_instance: bool,
    pub independent_machine_origin: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::machine_understanding::{EntityId, EntityKind, FactId, FactValue};
    use crate::engine::world_state::WorldIdentity;

    #[test]
    fn r46b_individual_deadlines_and_legacy_snapshot_abstain() {
        let readiness = EvolutionaryReadiness {
            observed_temporal_buckets: 2,
            temporal_buckets_expires_ns: Some(6_000_000_000),
            temporal_bucket_deadlines_ns: vec![6_000_000_000, 7_000_000_000],
            ..Default::default()
        };
        let coverage = BTreeMap::new();
        let first = readiness.at(5_000_000_000, false, &coverage);
        assert_eq!(first.observed_temporal_buckets, 2);
        let remaining = readiness.at(6_500_000_000, false, &coverage);
        assert_eq!(remaining.observed_temporal_buckets, 1);
        assert_eq!(remaining.temporal_buckets_expires_ns, Some(7_000_000_000));
        assert_eq!(
            remaining
                .at(7_000_000_000, false, &coverage)
                .observed_temporal_buckets,
            0
        );
        assert_eq!(
            readiness
                .at(5_000_000_000, true, &coverage)
                .observed_temporal_buckets,
            0
        );
        let mut value = serde_json::to_value(&readiness).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("temporal_bucket_deadlines_ns");
        value
            .as_object_mut()
            .unwrap()
            .remove("temporal_buckets_expires_ns");
        let old: EvolutionaryReadiness = serde_json::from_value(value).unwrap();
        assert_eq!(
            old.at(5_000_000_000, false, &coverage)
                .observed_temporal_buckets,
            0
        );
        assert!(!old.causal_benefit_verified);
    }

    #[test]
    fn r49_untrusted_deadline_decode_rejects_oversized_and_query_is_bounded() {
        let mut readiness = EvolutionaryReadiness {
            temporal_bucket_deadlines_ns: vec![9_000_000_000; MAX_TEMPORAL_BUCKET_DEADLINES],
            ..Default::default()
        };
        let encoded = serde_json::to_string(&readiness).unwrap();
        let accepted: EvolutionaryReadiness = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            accepted.temporal_bucket_deadlines_ns.len(),
            MAX_TEMPORAL_BUCKET_DEADLINES
        );
        readiness.temporal_bucket_deadlines_ns.push(9_000_000_000);
        let oversized = serde_json::to_string(&readiness).unwrap();
        assert!(serde_json::from_str::<EvolutionaryReadiness>(&oversized).is_err());
        // Directly constructed legacy/object input also cannot make query-time
        // work or current bucket support exceed the owner ring bound.
        let sanitized = readiness.at(8_000_000_000, false, &BTreeMap::new());
        assert_eq!(
            usize::from(sanitized.observed_temporal_buckets),
            MAX_TEMPORAL_BUCKET_DEADLINES
        );
        assert_eq!(sanitized.verified_independent_task_attempts, 0);
        assert!(!sanitized.causal_benefit_verified);
    }

    fn identity(epoch: u64, workload_id: u64) -> UnderstandingIdentity {
        UnderstandingIdentity::new(WorldIdentity {
            daemon_epoch: epoch,
            revision: 1,
            workload_id,
            capability_revision: 1,
            thermal_revision: 1,
            process_revision: 1,
            session_revision: 1,
            kill_switch: false,
            sleeping: false,
        })
    }

    fn fact(
        epoch: u64,
        workload_id: u64,
        descriptor: DescriptorId,
        source: u8,
        when: u64,
        quality: ObservationQuality,
    ) -> MachineFact {
        MachineFact {
            id: FactId(u64::from(descriptor.0)),
            identity: identity(epoch, workload_id),
            entity: EntityId(1),
            entity_kind: match descriptor {
                DESC_PROCESS_CPU | DESC_PROCESS_MEMORY => EntityKind::ProcessInstance,
                DESC_APOLLO_CYCLE => EntityKind::ApolloComponent,
                _ => EntityKind::Host,
            },
            descriptor,
            source: SourceId(u16::from(source)),
            source_generation: 1,
            sequence: 1,
            observed_host_ns: when,
            expires_host_ns: when + 10_000_000_000,
            value: Some(if descriptor == DESC_PROCESS_MEMORY {
                FactValue::Count { value: 1024 }
            } else {
                FactValue::Scalar { value: 0.5 }
            }),
            quality,
            confidence: 1.0,
            evidence: None,
        }
    }

    fn status(registered_proxy: bool) -> BTreeMap<SourceId, SourceStatus> {
        let mut status = BTreeMap::from([
            (SourceId(1), SourceStatus::Verified),
            (SourceId(6), SourceStatus::Verified),
        ]);
        if registered_proxy {
            status.insert(SourceId(8), SourceStatus::Stale);
        }
        status
    }

    #[test]
    fn r38_app_hash_and_12_time_buckets_are_never_independent_tasks_or_hosts() {
        let files = [fact(
            50,
            99,
            DESC_PRESSURE,
            6,
            20_000_000_000,
            ObservationQuality::Direct,
        )];
        let readiness = EvolutionaryReadiness::from_owner_facts(
            files.iter(),
            &status(false),
            identity(50, 99),
            Some(20_000_000_000),
            20_000_000_000,
            12,
            ObservedResearchCost::default(),
        );
        assert_eq!(readiness.observed_temporal_buckets, 12);
        assert_eq!(readiness.verified_independent_task_attempts, 0);
        assert_eq!(readiness.verified_independent_machine_origins, 0);
        assert_eq!(readiness.causal_intervention_pairs, 0);
        assert!(!readiness.task_generalization_verified);
        assert!(!readiness.cross_machine_transfer_verified);
        assert!(!readiness.causal_benefit_verified && !readiness.promoted_to_core);
        assert!(readiness
            .blockers
            .contains(&LearningBlocker::NoAuthenticatedTaskBeginAndTerminal));
        assert!(readiness
            .blockers
            .contains(&LearningBlocker::NoVerifiedDistinctMachineOrigin));
        assert!(!TaskExecutionEvidenceRequirements::default().authenticated_begin_and_terminal);
    }

    #[test]
    fn r41_direct_resource_proof_is_typed_and_network_proxy_is_not_direct() {
        let now = 40_000_000_000;
        let sources = [
            fact(50, 99, DESC_PROCESS_CPU, 1, now, ObservationQuality::Direct),
            fact(
                50,
                99,
                DESC_PROCESS_MEMORY,
                1,
                now,
                ObservationQuality::Direct,
            ),
            fact(50, 99, DESC_PRESSURE, 6, now, ObservationQuality::Direct),
            fact(
                50,
                99,
                DESC_APOLLO_CYCLE,
                6,
                now,
                ObservationQuality::Direct,
            ),
            fact(
                50,
                99,
                DESC_NETWORK_BYTES_PER_SEC,
                8,
                now,
                ObservationQuality::Proxy,
            ),
        ];
        let readiness = EvolutionaryReadiness::from_owner_facts(
            sources.iter(),
            &status(true),
            identity(50, 99),
            Some(now),
            now,
            12,
            ObservedResearchCost::default(),
        );
        assert_eq!(readiness.resources.len(), RESOURCE_SCOPES.len());
        assert_eq!(readiness.observed_resource_scopes, 4);
        let cpu = &readiness.resources[0];
        let memory = &readiness.resources[1];
        let network = &readiness.resources[4];
        assert_eq!(cpu.support, ResourceSupport::Direct);
        assert_eq!(cpu.unit, Some(Unit::CpuPercent));
        assert!(cpu.prequential_forecast_eligible);
        assert_eq!(memory.support, ResourceSupport::Direct);
        assert_eq!(memory.unit, Some(Unit::Bytes));
        assert!(
            memory.prequential_forecast_eligible,
            "only authenticated exact Source1 ProcessInstance Count(Bytes) is now forecastable"
        );
        assert_eq!(network.support, ResourceSupport::ProxyOnly);
        assert!(!network.prequential_forecast_eligible);
        assert_eq!(readiness.hypotheses.len(), 6);
        for unsupported in [
            ResourceScope::StorageLatency,
            ResourceScope::Gpu,
            ResourceScope::Thermal,
            ResourceScope::Energy,
            ResourceScope::AudioLatency,
        ] {
            let reading = readiness
                .resources
                .iter()
                .find(|reading| reading.resource == unsupported)
                .unwrap();
            assert_eq!(reading.support, ResourceSupport::Missing);
            assert!(reading.source.is_none());
            assert!(reading.observed_host_ns.is_none());
        }
        assert!(readiness.hypotheses.iter().all(|hypothesis| {
            hypothesis.require_preissued_baseline
                && hypothesis.require_future_direct_outcome
                && hypothesis.require_independent_task_boundaries
                && !hypothesis.causal_benefit_verified
        }));
    }

    #[test]
    fn r41_wrong_epoch_or_workload_future_stale_denial_and_old_episode_fail_closed() {
        let now = 40_000_000_000;
        let mut sources = vec![
            fact(49, 99, DESC_PROCESS_CPU, 1, now, ObservationQuality::Direct),
            fact(50, 98, DESC_PROCESS_CPU, 1, now, ObservationQuality::Direct),
            fact(
                50,
                99,
                DESC_PROCESS_CPU,
                1,
                now - 2_000_000_000,
                ObservationQuality::Direct,
            ),
            fact(
                50,
                99,
                DESC_PROCESS_CPU,
                1,
                now + 1,
                ObservationQuality::Direct,
            ),
            fact(
                50,
                99,
                DESC_PROCESS_CPU,
                1,
                now - 11_000_000_000,
                ObservationQuality::Direct,
            ),
        ];
        let status = status(false);
        let no_current = EvolutionaryReadiness::from_owner_facts(
            sources.iter(),
            &status,
            identity(50, 99),
            Some(now - 1_000_000_000),
            now,
            0,
            ObservedResearchCost::default(),
        );
        assert_eq!(no_current.observed_resource_scopes, 0);
        sources.push(fact(
            50,
            99,
            DESC_PROCESS_CPU,
            1,
            now,
            ObservationQuality::Direct,
        ));
        let valid = EvolutionaryReadiness::from_owner_facts(
            sources.iter(),
            &status,
            identity(50, 99),
            Some(now - 1_000_000_000),
            now,
            0,
            ObservedResearchCost::default(),
        );
        assert_eq!(valid.observed_resource_scopes, 1);
        let revoked = BTreeMap::from([(SourceId(1), SourceStatus::PermissionDenied)]);
        assert_eq!(valid.at(now, false, &revoked).observed_resource_scopes, 0);
        assert_eq!(
            valid
                .at(now + 10_000_000_000, false, &status)
                .observed_resource_scopes,
            0
        );
        assert_eq!(valid.at(now, true, &status).observed_resource_scopes, 0);
    }

    #[test]
    fn r41a_wrong_source_and_entity_kind_cannot_masquerade_as_process_or_host_resource() {
        let now = 70_000_000_000;
        let mut bad_cpu = fact(50, 99, DESC_PROCESS_CPU, 1, now, ObservationQuality::Direct);
        bad_cpu.entity_kind = EntityKind::Host;
        let bad_memory = fact(
            50,
            99,
            DESC_PROCESS_MEMORY,
            6,
            now,
            ObservationQuality::Direct,
        );
        let mut bad_pressure = fact(50, 99, DESC_PRESSURE, 6, now, ObservationQuality::Direct);
        bad_pressure.entity_kind = EntityKind::ProcessInstance;
        let bad_cycle = fact(
            50,
            99,
            DESC_APOLLO_CYCLE,
            6,
            now,
            ObservationQuality::Direct,
        );
        let mut bad_proxy = fact(
            50,
            99,
            DESC_NETWORK_BYTES_PER_SEC,
            8,
            now,
            ObservationQuality::Proxy,
        );
        bad_proxy.entity_kind = EntityKind::ProcessInstance;
        let invalid = [bad_cpu, bad_memory, bad_pressure, bad_proxy];
        let denied = EvolutionaryReadiness::from_owner_facts(
            invalid.iter(),
            &status(true),
            identity(50, 99),
            Some(now),
            now,
            0,
            ObservedResearchCost::default(),
        );
        assert_eq!(denied.observed_resource_scopes, 0);
        assert!(denied
            .resources
            .iter()
            .all(|r| r.support == ResourceSupport::Missing));
        let valid = EvolutionaryReadiness::from_owner_facts(
            [bad_cycle].iter(),
            &status(true),
            identity(50, 99),
            Some(now),
            now,
            0,
            ObservedResearchCost::default(),
        );
        assert_eq!(valid.observed_resource_scopes, 1);
        assert_eq!(valid.resources[3].support, ResourceSupport::Direct);
    }

    #[test]
    fn r43_cost_is_real_optional_not_success_and_expires_at_one_second() {
        let now = 80_000_000_000;
        let facts = [fact(
            50,
            99,
            DESC_APOLLO_CYCLE,
            6,
            now,
            ObservationQuality::Direct,
        )];
        let cost = ObservedResearchCost {
            sampled_world_ns: Some(now),
            own_cycle_us: Some(120),
            own_cycle_sampled_world_ns: Some(now),
            own_rss_bytes: Some(4096),
            own_cpu_percent: Some(6.5),
            own_resources_sampled_world_ns: Some(now),
            research_job_wall_us: Some(8),
            research_job_observed_host_ns: Some(now),
            research_job_expires_host_ns: Some(now + 5_000_000_000),
        };
        let readiness = EvolutionaryReadiness::from_owner_facts(
            facts.iter(),
            &status(false),
            identity(50, 99),
            Some(now),
            now,
            0,
            cost,
        );
        assert_eq!(
            readiness.at(now, false, &status(false)).cost.own_cycle_us,
            Some(120)
        );
        let later = readiness.at(now + 1_000_000_001, false, &status(false));
        assert_eq!(later.cost.own_cycle_us, None);
        assert_eq!(later.cost.own_rss_bytes, None);
        assert_eq!(later.cost.own_cpu_percent, None);
        assert_eq!(
            later.cost.research_job_wall_us,
            Some(8),
            "a completed research worker has its own independently bounded 5s TTL"
        );
        assert_eq!(
            readiness
                .at(now + 5_000_000_000, false, &status(false))
                .cost
                .research_job_wall_us,
            None
        );
        // A legacy/imported JSON cannot forge a longer research-worker TTL:
        // the immutable original completion clock is an independent upper bound.
        let mut encoded = serde_json::to_value(&readiness).unwrap();
        encoded["cost"]["research_job_expires_host_ns"] = serde_json::json!(u64::MAX);
        let forged: EvolutionaryReadiness = serde_json::from_value(encoded).unwrap();
        assert_eq!(
            forged
                .at(now + 4_000_000_000, false, &status(false))
                .cost
                .research_job_wall_us,
            Some(8)
        );
        assert_eq!(
            forged
                .at(now + 5_000_000_000, false, &status(false))
                .cost
                .research_job_wall_us,
            None
        );
        assert!(!readiness.causal_benefit_verified);
        assert!(
            readiness
                .at(now + 1_000_000_001, false, &status(false))
                .resources
                .iter()
                .any(|r| r.resource == ResourceScope::ApolloCycleLatency
                    && r.support == ResourceSupport::Direct),
            "TTL is resource-specific and distinct from one-second self-cost freshness"
        );
    }
}
