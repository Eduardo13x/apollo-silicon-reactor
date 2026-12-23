//! Pre-admission for optional computation, never authority to act on a process.
use super::{
    continuity::{ContinuityBudget, ContinuityState},
    gpu_imagination::GpuImaginationGate,
    memory_regime::{MemoryRegime, MemoryRegimeEvidence},
    model_calibration::paired_forecast::ForecastSelection,
    types::KernelOutlook,
    workload_classifier::WorkloadMode,
    world_state::WorldIdentity,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LaneDecision {
    Eligible,
    WaitFreshSample,
    WaitPermit,
    NoWorld,
    Sleeping,
    Paused,
    Media,
    Fluidity,
    PressureStale,
    ThermalStale,
    Continuity,
    Parked,
    DispatchCost,
    Budget,
    MemoryPressure,
    MemoryContention,
    Thermal,
    GpuBusy,
    GpuTelemetryUnavailable,
    GpuPower,
    AppLaunch,
    CpuHeadroom,
}

impl LaneDecision {
    pub fn eligible(self) -> bool {
        self == Self::Eligible
    }
    pub fn code(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::WaitFreshSample => "next-pressure-sample",
            Self::WaitPermit => "scheduler-no-permit",
            Self::NoWorld => "world-unavailable",
            Self::Sleeping => "sleep",
            Self::Paused => "kill-switch",
            Self::Media => "media-active",
            Self::Fluidity => "fluidity-risk",
            Self::PressureStale => "pressure-stale",
            Self::ThermalStale => "thermal-stale",
            Self::Continuity => "continuity-protected",
            Self::Parked => "parked",
            Self::DispatchCost => "recent-dispatch-cost",
            Self::Budget => "overhead-budget",
            Self::MemoryPressure => "memory-pressure",
            Self::MemoryContention => "memory-contention",
            Self::Thermal => "thermal",
            Self::GpuBusy => "gpu-busy",
            Self::GpuTelemetryUnavailable => "gpu-telemetry-unavailable",
            Self::GpuPower => "gpu-power",
            Self::AppLaunch => "app-launch",
            Self::CpuHeadroom => "cpu-forecast-headroom",
        }
    }
    pub fn from_gate(gate: &str) -> Self {
        match gate {
            "media-active" | "overhead-budget:realtime-media" => Self::Media,
            "fluidity-risk" | "fluidity" => Self::Fluidity,
            "pressure-stale" => Self::PressureStale,
            "thermal-stale" => Self::ThermalStale,
            "next-pressure-sample" => Self::WaitFreshSample,
            "recent-dispatch-cost" => Self::DispatchCost,
            "memory-pressure" => Self::MemoryPressure,
            "memory-contention" => Self::MemoryContention,
            "thermal" => Self::Thermal,
            "gpu-busy" => Self::GpuBusy,
            "gpu-telemetry-unavailable" => Self::GpuTelemetryUnavailable,
            "gpu-power" => Self::GpuPower,
            "app-launch" => Self::AppLaunch,
            "cpu-forecast-headroom" => Self::CpuHeadroom,
            s if s.starts_with("overhead-budget") => Self::Budget,
            _ => Self::Continuity,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OptionalAdmissions {
    pub hardware: LaneDecision,
    pub imagination: LaneDecision,
}

/// Positive VM evidence; a stale pressure value cannot claim active thrashing.
pub fn memory_headroom_insufficient(vm: &MemoryRegimeEvidence, fresh: bool) -> bool {
    fresh
        && vm.generation != 0
        && vm.adverse_flow
        && vm.sustained
        && (0.0 < vm.confidence && vm.confidence <= 1.0)
        && matches!(vm.regime, MemoryRegime::Contended | MemoryRegime::Crisis)
}

/// A claimed permit only applies to the published snapshot it was issued for.
pub fn permit_matches(
    world: WorldIdentity,
    permit: crate::engine::cycle_snapshot::SnapshotIdentity,
) -> bool {
    permit.snapshot_id.daemon_epoch == world.daemon_epoch
        && permit.snapshot_id.sequence == world.revision
        && permit.workload_id == world.workload_id
        && permit.capability_revision == world.capability_revision
        && permit.thermal_power_revision == world.thermal_revision
        && permit.process_identity_revision == world.process_revision
}

impl OptionalAdmissions {
    pub const ELIGIBLE: Self = Self {
        hardware: LaneDecision::Eligible,
        imagination: LaneDecision::Eligible,
    };

    fn refuse_eligible(mut self, reason: LaneDecision) -> Self {
        if self.hardware.eligible() {
            self.hardware = reason;
        }
        if self.imagination.eligible() {
            self.imagination = reason;
        }
        self
    }

    pub fn constrain_memory_headroom(self, insufficient: bool) -> Self {
        if insufficient {
            self.refuse_eligible(LaneDecision::MemoryContention)
        } else {
            self
        }
    }
    /// Consume only next-cycle, same-hardware, same-workload advice, bound to
    /// a fresh local receipt. A forecast cannot create actuation authority:
    /// this function may revoke optional work, never grant any lane.
    pub fn constrain_cpu_headroom(
        self,
        prior: Option<&KernelOutlook>,
        cycle: u64,
        workload: WorkloadMode,
        capability_revision: u64,
        fresh_receipt: bool,
    ) -> Self {
        let stop_optional = fresh_receipt
            && prior.is_some_and(|outlook| {
                outlook.source_cycle != 0
                    && outlook.source_cycle.checked_add(1) == Some(cycle)
                    && outlook.cpu_capability_revision != 0
                    && outlook.cpu_capability_revision == capability_revision
                    && outlook.cpu_forecast_workload == Some(workload)
                    && (outlook
                        .cpu_observed_busy
                        .is_some_and(|value| (0.85..=1.0).contains(&value))
                        || (outlook
                            .cpu_observed_busy
                            .is_some_and(|value| (0.70..=1.0).contains(&value))
                            && outlook
                                .cpu_pegged_core_fraction
                                .is_some_and(|value| (0.50..=1.0).contains(&value)))
                        || (outlook.cpu_forecast_selection == ForecastSelection::Candidate
                            && !outlook.cpu_passive_observation
                            && outlook
                                .cpu_busy_5s
                                .is_some_and(|value| (0.85..=1.0).contains(&value))))
            });
        if stop_optional {
            self.refuse_eligible(LaneDecision::CpuHeadroom)
        } else {
            self
        }
    }
    pub fn preflight(
        budget: &ContinuityBudget,
        hardware: LaneDecision,
        imagination: LaneDecision,
        gpu: GpuImaginationGate,
        paused: bool,
        sleeping: bool,
        fresh_pressure: bool,
    ) -> Self {
        use LaneDecision::*;
        let common = if paused {
            Some(Paused)
        } else if sleeping {
            Some(Sleeping)
        } else if matches!(
            budget.state,
            ContinuityState::Emergency | ContinuityState::Recovery | ContinuityState::Protected
        ) {
            Some(LaneDecision::from_gate(&budget.reason))
        } else if !fresh_pressure {
            Some(PressureStale)
        } else if budget.deep_models_parked {
            Some(Parked)
        } else {
            None
        };
        let mut h = common.unwrap_or(hardware);
        let mut i = common.unwrap_or(imagination);
        let no_budget = budget.max_workers == 0 || budget.optional_rss_bytes == 0;
        if h.eligible() && no_budget {
            h = Budget;
        }
        if i.eligible() {
            if let Some(reason) = gpu.blocker() {
                i = LaneDecision::from_gate(reason);
            } else if no_budget {
                i = Budget;
            }
        }
        Self {
            hardware: h,
            imagination: i,
        }
    }

    pub fn bind(
        self,
        epoch: u64,
        cycle: u64,
        world: Option<WorldIdentity>,
        active: bool,
        hw_permit: bool,
        gpu_permit: bool,
    ) -> OptionalAdmissionReceipt {
        let world = world.filter(|w| epoch != 0 && w.daemon_epoch == epoch && w.revision != 0);
        let bind = |decision: LaneDecision, permit: bool| match world {
            None => LaneDecision::NoWorld,
            Some(w) if w.kill_switch => LaneDecision::Paused,
            Some(w) if w.sleeping => LaneDecision::Sleeping,
            Some(_) if decision.eligible() && active && !permit => LaneDecision::WaitPermit,
            Some(_) => decision,
        };
        OptionalAdmissionReceipt {
            daemon_epoch: epoch,
            cycle,
            world,
            lanes: Self {
                hardware: bind(self.hardware, hw_permit),
                imagination: bind(self.imagination, gpu_permit),
            },
        }
    }
}

/// What the Core allowed to be prepared. Not a completion or an effect receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OptionalAdmissionReceipt {
    pub daemon_epoch: u64,
    pub cycle: u64,
    pub world: Option<WorldIdentity>,
    pub lanes: OptionalAdmissions,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::KernelAdvice;
    #[test]
    fn old_revision_or_recycled_process_scope_never_matches_a_permit() {
        use crate::engine::cycle_snapshot::{SnapshotId, SnapshotIdentity};
        let w = WorldIdentity {
            daemon_epoch: 12,
            revision: 20,
            process_revision: 8,
            ..Default::default()
        };
        let id = SnapshotIdentity {
            snapshot_id: SnapshotId::new(12, 20),
            workload_id: 0,
            capability_revision: 0,
            thermal_power_revision: 0,
            process_identity_revision: 8,
        };
        assert!(permit_matches(w, id));
        assert!(!permit_matches(WorldIdentity { revision: 21, ..w }, id));
        assert!(!permit_matches(
            WorldIdentity {
                process_revision: 9,
                ..w
            },
            id
        ));
    }

    #[test]
    fn preparation_is_visible_in_ledger_but_never_persists_or_trains() {
        use crate::engine::decision_ledger::DecisionLedger;
        let mut ledger = DecisionLedger::new();
        let before = serde_json::to_value(&ledger).unwrap();
        let receipt = OptionalAdmissions::ELIGIBLE.bind(4, 91, None, true, false, false);
        ledger.record_optional_admission(receipt);
        assert_eq!(ledger.optional_admission(), Some(receipt));
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.learning_pending_len(), 0);
        assert_eq!(serde_json::to_value(&ledger).unwrap(), before);
        assert!(serde_json::from_value::<DecisionLedger>(before)
            .unwrap()
            .optional_admission()
            .is_none());
    }

    #[test]
    fn dispatch_cannot_promote_a_defer_or_reuse_another_boot() {
        let w = WorldIdentity {
            daemon_epoch: 11,
            revision: 4,
            ..Default::default()
        };
        let lanes = OptionalAdmissions {
            hardware: LaneDecision::Media,
            imagination: LaneDecision::Eligible,
        };
        let receipt = lanes.bind(11, 62, Some(w), true, true, false);
        assert_eq!(receipt.lanes.hardware, LaneDecision::Media);
        assert_eq!(receipt.lanes.imagination, LaneDecision::WaitPermit);
        assert_eq!(
            serde_json::from_str::<OptionalAdmissionReceipt>(
                &serde_json::to_string(&receipt).unwrap()
            )
            .unwrap(),
            receipt
        );
        for world in [
            None,
            Some(WorldIdentity {
                daemon_epoch: 12,
                ..w
            }),
        ] {
            let denied = lanes.bind(11, 63, world, false, true, true);
            assert!(denied.world.is_none());
            assert_eq!(denied.lanes.imagination, LaneDecision::NoWorld);
        }
        assert!(lanes
            .bind(11, 63, Some(w), false, false, false)
            .lanes
            .imagination
            .eligible());
    }

    #[test]
    fn scoped_cpu_pressure_vetoes_only_existing_optional_lanes() {
        let first = KernelOutlook {
            source_cycle: 40,
            cpu_capability_revision: 7,
            cpu_forecast_workload: Some(WorkloadMode::Build),
            cpu_observed_busy: Some(0.91),
            cpu_busy_5s: Some(0.91),
            advice: KernelAdvice::PreserveCpuHeadroom,
            ..KernelOutlook::default()
        };
        let gate = |report: &KernelOutlook, cycle, workload, cap, fresh| {
            OptionalAdmissions::ELIGIBLE.constrain_cpu_headroom(
                Some(report),
                cycle,
                workload,
                cap,
                fresh,
            )
        };
        assert_eq!(
            gate(&first, 41, WorkloadMode::Build, 7, true),
            OptionalAdmissions {
                hardware: LaneDecision::CpuHeadroom,
                imagination: LaneDecision::CpuHeadroom,
            }
        );
        for (cycle, workload, cap, fresh) in [
            (42, WorkloadMode::Build, 7, true),
            (41, WorkloadMode::Idle, 7, true),
            (41, WorkloadMode::Build, 8, true),
            (41, WorkloadMode::Build, 7, false),
        ] {
            assert_eq!(
                gate(&first, cycle, workload, cap, fresh),
                OptionalAdmissions::ELIGIBLE
            );
        }
        let protected = OptionalAdmissions {
            hardware: LaneDecision::Thermal,
            imagination: LaneDecision::Eligible,
        };
        assert_eq!(
            protected.constrain_cpu_headroom(Some(&first), 41, WorkloadMode::Build, 7, true),
            OptionalAdmissions {
                hardware: LaneDecision::Thermal,
                imagination: LaneDecision::CpuHeadroom
            }
        );
    }

    #[test]
    fn forecast_only_requires_calibration_and_live_provenance() {
        let mut sample = KernelOutlook {
            source_cycle: 16,
            cpu_capability_revision: 8,
            cpu_forecast_workload: Some(WorkloadMode::Browsing),
            cpu_busy_5s: Some(0.92),
            cpu_observed_busy: Some(0.60),
            advice: KernelAdvice::PreserveCpuHeadroom,
            ..KernelOutlook::default()
        };
        let choose = |value: &KernelOutlook| {
            OptionalAdmissions::ELIGIBLE.constrain_cpu_headroom(
                Some(value),
                17,
                WorkloadMode::Browsing,
                8,
                true,
            )
        };
        assert_eq!(choose(&sample), OptionalAdmissions::ELIGIBLE);
        sample.cpu_forecast_selection = ForecastSelection::BaselineParked;
        assert_eq!(choose(&sample), OptionalAdmissions::ELIGIBLE);
        sample.cpu_forecast_selection = ForecastSelection::Candidate;
        assert_eq!(choose(&sample).hardware, LaneDecision::CpuHeadroom);
        sample.cpu_passive_observation = true;
        assert_eq!(choose(&sample), OptionalAdmissions::ELIGIBLE);
        sample.cpu_passive_observation = false;
        sample.cpu_busy_5s = Some(f64::NAN);
        assert_eq!(choose(&sample), OptionalAdmissions::ELIGIBLE);
        sample.cpu_busy_5s = Some(0.92);
        sample.cpu_capability_revision = 0; // legacy snapshot
        assert_eq!(choose(&sample), OptionalAdmissions::ELIGIBLE);
    }

    #[test]
    fn native_cpu_pressure_overrides_a_declining_forecast_or_other_advice() {
        let scope = KernelOutlook {
            source_cycle: 10,
            cpu_capability_revision: 3,
            cpu_forecast_workload: Some(WorkloadMode::Build),
            cpu_observed_busy: Some(0.95),
            cpu_busy_5s: Some(0.62),
            cpu_forecast_selection: ForecastSelection::Candidate,
            advice: KernelAdvice::NoAdditionalWork,
            ..KernelOutlook::default()
        };
        for advice in [
            KernelAdvice::NoAdditionalWork,
            KernelAdvice::PreserveMemoryHeadroom,
            KernelAdvice::DeferOptionalForThermal,
        ] {
            let outlook = KernelOutlook {
                advice,
                ..scope.clone()
            };
            assert_eq!(
                OptionalAdmissions::ELIGIBLE.constrain_cpu_headroom(
                    Some(&outlook),
                    11,
                    WorkloadMode::Build,
                    3,
                    true,
                ),
                OptionalAdmissions {
                    hardware: LaneDecision::CpuHeadroom,
                    imagination: LaneDecision::CpuHeadroom
                }
            );
        }
    }

    #[test]
    fn half_the_cores_pegged_can_hide_under_the_host_average() {
        let mut sample = KernelOutlook {
            source_cycle: 2,
            cpu_capability_revision: 1,
            cpu_forecast_workload: Some(WorkloadMode::Build),
            cpu_observed_busy: Some(0.72),
            cpu_pegged_core_fraction: Some(0.50),
            ..Default::default()
        };
        let gate = |sample: &KernelOutlook, fresh| {
            OptionalAdmissions::ELIGIBLE.constrain_cpu_headroom(
                Some(sample),
                3,
                WorkloadMode::Build,
                1,
                fresh,
            )
        };
        assert_eq!(gate(&sample, true).hardware, LaneDecision::CpuHeadroom);
        assert_eq!(gate(&sample, false), OptionalAdmissions::ELIGIBLE);
        sample.cpu_pegged_core_fraction = Some(0.10);
        assert_eq!(gate(&sample, true), OptionalAdmissions::ELIGIBLE);
        sample.cpu_pegged_core_fraction = Some(f64::NAN);
        assert_eq!(gate(&sample, true), OptionalAdmissions::ELIGIBLE);
    }

    #[test]
    fn adverse_memory_contention_vetoes_only_eligible_lanes() {
        use crate::engine::memory_regime::{MemoryRegime, MemoryRegimeEvidence};
        let lanes = OptionalAdmissions {
            hardware: LaneDecision::Media,
            imagination: LaneDecision::Eligible,
        };
        let mut vm = MemoryRegimeEvidence {
            regime: MemoryRegime::Contended,
            generation: 4,
            confidence: 0.8,
            adverse_flow: true,
            sustained: true,
            ..Default::default()
        };
        assert!(!memory_headroom_insufficient(&vm, false));
        assert_eq!(
            lanes.constrain_memory_headroom(memory_headroom_insufficient(&vm, true)),
            OptionalAdmissions {
                hardware: LaneDecision::Media,
                imagination: LaneDecision::MemoryContention
            }
        );
        vm.adverse_flow = false;
        assert_eq!(
            lanes.constrain_memory_headroom(memory_headroom_insufficient(&vm, true)),
            lanes
        );
        vm.adverse_flow = true;
        vm.confidence = f64::NAN;
        assert!(!memory_headroom_insufficient(&vm, true));
    }

    #[test]
    fn gpu_admission_requires_both_budget_and_a_known_measurement() {
        use crate::engine::continuity::ContinuityRolloutPhase;
        let mut budget = ContinuityBudget {
            state: ContinuityState::Nominal,
            reason: String::new(),
            rollout_phase: ContinuityRolloutPhase::Active,
            adaptive_budget_enforced: true,
            reason_budget_ms: 60,
            max_workers: 1,
            optional_rss_bytes: 16 * 1024 * 1024,
            persistence_allowed: true,
            speculation_allowed: true,
            deep_models_parked: false,
            max_soft_actions: 2,
            fallback_poll: std::time::Duration::from_secs(1),
        };
        let preflight = |budget: &ContinuityBudget, gpu_load, paused| {
            OptionalAdmissions::preflight(
                budget,
                LaneDecision::Eligible,
                LaneDecision::Eligible,
                GpuImaginationGate {
                    speculation_allowed: true,
                    thermal_nominal: true,
                    gpu_load,
                    ..Default::default()
                },
                paused,
                false,
                true,
            )
        };
        assert_eq!(preflight(&budget, 0.0, false), OptionalAdmissions::ELIGIBLE);
        assert_eq!(
            preflight(&budget, f64::NAN, false).imagination,
            LaneDecision::GpuTelemetryUnavailable
        );
        assert_eq!(
            preflight(&budget, f64::NAN, true).imagination,
            LaneDecision::Paused
        );
        budget.optional_rss_bytes = 0;
        assert_eq!(
            preflight(&budget, 0.0, false).hardware,
            LaneDecision::Budget
        );
        assert_eq!(
            preflight(&budget, 0.0, false).imagination,
            LaneDecision::Budget
        );
    }
}
