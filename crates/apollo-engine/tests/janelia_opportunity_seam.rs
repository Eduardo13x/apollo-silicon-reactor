//! J1 seam test — `JaneliaOpportunity` is produced by the real decision path.
//!
//! Both claims from the spec's §4 table are pinned here:
//!
//! 1. A real opportunity from the production decision seam reaches
//!    `JaneliaOpportunity` — the fixture drives `DecisionStage::run`, the same
//!    wrapper `apollo-optimizerd`'s main loop calls, not `decide_actions`
//!    re-implemented in a test.
//! 2. `decide_actions` and the struct observe the *same* `ActionContext` /
//!    `WorldIdentity` for one candidate. The load-bearing part is
//!    `learned_yield`: that field is packed onto the per-candidate
//!    `ProcessObservation` from `hop_groups`, is `None` on the class-level
//!    probe, and is an input no re-derivation from the snapshot alone could
//!    reach. If a later change rebuilds a context inside the Janelia module
//!    instead of attaching the observation the call site already packed,
//!    `learned_yield` comes back `None` and this fails.
//!
//! Determinism: this runs in its own test binary, so the process-global
//! `shadow_signals` statics (`memory_regime_corroborated`, jetsam kill clock)
//! are at their untouched defaults, and the `sysinfo::System` handed to the
//! decision contains exactly one process — this test's own.

use std::collections::{HashMap, HashSet};

use apollo_engine::collector::{CpuStats, MemoryStats, PressureStats, SystemSnapshot};
use apollo_engine::engine::effectiveness_tracker::EffectivenessTracker;
use apollo_engine::engine::freeze_cooldown::FreezeCooldown;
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

/// `predicted_effectiveness` for the candidate's hop group. Chosen so the
/// per-candidate `learned_yield` lands on a value nothing else in the cycle
/// produces: 0.5 * effectiveness() + 0.5 * 0.42 = 0.5 * 0.5 + 0.21 = 0.46.
const GROUP_PREDICTED: f64 = 0.42;
const EXPECTED_LEARNED_YIELD: f64 = 0.46;

/// Gate B fixture: pressure >= 0.75 with >= 1.0 GiB of swap committed, and a
/// flat swap delta plus an idle compressor so `MacOSCooperationMode` stays
/// `Normal` (a growing swap would route the cycle into the jetsam-hint arm,
/// which never reaches the candidate loop).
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

/// A `System` holding exactly this test process, so the candidate set is one
/// known PID instead of whatever the host happens to be running.
fn self_only_system() -> (System, u32, String) {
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
    (sys, pid, name)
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
                predicted_effectiveness: GROUP_PREDICTED,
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
) -> (
    apollo_engine::engine::decide_actions::DecisionOutput,
    u32,
    String,
) {
    let (sys, pid, name) = self_only_system();
    let snapshot = gate_b_snapshot();
    let inputs = Inputs::new(&name);
    let decision = DecisionStage::new()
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
        .decision;
    (decision, pid, name)
}

/// User's claim #1 — a real opportunity from the production decision seam
/// reaches `JaneliaOpportunity`.
#[test]
fn real_decision_seam_produces_an_opportunity_for_the_emitted_candidate() {
    let identity = test_identity();
    let (decision, pid, name) = run_cycle(Some(identity));

    assert_eq!(
        decision.freeze_gate, "committed",
        "fixture must fire gate B; got gate {:?} with actions {:?}",
        decision.freeze_gate, decision.actions
    );
    let emitted = decision
        .actions
        .iter()
        .find(|action| matches!(action, RootAction::FreezeProcess { .. }))
        .expect("gate B on a single unprotected candidate must emit a freeze");

    assert_eq!(
        decision.janelia_opportunities.len(),
        1,
        "exactly one in-scope candidate was decided this cycle"
    );
    let opportunity = &decision.janelia_opportunities[0];

    assert_eq!(
        opportunity.candidate().action_class(),
        emitted.action_class(),
        "the opportunity must carry the action the cycle actually emitted"
    );
    assert_eq!(
        opportunity.candidate().identity_fields().map(|f| f.0),
        Some(pid),
        "the opportunity must name the same pid the decision targeted"
    );
    assert_eq!(
        opportunity.candidate().reason(),
        emitted.reason(),
        "the opportunity is the emitted action, not a probe rebuilt beside it"
    );
    assert!(
        !name.is_empty(),
        "candidate name must be resolvable for the hop-group fixture"
    );
}

/// User's claim #2 — `decide_actions` and the struct observe the same
/// `ActionContext` / `WorldIdentity` for one candidate.
#[test]
fn opportunity_carries_the_context_the_call_site_built_not_a_rederivation() {
    let identity = test_identity();
    let (decision, _pid, _name) = run_cycle(Some(identity));
    let opportunity = decision
        .janelia_opportunities
        .first()
        .expect("the gate B fixture produces one opportunity");
    let ctx = opportunity.context();

    // Per-candidate fields. `learned_yield` is packed from `hop_groups` onto
    // the observation Janelia sees; the class-level probe leaves it `None`,
    // and nothing derivable from `SystemSnapshot` alone produces it.
    let learned_yield = ctx
        .learned_yield
        .expect("per-candidate context must carry learned_yield, not the class probe's None");
    assert!(
        (learned_yield - EXPECTED_LEARNED_YIELD).abs() < 1e-9,
        "learned_yield must be the hop-group blend the call site computed \
         ({EXPECTED_LEARNED_YIELD}), got {learned_yield}"
    );
    assert!(
        !ctx.is_foreground_family,
        "no foreground pid is published in this fixture"
    );

    // Class-level fields, field for field against what the call site derived
    // from the very same snapshot.
    let expected_swap_gb = SWAP_USED as f64 / (1024.0 * 1024.0 * 1024.0);
    assert!((ctx.pressure - PRESSURE).abs() < 1e-9, "pressure");
    assert!((ctx.swap_gb - expected_swap_gb).abs() < 1e-9, "swap_gb");
    assert!((ctx.thrashing_score - 0.0).abs() < 1e-9, "thrashing_score");
    assert_eq!(ctx.p_oom_30s, None, "p_oom_30s unpublished in this process");
    assert_eq!(ctx.p_jank_60s, None, "p_jank_60s unpublished");
    assert!(!ctx.has_sleep_assertion, "has_sleep_assertion");
    assert!(!ctx.call_in_progress, "call_in_progress");
    assert_eq!(ctx.foreground_pid, None, "foreground_pid unpublished");
    assert!(!ctx.thermal_emergency, "thermal_emergency");
    assert_eq!(ctx.interrupt_phase, 0, "interrupt_phase");
    assert_eq!(ctx.hot_page_fraction, None, "hot_page_fraction unpublished");
    assert_eq!(ctx.wss_mb, None, "wss_mb unpublished");
    assert!(ctx.sensor_age_ms.is_some(), "sensor_age_ms is always set");
    assert_eq!(ctx.is_on_battery, None, "is_on_battery unpublished");
    assert_eq!(ctx.wakeups_per_sec, None, "wakeups_per_sec unpublished");
    assert_eq!(
        ctx.ctx_switches_per_sec, None,
        "ctx_switches_per_sec unpublished"
    );

    // The identity is the one handed to the decision, not a default.
    assert_eq!(
        opportunity.identity(),
        identity,
        "the opportunity must report the WorldIdentity the cycle was decided under"
    );
    assert_ne!(
        opportunity.identity(),
        WorldIdentity::default(),
        "a defaulted identity would mean the struct synthesized its own"
    );

    // The DecisionId does not exist yet at the decision seam — the ledger
    // allocates it downstream. J3 attaches it; J1 records that it is absent.
    assert_eq!(
        opportunity.decision_id(),
        None,
        "no DecisionId exists at decide_actions time"
    );
}

/// Without a published world identity there is no opportunity: an observation
/// that cannot name the world it was made in is not evaluable later, so the
/// seam fails closed rather than defaulting the identity.
#[test]
fn no_world_identity_means_no_opportunity() {
    let (decision, _pid, _name) = run_cycle(None);
    assert_eq!(
        decision.freeze_gate, "committed",
        "the decision itself is unchanged when Janelia cannot observe"
    );
    assert!(
        decision
            .actions
            .iter()
            .any(|action| matches!(action, RootAction::FreezeProcess { .. })),
        "Janelia observing nothing must not change what Apollo decides"
    );
    assert!(
        decision.janelia_opportunities.is_empty(),
        "an opportunity without a world identity is not an opportunity"
    );
}
