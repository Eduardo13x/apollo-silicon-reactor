//! Spec §5 — the Janelia counter set reconciles on the real
//! `decide_actions` → `JaneliaRuntime` → ledger path.
//!
//! Evaluations need an `ObservedOutcome` the medallion produces. This test
//! does not mint one: without a measured window, `evaluate_janelia_shadow_proposal`
//! returns `None` and `predictions_with_outcome` stays 0. That is user's #17,
//! not a gap.
//!
//! ponytail: fourth copy of the gate-B fixture. Extraction into `tests/common`
//! is a later commit if a fifth consumer appears; J8 must not refactor the
//! three files that already carry this.

use std::collections::{HashMap, HashSet};

use apollo_engine::collector::{CpuStats, MemoryStats, PressureStats, SystemSnapshot};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionOutcome, CycleDecisionEvents, DecisionLedger,
};
use apollo_engine::engine::effectiveness_tracker::EffectivenessTracker;
use apollo_engine::engine::execute_actions::decision_event_for_root_action;
use apollo_engine::engine::freeze_cooldown::FreezeCooldown;
use apollo_engine::engine::janelia_metrics::{correlate_and_propose, JaneliaFunnel};
use apollo_engine::engine::janelia_runtime::JaneliaRuntime;
use apollo_engine::engine::outcome_tracker::{HopGroupWeight, PatternWeight, WorkloadHop};
use apollo_engine::engine::overflow_guard::OverflowThresholds;
use apollo_engine::engine::pipeline::decision_stage::{DecisionStage, PolicyContext};
use apollo_engine::engine::types::{LatencyTarget, OptimizationProfile, RootAction};
use apollo_engine::engine::user_context::UserContext;
use apollo_engine::engine::world_model::WorldModel;
use apollo_engine::engine::world_state::WorldIdentity;
use sysinfo::{Pid, System};

const TOTAL_RAM: u64 = 8 * 1024 * 1024 * 1024;
const SWAP_USED: u64 = 2 * 1024 * 1024 * 1024;
const SWAP_TOTAL: u64 = 4 * 1024 * 1024 * 1024;
const PRESSURE: f64 = 0.90;
const IDLE_PRESSURE: f64 = 0.10;

fn snapshot_at(pressure: f64, used_ram: u64, used_swap: u64) -> SystemSnapshot {
    SystemSnapshot {
        timestamp: chrono::Utc::now(),
        cpu: CpuStats {
            global_usage: 20.0,
            core_count: 8,
        },
        memory: MemoryStats {
            total_ram: TOTAL_RAM,
            used_ram,
            free_ram: TOTAL_RAM.saturating_sub(used_ram),
            total_swap: SWAP_TOTAL,
            used_swap,
        },
        pressure: PressureStats {
            memory_pressure: pressure,
            swap_used_bytes: used_swap,
            swap_total_bytes: SWAP_TOTAL,
            swap_delta_bytes_per_sec: 0.0,
            thermal_level: "nominal".to_string(),
            compressor_pressure: 0.0,
            compressor_occupancy: 0.0,
            thrashing_score: 0.0,
            memory_pressure_raw: pressure,
            refault_delta_per_sec: 0.0,
        },
        disks: vec![],
        networks: vec![],
        top_processes: vec![],
    }
}

fn gate_b_snapshot() -> SystemSnapshot {
    snapshot_at(PRESSURE, TOTAL_RAM - 1024, SWAP_USED)
}

fn idle_snapshot() -> SystemSnapshot {
    snapshot_at(IDLE_PRESSURE, TOTAL_RAM / 4, 0)
}

fn test_identity() -> WorldIdentity {
    WorldIdentity {
        daemon_epoch: 7_411,
        revision: 93,
        workload_id: 5,
        capability_revision: 2,
        thermal_revision: 3,
        process_revision: 4,
        session_revision: 6,
        kill_switch: false,
        sleeping: false,
    }
}

fn self_only_system() -> (System, String) {
    let pid = std::process::id();
    let mut sys = System::new();
    assert!(
        sys.refresh_process(Pid::from_u32(pid)),
        "refreshing our own pid must succeed"
    );
    let name = sys
        .process(Pid::from_u32(pid))
        .expect("our own process is in the table")
        .name()
        .to_string();
    (sys, name)
}

struct Inputs {
    empty_names: Vec<String>,
    weights: HashMap<String, PatternWeight>,
    pids: HashSet<u32>,
    f64_by_pid: HashMap<u32, f64>,
    hops: HashMap<WorkloadHop, HopGroupWeight>,
    f32_by_name: HashMap<String, f32>,
    user_ctx: UserContext,
    cooldown: FreezeCooldown,
    world_model: WorldModel,
    effectiveness: EffectivenessTracker,
}

impl Inputs {
    fn new(candidate_name: &str) -> Self {
        let mut hops = HashMap::new();
        hops.insert(
            WorkloadHop::from_process_name(candidate_name),
            HopGroupWeight {
                throttle_count: 0,
                effective_count: 0,
                predicted_effectiveness: 0.42,
                ..HopGroupWeight::default()
            },
        );
        Self {
            empty_names: Vec::new(),
            weights: HashMap::new(),
            pids: HashSet::new(),
            f64_by_pid: HashMap::new(),
            hops,
            f32_by_name: HashMap::new(),
            user_ctx: UserContext::default(),
            cooldown: FreezeCooldown::new(),
            world_model: WorldModel::default(),
            effectiveness: EffectivenessTracker::new(),
        }
    }

    fn policy(&self, world_identity: Option<WorldIdentity>) -> PolicyContext<'_> {
        PolicyContext {
            decide_interactive: &self.empty_names,
            decide_noise: &self.empty_names,
            decide_protected: &self.empty_names,
            decide_weights: &self.weights,
            outcome_baseline: 0.0,
            behavior_interactive_pids: &self.pids,
            app_bundle_pids: &self.pids,
            ipc_hints: &self.f64_by_pid,
            hop_groups: &self.hops,
            habituated_pids: &self.pids,
            causal_confidence: &self.f32_by_name,
            causal_impact: &self.f32_by_name,
            user_ctx: &self.user_ctx,
            wakeup_hints: &self.f64_by_pid,
            footprint_hints: &self.f64_by_pid,
            dram_bandwidth_pct: 0.0,
            io_burst_hints: &self.f64_by_pid,
            anomaly_hints: &self.f64_by_pid,
            freeze_cooldown: &self.cooldown,
            companion_of_foreground_pids: &self.pids,
            world_model: &self.world_model,
            effectiveness: &self.effectiveness,
            world_identity,
        }
    }
}

fn run_cycle_on(
    snapshot: &SystemSnapshot,
    world_identity: Option<WorldIdentity>,
) -> apollo_engine::engine::decide_actions::DecisionOutput {
    let (sys, name) = self_only_system();
    let inputs = Inputs::new(&name);
    DecisionStage::new()
        .run(
            snapshot,
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.0,
            OverflowThresholds::default(),
            None,
            &inputs.policy(world_identity),
        )
        .decision
}

fn run_cycle(
    world_identity: Option<WorldIdentity>,
) -> apollo_engine::engine::decide_actions::DecisionOutput {
    run_cycle_on(&gate_b_snapshot(), world_identity)
}

#[test]
fn the_janelia_funnel_reconciles_when_wired() {
    let mut funnel = JaneliaFunnel::default();
    let mut runtime = JaneliaRuntime::new(0);

    let idle = run_cycle_on(&idle_snapshot(), Some(test_identity()));
    assert_eq!(
        idle.janelia_opportunities_seen, 0,
        "an idle cycle has no in-scope freeze/throttle for Janelia to observe"
    );
    funnel.record_opportunities_seen(0, idle.janelia_opportunities_seen);

    for cycle in 1..6u64 {
        let decision = run_cycle(Some(test_identity()));
        assert_eq!(decision.janelia_opportunities_seen, 1, "cycle {cycle}");
        funnel.record_opportunities_seen(cycle, decision.janelia_opportunities_seen);
        funnel.record_opportunities_eligible(cycle, decision.janelia_opportunities.len() as u64);

        let freeze = decision
            .actions
            .iter()
            .find(|a| matches!(a, RootAction::FreezeProcess { .. }))
            .expect("gate B emits a freeze");
        let mut ledger = DecisionLedger::new();
        let mut events = CycleDecisionEvents::default();
        events.push(decision_event_for_root_action(
            freeze,
            ActuatorDecisionOutcome::Applied,
            "sigstop returned 0".to_string(),
        ));
        let resolved = ledger.ingest_cycle_events(&mut events);
        let proposals = correlate_and_propose(
            &mut runtime,
            &mut funnel,
            &decision.janelia_opportunities,
            &resolved,
            cycle,
            1_000 + cycle,
        );
        for proposal in proposals {
            assert!(ledger.attach_janelia_shadow_proposal(proposal));
        }
        for episode in &resolved {
            assert!(
                ledger
                    .evaluate_janelia_shadow_proposal(episode.id, test_identity(), 2_000 + cycle)
                    .is_none(),
                "without a measured outcome there is nothing to evaluate"
            );
        }
    }

    let snap = funnel.snapshot();
    assert!(snap.opportunities_seen >= snap.shadow_runs);
    assert!(snap.shadow_runs >= snap.shadow_predictions);
    assert!(snap.shadow_predictions >= snap.predictions_with_outcome);
    assert!(snap.predictions_with_outcome >= snap.predictions_evaluable);
    assert_eq!(snap.rejected_for_freshness, 0);
    assert_eq!(snap.rejected_for_provenance, 0);
    assert_eq!(snap.rejected_for_revision, 0);
    assert_eq!(
        snap.predictions_evaluable
            + snap.rejected_for_freshness
            + snap.rejected_for_provenance
            + snap.rejected_for_revision,
        snap.predictions_with_outcome
    );
    assert!(
        snap.opportunities_seen > 0 && snap.shadow_runs > 0,
        "a wired cycle must not look like Janelia was never invoked"
    );
}

#[test]
fn the_janelia_funnel_diverges_when_never_invoked() {
    let mut funnel = JaneliaFunnel::default();
    for cycle in 0..5u64 {
        let decision = run_cycle(Some(test_identity()));
        funnel.record_opportunities_seen(cycle, decision.janelia_opportunities_seen);
    }
    let snap = funnel.snapshot();
    assert!(snap.opportunities_seen > 0 && snap.shadow_runs == 0);
    assert_eq!(snap.shadow_predictions, 0);
    assert_eq!(snap.predictions_evaluable, 0);
}
