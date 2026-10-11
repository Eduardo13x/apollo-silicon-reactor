//! J5 seam test — the wiring that turns opportunities into runs is real, and
//! its removal is mechanically detectable (spec §4, user's claim #12).
//!
//! `janelia_opportunities_seen` is bumped inside `decide_actions`, at the same
//! scope check J1 already runs (`in_janelia_scope`), unconditionally — before
//! any runtime is ever invoked. `shadow_runs` is bumped only by
//! `janelia_metrics::correlate_and_propose`, the function that actually calls
//! `JaneliaRuntime::propose` (which performs the same four-stage read
//! `JaneliaRuntime::evaluate` does) and attaches the result to a real
//! `DecisionLedger`. The two counters therefore have two different, real
//! producers: this test proves both that a correctly wired cycle moves both,
//! and that a cycle which never calls the wiring function leaves `shadow_runs`
//! flat while `opportunities_seen` keeps climbing — the mechanical signature
//! of "the call was removed" rather than "Janelia looked and found nothing".
//!
//! ponytail: the gate-B fixture below is the same one `janelia_opportunity_seam.rs`
//! and `janelia_ledger_seam.rs` already carry. Extracting a shared
//! `tests/common` is deferred until a fourth consumer needs it (per the
//! precedent set in `janelia_ledger_seam.rs`'s own note).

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

fn gate_b_snapshot() -> SystemSnapshot {
    SystemSnapshot {
        timestamp: chrono::Utc::now(),
        cpu: CpuStats {
            global_usage: 20.0,
            core_count: 8,
        },
        memory: MemoryStats {
            total_ram: TOTAL_RAM,
            used_ram: TOTAL_RAM - 1024,
            free_ram: 1024,
            total_swap: SWAP_TOTAL,
            used_swap: SWAP_USED,
        },
        pressure: PressureStats {
            memory_pressure: PRESSURE,
            swap_used_bytes: SWAP_USED,
            swap_total_bytes: SWAP_TOTAL,
            swap_delta_bytes_per_sec: 0.0,
            thermal_level: "nominal".to_string(),
            compressor_pressure: 0.0,
            compressor_occupancy: 0.0,
            thrashing_score: 0.0,
            memory_pressure_raw: PRESSURE,
            refault_delta_per_sec: 0.0,
        },
        disks: vec![],
        networks: vec![],
        top_processes: vec![],
    }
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

fn run_cycle(
    world_identity: Option<WorldIdentity>,
) -> apollo_engine::engine::decide_actions::DecisionOutput {
    let (sys, name) = self_only_system();
    let snapshot = gate_b_snapshot();
    let inputs = Inputs::new(&name);
    DecisionStage::new()
        .run(
            &snapshot,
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

/// User's claim #12, wired half — a correctly wired cycle moves both
/// `opportunities_seen` (from the unconditional scope check inside
/// `decide_actions`) and `shadow_runs` (from the real call
/// `janelia_metrics::correlate_and_propose` makes into `JaneliaRuntime`,
/// followed by attaching the result to the real ledger).
#[test]
fn shadow_runs_moves_alongside_opportunities_seen_when_wired() {
    let mut funnel = JaneliaFunnel::default();
    let mut runtime = JaneliaRuntime::new(0);

    for cycle in 0..5u64 {
        let decision = run_cycle(Some(test_identity()));
        assert_eq!(
            decision.freeze_gate, "committed",
            "fixture must fire gate B every cycle"
        );
        assert_eq!(
            decision.janelia_opportunities_seen, 1,
            "cycle {cycle}: exactly one in-scope candidate is decided"
        );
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
            assert!(
                ledger.attach_janelia_shadow_proposal(proposal),
                "the real ledger must accept the proposal for the decision it just resolved"
            );
        }
    }

    let snapshot = funnel.snapshot();
    assert_eq!(snapshot.opportunities_seen, 5);
    assert_eq!(snapshot.opportunities_eligible, 5);
    assert!(
        snapshot.shadow_runs > 0,
        "wired correctly, shadow_runs must move alongside opportunities_seen, got {}",
        snapshot.shadow_runs
    );
    assert!(
        snapshot.shadow_predictions > 0,
        "the measured connectome is present in tests, so runs must yield predictions"
    );
}

/// User's claim #12, broken-wiring half — this is the mutation the production
/// wiring must be caught by: the scope check inside `decide_actions` keeps
/// counting every cycle (it has no dependency on the runtime), but nothing
/// ever calls `correlate_and_propose`. `opportunities_seen` climbs while
/// `shadow_runs` stays at zero — a divergence, never a matching pair of flat
/// counters, which is exactly what makes "Janelia was never invoked" visible
/// instead of indistinguishable from "Janelia ran and found nothing".
#[test]
fn shadow_runs_stays_flat_when_the_correlate_call_is_never_made() {
    let mut funnel = JaneliaFunnel::default();

    for cycle in 0..5u64 {
        let decision = run_cycle(Some(test_identity()));
        assert_eq!(decision.janelia_opportunities_seen, 1, "cycle {cycle}");
        funnel.record_opportunities_seen(cycle, decision.janelia_opportunities_seen);
        // Mutation modeled here: `correlate_and_propose` (the real call into
        // `JaneliaRuntime`) is never invoked this cycle, even though an
        // in-scope opportunity existed and was counted above.
    }

    let snapshot = funnel.snapshot();
    assert!(
        snapshot.opportunities_seen > 0 && snapshot.shadow_runs == 0,
        "broken wiring must show as a divergence, not a flat pair of zeros: \
         opportunities_seen={} shadow_runs={}",
        snapshot.opportunities_seen,
        snapshot.shadow_runs
    );
}
