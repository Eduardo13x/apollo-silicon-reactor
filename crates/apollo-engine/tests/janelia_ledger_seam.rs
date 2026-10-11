//! J3 seam test — a proposal reaches the ledger and comes back by the same
//! `DecisionId` the real decision used (spec §4, user's claim #4).
//!
//! This is deliberately not a unit test on `JaneliaShadowProposal`. Three real
//! parties have to agree for it to pass:
//!
//! 1. `DecisionStage::run` — the same wrapper `apollo-optimizerd`'s main loop
//!    calls — produces the `JaneliaOpportunity`, exactly as J1 pinned.
//! 2. `DecisionLedger` allocates the `DecisionId`. The test never invents one;
//!    it uses the id the ledger handed back from `propose`, and for the settled
//!    case the id `ingest_cycle_events` allocated.
//! 3. `JaneliaRuntime::propose` reads the measured connectome and stamps the
//!    record, which then has to survive `attach_janelia_shadow_proposal` and
//!    come back out of the retrieval method unchanged.
//!
//! A struct-only test would pass even if the ledger stored the proposal on the
//! wrong envelope, or the runtime never reached the graph.
//!
//! ponytail: the gate-B fixture below is a lean copy of the one in
//! `janelia_opportunity_seam.rs`, carrying only the fields this claim needs
//! (no `learned_yield` tuning — that is J1's claim, not J3's). Extracting a
//! shared `tests/common` is deferred until J4/J5 need the same fixture and the
//! extraction has three consumers instead of two.

use std::collections::{HashMap, HashSet};

use apollo_engine::collector::{CpuStats, MemoryStats, PressureStats, SystemSnapshot};
use apollo_engine::engine::decision_ledger::{
    ActuatorDecisionEvent, ActuatorDecisionOutcome, CycleDecisionEvents, DecisionId,
    DecisionLedger, DecisionProposal,
};
use apollo_engine::engine::effectiveness_tracker::EffectivenessTracker;
use apollo_engine::engine::freeze_cooldown::FreezeCooldown;
use apollo_engine::engine::janelia_opportunity::JaneliaOpportunity;
use apollo_engine::engine::janelia_proposal::JaneliaAuthority;
use apollo_engine::engine::janelia_runtime::{JaneliaRuntime, STIMULUS_CHANNELS};
use apollo_engine::engine::malecns_circuit::DATASET;
use apollo_engine::engine::outcome_tracker::{HopGroupWeight, PatternWeight, WorkloadHop};
use apollo_engine::engine::overflow_guard::OverflowThresholds;
use apollo_engine::engine::pipeline::decision_stage::{DecisionStage, PolicyContext};
use apollo_engine::engine::types::{LatencyTarget, OptimizationProfile};
use apollo_engine::engine::user_context::UserContext;
use apollo_engine::engine::world_model::WorldModel;
use apollo_engine::engine::world_state::WorldIdentity;
use sysinfo::{Pid, System};

const TOTAL_RAM: u64 = 8 * 1024 * 1024 * 1024;
const SWAP_USED: u64 = 2 * 1024 * 1024 * 1024;
const SWAP_TOTAL: u64 = 4 * 1024 * 1024 * 1024;
const PRESSURE: f64 = 0.90;

/// Two distinct readings of the one monotonic clock the caller owns: the
/// runtime was constructed early in the daemon's life, the reading happened a
/// minute later. Distinct values so a field that silently copied the other
/// would be visible.
const LOAD_MS: u64 = 1_000;
const EVENT_MS: u64 = 61_000;

/// The SHA-256 recorded in `assets/MALECNS-NOTICE.md` for the generated JSON,
/// written out here rather than read from the const under test: a hash that
/// only ever compares against itself proves nothing.
const RECORDED_SHA256: &str = "23b3a0922ebf966715988b1cd0c7f2c94aa97c0349d9edf5f2846452eed37180";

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

/// One real decision cycle through the production seam, returning the in-scope
/// opportunity it produced.
fn real_opportunity() -> JaneliaOpportunity {
    let (sys, name) = self_only_system();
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
            &inputs.policy(Some(test_identity())),
        )
        .decision;
    assert_eq!(
        decision.freeze_gate, "committed",
        "fixture must fire gate B; got gate {:?} with actions {:?}",
        decision.freeze_gate, decision.actions
    );
    decision
        .janelia_opportunities
        .into_iter()
        .next()
        .expect("the gate B fixture decides exactly one in-scope candidate")
}

/// A pending decision, with the id the ledger itself allocated.
fn pending_decision(ledger: &mut DecisionLedger) -> DecisionId {
    ledger.propose(DecisionProposal {
        action_key: "freeze:background".to_string(),
        target: "pid:4242".to_string(),
        proposed_cycle: 10,
        expires_cycle: 40,
        ..DecisionProposal::default()
    })
}

/// User's claim #4 — the proposal reaches the ledger and is retrievable by the
/// same `DecisionId` the real decision used.
#[test]
fn a_proposal_from_the_real_seam_is_retrievable_by_the_ledgers_own_decision_id() {
    let opportunity = real_opportunity();
    let mut ledger = DecisionLedger::new();
    let id = pending_decision(&mut ledger);

    let proposal = JaneliaRuntime::new(LOAD_MS)
        .propose(&opportunity, id, EVENT_MS)
        .expect("the measured connectome is present, so the seam produces a proposal");

    assert!(
        ledger.attach_janelia_shadow_proposal(proposal.clone()),
        "a proposal naming a live pending decision must attach"
    );

    let found = ledger
        .janelia_shadow_proposal(id)
        .expect("the attached proposal must be retrievable by the id the ledger allocated");
    assert_eq!(
        found, &proposal,
        "the ledger must return the proposal the runtime produced, unchanged"
    );
    assert_eq!(
        found.decision_id(),
        id,
        "the proposal must name the decision the ledger allocated, not one of its own"
    );
}

/// The provenance is what distinguishes a proposal from a number. Every field
/// is asserted against its real source, not against the record itself.
#[test]
fn the_proposal_carries_the_provenance_of_the_circuit_that_produced_it() {
    let opportunity = real_opportunity();
    let mut ledger = DecisionLedger::new();
    let id = pending_decision(&mut ledger);
    let proposal = JaneliaRuntime::new(LOAD_MS)
        .propose(&opportunity, id, EVENT_MS)
        .expect("the seam produces a proposal");

    let provenance = proposal.provenance();
    assert_eq!(
        provenance.dataset(),
        DATASET,
        "the dataset must be the measured connectome's own const"
    );
    assert_eq!(
        provenance.circuit_hash(),
        RECORDED_SHA256,
        "the circuit hash must be the SHA-256 recorded in MALECNS-NOTICE.md"
    );
    assert_eq!(
        provenance.runtime_version(),
        env!("CARGO_PKG_VERSION"),
        "the runtime version must be the build's own"
    );
    assert_eq!(
        provenance.load_timestamp(),
        LOAD_MS,
        "load_timestamp is stamped once, when the runtime was constructed"
    );
    assert_eq!(
        provenance.event_timestamp(),
        EVENT_MS,
        "event_timestamp is the clock read at the reading, not at construction"
    );
    assert_eq!(
        proposal.monotonic_timestamp(),
        provenance.event_timestamp(),
        "the proposal's clock and its provenance's clock are one reading, \
         so they can never disagree"
    );

    assert_eq!(
        proposal.authority(),
        JaneliaAuthority::Shadow,
        "Shadow is the only authority level that exists"
    );
    assert_eq!(
        proposal.context_revision(),
        test_identity(),
        "the proposal must carry the world identity the cycle was decided under"
    );
    assert_ne!(
        proposal.context_revision(),
        WorldIdentity::default(),
        "a defaulted identity would mean the proposal synthesized its own"
    );

    let snapshot = proposal.janelia_snapshot();
    assert_eq!(
        snapshot.len(),
        STIMULUS_CHANNELS,
        "the snapshot records every channel the circuit was shown"
    );
    assert!(
        (f64::from(snapshot[0]) - PRESSURE).abs() < 1e-6,
        "the snapshot must be what the adapter actually encoded, got {}",
        snapshot[0]
    );
    assert_ne!(
        proposal.opportunity_id(),
        0,
        "the opportunity fingerprint must be derived, not left unset"
    );
}

/// A decision that already settled lives in `recent`/`episodic`, not `pending`.
/// The attach path has to reach it there, exactly as `attach_observed_outcome`
/// does — a measurement and a proposal both arrive after the decision closed.
#[test]
fn a_proposal_attaches_to_a_settled_episode_not_only_a_pending_one() {
    let opportunity = real_opportunity();
    let mut ledger = DecisionLedger::new();

    let mut events = CycleDecisionEvents::default();
    events.push(ActuatorDecisionEvent::local(
        "freeze:background",
        "Slack:pid:412",
        10,
        ActuatorDecisionOutcome::Applied,
        "actuation-broker",
        "sigstop returned 0",
    ));
    let episode = ledger.ingest_cycle_events(&mut events).remove(0);

    let proposal = JaneliaRuntime::new(LOAD_MS)
        .propose(&opportunity, episode.id, EVENT_MS)
        .expect("the seam produces a proposal");
    assert!(
        ledger.attach_janelia_shadow_proposal(proposal.clone()),
        "a proposal naming a settled episode must attach"
    );
    assert_eq!(
        ledger.janelia_shadow_proposal(episode.id),
        Some(&proposal),
        "a settled decision's proposal must be retrievable after it left pending"
    );
}

/// A proposal whose envelope the bounded queues never held, or already evicted,
/// must not be silently stored somewhere else. It reports the miss instead.
#[test]
fn a_proposal_naming_no_live_envelope_is_refused_not_misfiled() {
    let opportunity = real_opportunity();
    let mut ledger = DecisionLedger::new();
    let id = pending_decision(&mut ledger);
    let absent = DecisionId(id.0 + 9_999);

    let proposal = JaneliaRuntime::new(LOAD_MS)
        .propose(&opportunity, absent, EVENT_MS)
        .expect("the seam produces a proposal");
    assert!(
        !ledger.attach_janelia_shadow_proposal(proposal),
        "a proposal naming no live envelope must report the miss"
    );
    assert_eq!(
        ledger.janelia_shadow_proposal(absent),
        None,
        "nothing is retrievable for a decision the ledger does not hold"
    );
    assert_eq!(
        ledger.janelia_shadow_proposal(id),
        None,
        "an unmatched proposal must not land on a different decision's envelope"
    );
}
