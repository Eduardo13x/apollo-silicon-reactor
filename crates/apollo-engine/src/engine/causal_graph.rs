//! Causal Graph — learn cause-effect relationships between actions and outcomes.
//!
//! Adapted from memoria-core/src/cognitive_core/causal_inference.rs.
//! Original: DAG-based causal learning with DashMap for concurrent access.
//! Apollo version: single-threaded HashMap, optimized for daemon hot path.
//!
//! Key insight: correlation ≠ causation. Apollo throttles hundreds of processes
//! but only some actually reduce memory pressure. The causal graph tracks:
//!   "throttle:Firefox" → "pressure_drop" with confidence 0.85 (47 observations)
//!   "throttle:contactsd" → "pressure_drop" with confidence 0.12 (30 observations)
//!
//! This feeds back into decide_actions: processes with solid causal links to
//! pressure reduction get throttled first, wasting fewer cycles on ineffective actions.
//!
//! References:
//! - Pearl (2009) "Causality: Models, Reasoning and Inference"
//! - memoria-core causal_inference.rs (constraint-based inference)

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use crate::engine::data_medallion::CuratedLabel;
use crate::engine::installation_identity::InstallationId;
use crate::engine::telemetry_medallion::{ActuatorFamily, EvidenceTier, ResolvedActuatorEvidence};

/// Hard cap for in-cycle edge count. Raised from 500 → 1500 after canary
/// telemetry showed the graph was saturating immediately, causing edges to be
/// evicted before they could accumulate the 3-15 cycles of evidence needed for
/// causal evaluation. Sub-microsecond compaction (0.000375ms) confirms this is
/// safe for CPU budget. [Cormen et al. 2009] §11 — bounded HashMap.
pub const HOT_PATH_EDGE_CAP: usize = 1500;

/// Phase 4.2 — External-event blame window (Sprint 7, 2026-05-16).
///
/// When an external systemic event (thermal throttle, disk I/O spike,
/// network latency jump) precedes an Apollo action within this window,
/// the causal edge produced by the action is tagged with `external_blame`.
/// Tagged edges are surfaced via [`CausalGraph::recent_external_attributions`]
/// so downstream confidence/impact computations can discount actions whose
/// apparent pressure reduction is confounded by the external event.
///
/// [Pearl 2009 §4] interventional vs observational: without isolating
/// external common causes, action attribution conflates "what we did" with
/// "what the environment did anyway".
/// [Rubin 1974] potential outcomes: a confounded effect is not a treatment
/// effect — the counterfactual where Apollo did nothing must be considered.
pub const EXTERNAL_BLAME_WINDOW: Duration = Duration::from_secs(10);

/// Cap on the external-event ring buffer. O(1) amortized append, bounded
/// memory. Sized so a daemon emitting one event per cycle (~500ms cadence)
/// retains ≈ 50s of history, comfortably > [`EXTERNAL_BLAME_WINDOW`].
pub const EXTERNAL_RING_CAP: usize = 100;

/// Phase 4.2 CONSUMER (Sprint 11) — fractional impact-score discount
/// applied to causal edges whose formation coincided with an external
/// event inside [`EXTERNAL_BLAME_WINDOW`]. 0.30 means 70% of the
/// pressure-drop credit is retained for the apollo action, 30% is
/// reassigned to the confounder. Conservative — set by NotebookLM
/// 2026-05-16 verdict to avoid silencing legitimate effective actions
/// that merely happened to coincide with thermal events.
/// [Pearl 2009 §3] interventional vs observational; [Rubin 1974]
/// potential outcomes — when treatment + confounder co-occur, the
/// effective causal effect of treatment alone is bounded below the
/// observed correlation.
pub const EXTERNAL_BLAME_PENALTY: f32 = 0.30;

/// Cap on how many recent edges are scanned by
/// [`CausalGraph::recent_external_attributions`]. Matches `EXTERNAL_RING_CAP`
/// so the accessor reports counts over the same logical horizon as the
/// blame window.
const RECENT_EDGES_FOR_ATTRIBUTION: usize = 100;

const CURATED_EMA_ALPHA: f32 = 0.15;
const CURATED_EFFECTIVE_DELTA: f32 = 0.01;
const MAX_CURATED_PRESSURE_DELTA: f32 = 0.35;
const CURATED_RETENTION_WEIGHT: f32 = 0.05;
const CURATED_MATURE_EVIDENCE: f32 = 10.0;

fn known_curated_workload(workload: &str) -> bool {
    matches!(
        workload,
        "idle" | "browsing" | "build" | "llm-inference" | "any"
    )
}

/// Phase 4.2 — Class of external systemic event that can confound Apollo's
/// causal attribution. These are NOT Apollo actions; they are environmental
/// observables that drive pressure independently of any decision the daemon
/// makes. Recording them via [`CausalGraph::record_external_event`] enables
/// follow-up actions to be tagged with `external_blame` so dashboards and
/// downstream scoring can discount confounded edges.
///
/// [Pearl 2009 §4] — exogenous events form the "U" set in a causal model;
/// failing to condition on them inflates apparent action effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExternalEventKind {
    /// Thermal pressure forced an SoC clock-down (and therefore a "natural"
    /// pressure drop) — usually visible through IOKit thermal state or the
    /// pmset throttling flag. Wiring point: `thermal_manager` /
    /// `apple_owned::thermal` (deferred).
    ThermalThrottle,
    /// Sustained disk I/O wait completed (e.g., Spotlight indexer reaching
    /// a quiescent window, or a Time Machine snapshot finishing). Wiring
    /// point: `background_collectors::disk` / `mach_pressure` (deferred).
    DiskIOSpike,
    /// Network latency or throughput jumped (Wi-Fi handoff, VPN reconnect,
    /// captive-portal redirect) creating user-perceived stall coincident
    /// with a real pressure drop driven by Brave/Chromium tab swap.
    /// Wiring point: `network_optimizer` (deferred).
    NetworkLatencySpike,
}

/// Gold-only outcome statistics used by the world model. These values are
/// deliberately separate from the graph's fast/slow observational edges:
/// only outcomes admitted by the medallion trust boundary may update them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CuratedPredictionStats {
    pub observations: u32,
    pub effective_observations: u32,
    pub avg_pressure_drop: f32,
    pub data_quality: f32,
    pub last_cycle: u64,
}

impl CuratedPredictionStats {
    fn observe(&mut self, pressure_drop: f32, quality: f32, cycle: u64) {
        let target = pressure_drop.clamp(-MAX_CURATED_PRESSURE_DELTA, MAX_CURATED_PRESSURE_DELTA);
        let predicted_drop = target.max(0.0);
        let quality = quality.clamp(0.0, 1.0);
        if self.observations == 0 {
            self.avg_pressure_drop = predicted_drop;
            self.data_quality = quality;
        } else {
            self.avg_pressure_drop = self.avg_pressure_drop * (1.0 - CURATED_EMA_ALPHA)
                + predicted_drop * CURATED_EMA_ALPHA;
            self.data_quality =
                self.data_quality * (1.0 - CURATED_EMA_ALPHA) + quality * CURATED_EMA_ALPHA;
        }
        self.observations = self.observations.saturating_add(1);
        if target >= CURATED_EFFECTIVE_DELTA {
            self.effective_observations = self.effective_observations.saturating_add(1);
        }
        self.last_cycle = cycle;
    }

    fn sanitize(&mut self) {
        self.effective_observations = self.effective_observations.min(self.observations);
        self.avg_pressure_drop = if self.avg_pressure_drop.is_finite() {
            self.avg_pressure_drop
                .clamp(0.0, MAX_CURATED_PRESSURE_DELTA)
        } else {
            0.0
        };
        self.data_quality = if self.data_quality.is_finite() {
            self.data_quality.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.observations == 0 {
            self.effective_observations = 0;
            self.avg_pressure_drop = 0.0;
            self.data_quality = 0.0;
            self.last_cycle = 0;
        }
    }

    fn impact_score(self) -> f32 {
        let maturity = (self.observations as f32 / CURATED_MATURE_EVIDENCE).min(1.0);
        self.data_quality * (self.avg_pressure_drop + CURATED_RETENTION_WEIGHT * maturity)
    }
}

/// Aggregate and contextual Gold evidence for one action-conditioned edge.
/// Fixed fields keep memory bounded and avoid a per-edge workload HashMap.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct CuratedCausalEvidence {
    aggregate: CuratedPredictionStats,
    idle: CuratedPredictionStats,
    browsing: CuratedPredictionStats,
    build: CuratedPredictionStats,
    llm_inference: CuratedPredictionStats,
}

impl CuratedCausalEvidence {
    fn observe(&mut self, workload: &str, pressure_drop: f32, quality: f32, cycle: u64) {
        self.aggregate.observe(pressure_drop, quality, cycle);
        let contextual = match workload {
            "idle" => Some(&mut self.idle),
            "browsing" => Some(&mut self.browsing),
            "build" => Some(&mut self.build),
            "llm-inference" => Some(&mut self.llm_inference),
            "any" => None,
            _ => None,
        };
        if let Some(stats) = contextual {
            stats.observe(pressure_drop, quality, cycle);
        }
    }

    fn contextual(&self, workload: &str) -> Option<CuratedPredictionStats> {
        let stats = match workload {
            "idle" => &self.idle,
            "browsing" => &self.browsing,
            "build" => &self.build,
            "llm-inference" => &self.llm_inference,
            _ => return None,
        };
        (stats.observations > 0).then_some(*stats)
    }

    fn sanitize(&mut self) {
        self.aggregate.sanitize();
        self.idle.sanitize();
        self.browsing.sanitize();
        self.build.sanitize();
        self.llm_inference.sanitize();
    }
}

/// Read-only projection exposed to the world model. `contextual` contains
/// same-workload Gold evidence when available; `aggregate` is its fallback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CuratedPredictionEvidence {
    pub aggregate: CuratedPredictionStats,
    pub contextual: Option<CuratedPredictionStats>,
}

/// A causal edge: action X caused outcome Y with measured confidence.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CausalEdge {
    /// Cause (e.g., "throttle:Safari", "freeze:Dropbox").
    pub cause: String,
    /// Effect (e.g., "pressure_drop", "pressure_unchanged").
    pub effect: String,
    /// Bayesian confidence [0, 1]. Updated with each observation.
    pub confidence: f32,
    /// Total observations supporting or refuting this edge.
    pub evidence_count: u32,
    /// Typical latency in cycles between cause and observed effect.
    pub latency_cycles: u8,
    /// EMA of actual pressure delta when this edge fired (effective observations only).
    /// Captures HOW MUCH pressure dropped, not just WHETHER it dropped.
    /// Range: 0.0–1.0. Init: 0.0 (no observations yet).
    pub avg_delta: f32,
    /// Slow-horizon confidence [0, 1]. Evaluated at 15 cycles (~7.5s at 2Hz).
    /// Captures delayed causal effects: page decompression, swap writeback,
    /// memory compaction. [Granger 1969] longer windows for delayed causation.
    pub slow_confidence: f32,
    /// EMA of pressure delta at slow horizon. Separate from fast avg_delta
    /// because memory reclaim often produces larger delayed drops.
    pub slow_avg_delta: f32,
    /// Mechanism attribution: which resource channel carried the causal effect.
    /// Tracks EMA of RSS delta, CPU delta, and swap delta per edge.
    /// [Pearl 2009] Ch.3 — mediation analysis: identify causal pathways.
    pub mechanism: MechanismAttribution,
    /// Phase 4.2 — external-event blame tag (Sprint 7).
    ///
    /// When an external systemic event (thermal throttle, disk-I/O spike,
    /// network latency jump) preceded this action within
    /// [`EXTERNAL_BLAME_WINDOW`], the edge is tagged here so downstream
    /// scoring can recognize that the observed pressure drop may be a
    /// confounded effect, not a treatment effect.
    ///
    /// `None` = no recent external event (clean attribution).
    /// `Some(kind)` = attribution is suspect; the indicated environment
    /// event likely confounds the apparent action effect.
    /// [Pearl 2009 §4] interventional vs observational distinction.
    /// [Rubin 1974] potential outcomes — confounded effects are not
    /// treatment effects.
    #[serde(default)]
    pub external_blame: Option<ExternalEventKind>,
    /// Private Gold-only stream. Raw graph evaluators cannot mutate it;
    /// admission is mediated by `CausalGraph::observe_curated_outcome`.
    #[serde(default)]
    curated: CuratedCausalEvidence,
}

/// Tracks WHICH resource changed when an action was effective.
/// Answers "WHY did throttling X reduce pressure?" — was it RSS release,
/// CPU reduction, or swap avoidance?
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MechanismAttribution {
    /// EMA of RSS delta (MB) when action was effective. Positive = RSS freed.
    pub rss_delta_mb: f32,
    /// EMA of CPU delta (%) when action was effective. Positive = CPU freed.
    pub cpu_delta_pct: f32,
    /// EMA of swap delta (MB) when action was effective. Positive = swap avoided/freed.
    pub swap_delta_mb: f32,
    /// Observation count for mechanism data.
    pub observations: u32,
}

impl MechanismAttribution {
    /// Update mechanism EMAs with observed deltas.
    fn observe(&mut self, rss_mb: f32, cpu_pct: f32, swap_mb: f32) {
        const ALPHA: f32 = 0.15;
        self.rss_delta_mb = self.rss_delta_mb * (1.0 - ALPHA) + rss_mb * ALPHA;
        self.cpu_delta_pct = self.cpu_delta_pct * (1.0 - ALPHA) + cpu_pct * ALPHA;
        self.swap_delta_mb = self.swap_delta_mb * (1.0 - ALPHA) + swap_mb * ALPHA;
        self.observations += 1;
    }

    /// Primary mechanism: which resource channel explains the most effect.
    pub fn primary(&self) -> &'static str {
        if self.observations < 3 {
            return "unknown";
        }
        let rss = self.rss_delta_mb.abs();
        let cpu = self.cpu_delta_pct.abs();
        let swap = self.swap_delta_mb.abs();
        if rss >= cpu && rss >= swap {
            "rss"
        } else if cpu >= swap {
            "cpu"
        } else {
            "swap"
        }
    }
}

impl CausalEdge {
    /// pub(crate) since 2026-06-12: world_model tests construct edges
    /// directly to pin the from_parts admission contract.
    pub(crate) fn new(cause: &str, effect: &str) -> Self {
        Self {
            cause: cause.to_string(),
            effect: effect.to_string(),
            confidence: 0.5, // uninformed prior
            evidence_count: 0,
            latency_cycles: 3, // default: expect effect within 3 cycles
            avg_delta: 0.0,
            slow_confidence: 0.5,
            slow_avg_delta: 0.0,
            mechanism: MechanismAttribution::default(),
            external_blame: None,
            curated: CuratedCausalEvidence::default(),
        }
    }

    fn observe_curated(&mut self, workload: &str, pressure_drop: f32, quality: f32, cycle: u64) {
        self.curated
            .observe(workload, pressure_drop, quality, cycle);
    }

    pub(crate) fn sanitize_curated(&mut self) {
        self.curated.sanitize();
    }

    pub(crate) fn has_curated_evidence(&self) -> bool {
        self.curated.aggregate.observations > 0
    }

    /// Gold admitted this action and none of those admissions were an effective
    /// host treatment. A solid raw edge must not invent a skill success from it.
    pub fn curated_host_treatment_failed(&self) -> bool {
        self.has_curated_evidence() && self.curated.aggregate.effective_observations == 0
    }

    fn curated_impact_score(&self) -> f32 {
        self.curated.aggregate.impact_score()
    }

    /// Bayesian update: blend new evidence into confidence.
    /// When effective, also track the magnitude of the pressure delta.
    #[allow(dead_code)]
    fn update(&mut self, was_effective: bool) {
        self.update_with_delta(was_effective, 0.0);
    }

    /// Bayesian update with observed pressure delta magnitude.
    fn update_with_delta(&mut self, was_effective: bool, delta: f32) {
        self.evidence_count += 1;
        let target = if was_effective { 1.0 } else { 0.0 };
        self.confidence = self.confidence * 0.9 + target * 0.1;
        // Always apply EMA decay; target = observed delta when effective, else 0.
        // Prevents avg_delta from freezing at historical highs when an edge stops
        // being effective — repeated failures should decay it toward 0.
        let delta_target = if was_effective && delta > 0.0 {
            delta
        } else {
            0.0
        };
        self.avg_delta = self.avg_delta * 0.85 + delta_target * 0.15;
    }

    /// Update slow-horizon confidence (15-cycle eval window).
    fn update_slow(&mut self, was_effective: bool, delta: f32) {
        let target = if was_effective { 1.0 } else { 0.0 };
        self.slow_confidence = self.slow_confidence * 0.9 + target * 0.1;
        let delta_target = if was_effective && delta > 0.0 {
            delta
        } else {
            0.0
        };
        self.slow_avg_delta = self.slow_avg_delta * 0.85 + delta_target * 0.15;
    }

    /// Impact score: confidence × avg_delta. Ranks edges by real-world effect.
    /// A solid edge with 0.80 confidence and 0.10 avg drop scores higher
    /// than one with 0.90 confidence but only 0.02 avg drop.
    /// [Granger 1969] Blends fast (3-cycle) and slow (15-cycle) horizons.
    ///
    /// **Phase 4.2 CONSUMER (Sprint 11, 2026-05-16)** — when `external_blame`
    /// is `Some`, the edge formed concurrent with an external event
    /// (ThermalThrottle / DiskIOSpike / NetworkLatencySpike) within
    /// `EXTERNAL_BLAME_WINDOW`. The pressure drop attributed to this edge
    /// is **confounded** by the external event: a sustained thermal
    /// throttle reduces wall-clock work → lower CPU → lower memory churn,
    /// matching whatever Apollo did simultaneously. Without a confounder
    /// adjustment, the spurious correlation hardens into a "solid" edge
    /// and biases all future action selection toward whatever Apollo
    /// happened to do during thermal events.
    ///
    /// Per [Pearl 2009 §3] interventional-vs-observational distinction: we
    /// cannot fully discount the edge (Apollo may STILL have helped), but
    /// we DO downweight it by `EXTERNAL_BLAME_PENALTY = 0.30` (70% credit
    /// retained, 30% attributed to the confounder). Conservative enough to
    /// not silence legitimate effective actions; strict enough to keep
    /// thermal-coincident actions from dominating the impact ranking.
    pub fn impact_score(&self) -> f32 {
        let fast = self.confidence * self.avg_delta;
        let slow = self.slow_confidence * self.slow_avg_delta;
        // Take the max: if slow horizon shows bigger effect, use it.
        // This captures delayed effects like memory reclaim.
        let raw = fast.max(slow);
        if self.external_blame.is_some() {
            raw * (1.0 - EXTERNAL_BLAME_PENALTY)
        } else {
            raw
        }
    }

    /// Edge is solid: high confidence with sufficient evidence.
    pub fn is_solid(&self) -> bool {
        self.confidence > 0.7 && self.evidence_count >= 5
    }

    /// Edge is weak: low confidence despite sufficient evidence.
    pub fn is_weak(&self) -> bool {
        self.confidence < 0.25 && self.evidence_count >= 5
    }
}

/// Snapshot of process resource state at action time — for mechanism attribution.
#[derive(Clone, Default)]
pub struct ResourceSnapshot {
    /// RSS in MB at action time.
    pub rss_mb: f32,
    /// CPU % at action time.
    pub cpu_pct: f32,
    /// Swap used in MB at action time.
    pub swap_mb: f32,
}

/// Pending action waiting for outcome observation.
#[derive(Clone)]
struct PendingAction {
    /// Process or group that was acted on.
    action_key: String,
    /// Memory pressure at the time of action.
    pressure_at_action: f32,
    /// Cycle when the action was taken.
    cycle: u64,
    /// Resource snapshot at action time — for mechanism attribution.
    resources: ResourceSnapshot,
    /// Phase 4.2 — external-event blame captured at record time.
    /// `Some(kind)` iff an external event fired within
    /// [`EXTERNAL_BLAME_WINDOW`] *before* the action was recorded.
    external_blame: Option<ExternalEventKind>,
}

/// Phase 4.2 — Entry in the external-event ring buffer.
#[derive(Clone, Copy)]
struct ExternalEventRecord {
    kind: ExternalEventKind,
    /// Wall-clock time the external event fired.
    at: SystemTime,
    /// Pressure observed when the event was reported (informational —
    /// kept for future debrief / heatmap surfaces).
    #[allow(dead_code)]
    pressure_before: f64,
}

/// Causal graph tracking action → outcome relationships.
pub struct CausalGraph {
    /// Directed edges: (cause, effect) → CausalEdge.
    edges: HashMap<(String, String), CausalEdge>,
    /// Actions waiting for fast outcome evaluation (3 cycles).
    pending: std::collections::VecDeque<PendingAction>,
    /// Actions waiting for slow outcome evaluation (15 cycles).
    /// [Granger 1969] Captures delayed causal effects: page decompression,
    /// swap writeback, compaction. Separate queue to avoid inflating fast eval.
    pending_slow: std::collections::VecDeque<PendingAction>,
    /// Cycles to wait before evaluating outcome (fast horizon).
    eval_delay: u8,
    /// Counter for edges evicted due to hot-path capacity limits.
    evictions_total: u64,
    /// Phase 4.2 — bounded ring buffer of recent external events.
    /// Capped at [`EXTERNAL_RING_CAP`]. O(1) amortized append: when full
    /// we shift the oldest entry out (since cap is small, this is fine).
    /// Stored most-recent-last so a backward scan finds the freshest first.
    external_events: Vec<ExternalEventRecord>,
    /// Phase 4.2 — chronological log of external-blame tags emitted onto
    /// edges. Capped at [`RECENT_EDGES_FOR_ATTRIBUTION`] entries. The
    /// accessor [`CausalGraph::recent_external_attributions`] aggregates
    /// this into per-kind counts so dashboards can answer "how many of
    /// our recent attributions are confounded?".
    recent_external_taints: std::collections::VecDeque<ExternalEventKind>,
    /// Calibration-only (2026-06-20): signed EMA of the realized post-action
    /// net pressure delta `(delta - drift_fast)` for resolved fast-horizon
    /// edges — the SAME population/estimator that feeds `avg_delta`, but NOT
    /// rectified to ≥0. This is the honest "actual" for MetaCognition's debias.
    /// The old actual (`causal_effect(pressure_velocity_short())`) measured
    /// NO-ACTION drift residual (`pressure_velocity_short` is zeroed on acted
    /// cycles, outcome_tracker.rs:1275) → comparing it to `avg_delta` was
    /// apples-to-oranges → the debias pinned at floor 0.25 / phantom ~16x
    /// over-promise. Read ONLY by `realized_net_delta_ema()` → the neuro-tick
    /// actual side. NEVER feeds avg_delta, impact_score, world_model.imagine,
    /// or any freeze/throttle gate. Runtime-only (CausalGraph is not serde —
    /// edges persist via learned_state); re-warms in ~tens of action cycles.
    realized_net_delta_ema: f32,
    /// Observation count for the calibration accumulator (gates cold-start).
    realized_net_obs: u32,
    /// Runtime generation for the Gold-only stream consumed by WorldModel.
    /// Raw causal updates intentionally do not invalidate that snapshot.
    curated_revision: u64,
}

const EFFECT_PRESSURE_DROP: &str = "pressure_drop";
const EFFECT_PRESSURE_UNCHANGED: &str = "pressure_no_change";
/// Minimum pressure delta to count as a "drop".
const MIN_DELTA: f32 = 0.02;

impl Default for CausalGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl CausalGraph {
    pub fn new() -> Self {
        Self {
            edges: HashMap::new(),
            pending: std::collections::VecDeque::new(),
            pending_slow: std::collections::VecDeque::new(),
            eval_delay: 3,
            evictions_total: 0,
            external_events: Vec::new(),
            recent_external_taints: std::collections::VecDeque::new(),
            realized_net_delta_ema: 0.0,
            realized_net_obs: 0,
            curated_revision: 0,
        }
    }

    /// Calibration-only: signed EMA of realized post-action net pressure delta,
    /// gated on `min_obs` so cold-start noise does not poison the debias actual.
    /// Read by daemon_neuro_tick as the "actual" for MetaCognition's CausalGraph
    /// debias — the matched estimator/population for `avg_delta`'s "predicted".
    /// Returns `None` until warm. NEVER feeds a decision path.
    pub fn realized_net_delta_ema(&self, min_obs: u32) -> Option<f32> {
        (self.realized_net_obs >= min_obs).then_some(self.realized_net_delta_ema)
    }

    /// Phase 4.2 — Record an external systemic event (thermal throttle,
    /// disk-I/O spike, network latency jump). Subsequent actions recorded
    /// within [`EXTERNAL_BLAME_WINDOW`] inherit this event as their
    /// `external_blame` tag.
    ///
    /// Bounded work: O(1) amortized. The ring buffer is capped at
    /// [`EXTERNAL_RING_CAP`]; on overflow the oldest entry is removed.
    ///
    /// **Wiring**: this method is intentionally **not** called from the
    /// daemon in Phase 4.2's first commit — observability for the three
    /// signals lives in separate modules (thermal: `apple_owned`/
    /// `thermal_manager`; disk: `background_collectors`; network:
    /// `network_optimizer`). Wiring is deferred to a follow-up commit to
    /// keep blast radius contained.
    ///
    /// [Pearl 2009 §4] register exogenous events so they can be
    /// conditioned on; otherwise effect estimates are biased.
    pub fn record_external_event(
        &mut self,
        kind: ExternalEventKind,
        pressure_before: f64,
        ts: SystemTime,
    ) {
        // Drop oldest if we'd exceed the cap (preserve chronological order).
        if self.external_events.len() >= EXTERNAL_RING_CAP {
            self.external_events.remove(0);
        }
        self.external_events.push(ExternalEventRecord {
            kind,
            at: ts,
            pressure_before,
        });
    }

    /// Phase 4.2 — Find the most recent external event still within
    /// [`EXTERNAL_BLAME_WINDOW`] of `now`. Returns `None` when the buffer
    /// is empty or all entries are stale.
    ///
    /// Backwards scan: typical N is small (≤100) and most-recent-last
    /// ordering means we usually exit on the first iteration.
    fn external_blame_for(&self, now: SystemTime) -> Option<ExternalEventKind> {
        for rec in self.external_events.iter().rev() {
            match now.duration_since(rec.at) {
                Ok(age) if age <= EXTERNAL_BLAME_WINDOW => return Some(rec.kind),
                Ok(_) => return None, // past the window; older entries are even older
                Err(_) => continue,   // clock skew (rec.at > now) — skip
            }
        }
        None
    }

    /// Sprint 12 Convergence #4 (2026-05-17). Public probe: is there a
    /// recent external event of `kind` still within
    /// [`EXTERNAL_BLAME_WINDOW`] of `now`?
    ///
    /// Used by the daemon convergence probe to correlate scorer
    /// overrides with thermal throttling — when both fire in the same
    /// window, the learned policy is misbehaving under thermal stress
    /// and the rollback guard should be told to react with elevated
    /// sensitivity. Reads, never mutates.
    pub fn has_recent_external_event(&self, kind: ExternalEventKind, now: SystemTime) -> bool {
        for rec in self.external_events.iter().rev() {
            if rec.kind != kind {
                continue;
            }
            match now.duration_since(rec.at) {
                Ok(age) if age <= EXTERNAL_BLAME_WINDOW => return true,
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
        false
    }

    /// Phase 4.2 — Aggregate counts of external-blame tags emitted onto
    /// the last [`RECENT_EDGES_FOR_ATTRIBUTION`] tainted edges. Surfaces
    /// for runtime-metrics dashboards.
    ///
    /// Returns a `Vec<(kind, count)>` rather than a HashMap so callers can
    /// rely on a stable ordering and don't need to import the enum just
    /// to iterate.
    pub fn recent_external_attributions(&self) -> Vec<(ExternalEventKind, u32)> {
        let mut thermal = 0u32;
        let mut disk = 0u32;
        let mut net = 0u32;
        for k in &self.recent_external_taints {
            match k {
                ExternalEventKind::ThermalThrottle => thermal += 1,
                ExternalEventKind::DiskIOSpike => disk += 1,
                ExternalEventKind::NetworkLatencySpike => net += 1,
            }
        }
        let mut out = Vec::with_capacity(3);
        if thermal > 0 {
            out.push((ExternalEventKind::ThermalThrottle, thermal));
        }
        if disk > 0 {
            out.push((ExternalEventKind::DiskIOSpike, disk));
        }
        if net > 0 {
            out.push((ExternalEventKind::NetworkLatencySpike, net));
        }
        out
    }

    /// Phase 4.2 — internal helper to push a taint record, bounded by
    /// [`RECENT_EDGES_FOR_ATTRIBUTION`].
    fn note_external_taint(&mut self, kind: ExternalEventKind) {
        // INVALIDATION RULE: FIFO cap at RECENT_EDGES_FOR_ATTRIBUTION.
        // VecDeque: O(1) pop_front replaces O(N) Vec::remove(0).
        if self.recent_external_taints.len() >= RECENT_EDGES_FOR_ATTRIBUTION {
            self.recent_external_taints.pop_front();
        }
        self.recent_external_taints.push_back(kind);
    }

    /// Record that an action was taken on a process/group.
    /// Called after execute_actions with the names of throttled/frozen processes.
    pub fn record_action(&mut self, action_key: &str, pressure: f32, cycle: u64) {
        self.record_action_with_resources(action_key, pressure, cycle, ResourceSnapshot::default());
    }

    /// Admit one resolved action outcome into the Gold-only causal stream.
    /// Returns false without mutation unless the medallion label is Gold and
    /// all remaining inputs satisfy this module's structural contract.
    pub fn observe_curated_outcome(
        &mut self,
        action_key: &str,
        workload: &str,
        pressure_drop: f64,
        cycle: u64,
        label: CuratedLabel,
    ) -> bool {
        if !label.is_gold()
            || label.rejection.is_some()
            || action_key.is_empty()
            || !known_curated_workload(workload)
            || !pressure_drop.is_finite()
            || pressure_drop.abs() > MAX_CURATED_PRESSURE_DELTA as f64
            || !label.quality_score.is_finite()
            || !(0.0..=1.0).contains(&label.quality_score)
        {
            return false;
        }

        self.observe_curated_values(
            action_key,
            workload,
            pressure_drop,
            cycle,
            label.quality_score,
        )
    }

    /// Admit a universal-medallion Gold result into the same pressure-causal
    /// endpoint. Legacy pressure actions keep their LearningPipeline writer so
    /// one physical intervention can never be counted twice.
    pub fn observe_actuator_outcome(
        &mut self,
        evidence: &ResolvedActuatorEvidence,
        local_installation_id: InstallationId,
    ) -> bool {
        if evidence.tier != EvidenceTier::Gold
            || matches!(
                evidence.family,
                ActuatorFamily::Throttle | ActuatorFamily::Freeze | ActuatorFamily::Memorystatus
            )
            || evidence.action_key.is_empty()
            || !local_installation_id.is_known()
            || evidence.installation_id != local_installation_id
            || !known_curated_workload(&evidence.workload)
            || !evidence.quality.is_finite()
            || !(0.0..=1.0).contains(&evidence.quality)
            || !evidence.net_state_delta.pressure.is_finite()
        {
            return false;
        }

        let pressure_fell = -evidence.net_state_delta.pressure;
        // A pressure drop that hurt the host is admitted as a zero treatment,
        // the same rule the curated throttle path already uses. The objective
        // window stays on the outcome counters.
        let host_regressed = (evidence.utility.apollo_utility.is_finite()
            && evidence.utility.apollo_utility < 0.0)
            || !evidence.net_state_delta.fluidity.is_finite()
            || evidence.net_state_delta.fluidity < -0.02
            || !evidence.net_state_delta.stall.is_finite()
            || evidence.net_state_delta.stall > 0.02;
        let pressure_drop = if host_regressed { 0.0 } else { pressure_fell };
        if pressure_drop.abs() > MAX_CURATED_PRESSURE_DELTA as f64 {
            return false;
        }
        self.observe_curated_values(
            &evidence.action_key,
            &evidence.workload,
            pressure_drop,
            evidence.resolved_cycle,
            evidence.quality,
        )
    }

    fn observe_curated_values(
        &mut self,
        action_key: &str,
        workload: &str,
        pressure_drop: f64,
        cycle: u64,
        quality: f64,
    ) -> bool {
        let key = (action_key.to_string(), EFFECT_PRESSURE_DROP.to_string());
        {
            let edge = self
                .edges
                .entry(key)
                .or_insert_with(|| CausalEdge::new(action_key, EFFECT_PRESSURE_DROP));
            edge.observe_curated(workload, pressure_drop as f32, quality as f32, cycle);
        }
        self.compact_edges_if_needed();
        self.curated_revision = self.curated_revision.wrapping_add(1);
        true
    }

    pub fn curated_revision(&self) -> u64 {
        self.curated_revision
    }

    /// Record action with resource snapshot for mechanism attribution.
    /// [Pearl 2009] Ch.3 mediation: track resource channels (RSS, CPU, swap)
    /// to learn WHY an action was effective, not just WHETHER.
    ///
    /// Phase 4.2: also captures any external event still inside
    /// [`EXTERNAL_BLAME_WINDOW`]. The captured tag flows through both the
    /// fast and slow `PendingAction` queues so the resulting edge is
    /// marked `external_blame: Some(kind)` regardless of which horizon
    /// produced the credit.
    pub fn record_action_with_resources(
        &mut self,
        action_key: &str,
        pressure: f32,
        cycle: u64,
        resources: ResourceSnapshot,
    ) {
        let external_blame = self.external_blame_for(SystemTime::now());
        let action = PendingAction {
            action_key: action_key.to_string(),
            pressure_at_action: pressure,
            cycle,
            resources: resources.clone(),
            external_blame,
        };
        self.pending.push_back(action.clone());
        self.pending_slow.push_back(action);
        // INVALIDATION RULE: cap at 200; drop 100 oldest on overflow.
        // VecDeque drain(..100) is O(100) front pops vs O(N) Vec shift.
        if self.pending.len() > 200 {
            self.pending.drain(..100);
        }
        if self.pending_slow.len() > 200 {
            self.pending_slow.drain(..100);
        }
    }

    /// Evaluate pending actions against current pressure.
    /// Called each cycle — checks actions that are old enough for evaluation.
    /// Now also accepts current resource snapshot for mechanism attribution.
    pub fn evaluate(&mut self, current_pressure: f32, current_cycle: u64) {
        // drift_fast = drift_slow = 0.0 ⇒ identical to pre-drift-adjustment
        // behavior, so all 2-arg `evaluate(...)` call sites stay unchanged.
        self.evaluate_with_resources(
            current_pressure,
            current_cycle,
            &ResourceSnapshot::default(),
            0.0,
            0.0,
        );
    }

    /// Evaluate with resource snapshots for mechanism attribution.
    /// [Pearl 2009] Ch.3 mediation analysis + [Granger 1969] multi-horizon.
    pub fn evaluate_with_resources(
        &mut self,
        current_pressure: f32,
        current_cycle: u64,
        current_resources: &ResourceSnapshot,
        drift_fast: f32, // pressure_velocity_short() — per-sample natural drop
        drift_slow: f32, // natural_drift() scaled to the 15-cycle slow window
    ) {
        // Phase 4.2 — collect blame tags here, apply after the borrow ends.
        // We can't call `&mut self.note_external_taint(...)` while a
        // `&mut edge` borrow of `self.edges` is live, so batch and replay.
        let mut blame_to_note: Vec<ExternalEventKind> = Vec::new();

        // ── Fast horizon: 3 cycles (~1.5s) ──────────────────────────────────
        let delay = self.eval_delay as u64;
        let mut i = 0;
        while i < self.pending.len() {
            if current_cycle.saturating_sub(self.pending[i].cycle) >= delay {
                let pending = self
                    .pending
                    .swap_remove_back(i)
                    .expect("idx in bounds (while i < len)");
                let delta = pending.pressure_at_action - current_pressure;
                // High-swap regime: natural pressure drift is 3-4% per cycle due
                // to kernel compressor flushes, independent of Apollo actions.
                // Require a larger delta to credit an edge as causal; otherwise
                // the graph attributes natural reclaim to throttle actions and
                // builds overconfident edges (predicted=0.90 vs actual=0.30).
                // [Pearl 2009] §3: confounding — swap flushes are a common cause
                // of both "we acted" and "pressure dropped"; higher bar required.
                let effective_min_delta = if pending.resources.swap_mb > 2000.0 {
                    MIN_DELTA * 2.0
                } else {
                    MIN_DELTA
                };
                // Causal effectiveness must beat the do-nothing trajectory,
                // not merely coincide with a raw pressure drop. Otherwise
                // natural compressor/swap reclaim can manufacture mechanisms
                // and later inflate AIS Wisdom. Only positive natural-drop
                // drift is subtracted here; a naturally worsening host may
                // legitimately strengthen evidence that an action arrested it.
                let net_delta = delta - drift_fast.max(0.0);
                let was_effective = net_delta >= effective_min_delta;

                // Calibration mirror (2026-06-20, R2 fix): record the SIGNED net
                // `(delta - drift_fast)` on the SAME (action) population that
                // feeds `avg_delta`, so MetaCognition's debias compares like with
                // like. Rectification stays on `avg_delta` (decisions, line ~620);
                // the signed net is the honest realized outcome for calibration
                // only. Placed before the `self.edges` borrow below to avoid a
                // borrow conflict; reads only locals `delta`/`drift_fast`.
                {
                    const NET_ALPHA: f32 = 0.15; // matches the avg_delta EMA weight
                    let net = delta - drift_fast; // signed: <0 means pressure rose
                    self.realized_net_delta_ema =
                        self.realized_net_delta_ema * (1.0 - NET_ALPHA) + net * NET_ALPHA;
                    self.realized_net_obs = self.realized_net_obs.saturating_add(1);
                }

                let (effect, anti_effect) = if was_effective {
                    (EFFECT_PRESSURE_DROP, EFFECT_PRESSURE_UNCHANGED)
                } else {
                    (EFFECT_PRESSURE_UNCHANGED, EFFECT_PRESSURE_DROP)
                };

                let key = (pending.action_key.clone(), effect.to_string());
                let edge = self
                    .edges
                    .entry(key)
                    .or_insert_with(|| CausalEdge::new(&pending.action_key, effect));
                // Drift-adjust the magnitude: avg_delta becomes the NET causal
                // effect (raw drop minus the do-nothing counterfactual), matching
                // the Rubin 1974 drift-adjusted "actual" MetaCognition measures.
                // was_effective above stays on RAW delta — confidence semantics
                // unchanged; only the magnitude EMA is corrected.
                edge.update_with_delta(true, net_delta.max(0.0));

                // Mechanism attribution: what resource channel changed?
                if was_effective {
                    let rss_d = pending.resources.rss_mb - current_resources.rss_mb;
                    let cpu_d = pending.resources.cpu_pct - current_resources.cpu_pct;
                    let swap_d = pending.resources.swap_mb - current_resources.swap_mb;
                    edge.mechanism
                        .observe(rss_d.max(0.0), cpu_d.max(0.0), swap_d.max(0.0));
                }

                // Phase 4.2 — propagate external blame onto the resulting
                // pressure_drop edge. We tag only the pressure_drop edge
                // (the "we caused a drop" claim is what the blame
                // discounts); pressure_no_change edges are not a credit we
                // are confusing with external behaviour.
                if effect == EFFECT_PRESSURE_DROP {
                    if let Some(kind) = pending.external_blame {
                        edge.external_blame = Some(kind);
                        blame_to_note.push(kind);
                    }
                }

                let anti_key = (pending.action_key, anti_effect.to_string());
                self.edges
                    .entry(anti_key)
                    .or_insert_with_key(|k| CausalEdge::new(&k.0, anti_effect))
                    .update_with_delta(false, 0.0);
            } else {
                i += 1;
            }
        }

        // ── Slow horizon: 15 cycles (~7.5s) — captures memory reclaim ───────
        // [Granger 1969] Delayed causation: page decompression, swap writeback,
        // VM compaction happen 3-10s after a throttle/freeze. The fast 3-cycle
        // window misses these entirely. Slow horizon catches them.
        const SLOW_DELAY: u64 = 15;
        let mut j = 0;
        while j < self.pending_slow.len() {
            if current_cycle.saturating_sub(self.pending_slow[j].cycle) >= SLOW_DELAY {
                let pending = self
                    .pending_slow
                    .swap_remove_back(j)
                    .expect("idx in bounds (while j < len)");
                let delta = pending.pressure_at_action - current_pressure;
                let net_delta = delta - drift_slow.max(0.0);
                let was_effective = net_delta >= MIN_DELTA;

                // Update slow-horizon confidence on the pressure_drop edge.
                let drop_key = (pending.action_key.clone(), EFFECT_PRESSURE_DROP.to_string());
                let edge = self
                    .edges
                    .entry(drop_key)
                    .or_insert_with(|| CausalEdge::new(&pending.action_key, EFFECT_PRESSURE_DROP));
                // Drift-adjust both confidence and magnitude over the slow
                // horizon; natural reclaim is not Apollo causal evidence.
                edge.update_slow(was_effective, net_delta.max(0.0));

                // Phase 4.2 — slow-horizon edges inherit blame too. The
                // 15-cycle (~7.5s) drop is just as confounded as the fast
                // drop when the external event preceded the action. Avoid
                // double-counting if the fast horizon already tagged.
                if was_effective {
                    if let Some(kind) = pending.external_blame {
                        if edge.external_blame.is_none() {
                            edge.external_blame = Some(kind);
                            blame_to_note.push(kind);
                        }
                    }
                }
            } else {
                j += 1;
            }
        }

        // Phase 4.2 — bookkeeping after edge borrows are dropped.
        for kind in blame_to_note {
            self.note_external_taint(kind);
            match kind {
                ExternalEventKind::ThermalThrottle => {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_causal_external_thermal_blame();
                }
                ExternalEventKind::DiskIOSpike => {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_causal_external_disk_blame();
                }
                ExternalEventKind::NetworkLatencySpike => {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_causal_external_net_blame();
                }
            }
        }

        self.compact_edges_if_needed();
    }

    /// Shared cap for raw evaluations and direct Gold admissions. Persist-time
    /// pruning still performs the principled GC; this bounds hot-path scans
    /// between maintenance passes. Mature curated evidence receives retention
    /// credit even when it proves an action ineffective, because that negative
    /// result is useful to the world model's do-nothing veto.
    fn compact_edges_if_needed(&mut self) {
        if self.edges.len() > HOT_PATH_EDGE_CAP {
            // Score = impact_score (higher = more useful). Evict lowest.
            // Multiply by 1000 + cast to i32 for stable Ord.
            if let Some(weakest) = self
                .edges
                .iter()
                .min_by_key(|(_, e)| {
                    (e.impact_score().max(e.curated_impact_score()) * 1000.0) as i32
                })
                .map(|(k, _)| k.clone())
            {
                self.edges.remove(&weakest);
                self.evictions_total += 1;
            }
        }
    }

    /// Get a specific causal edge if it exists.
    pub fn get_edge(&self, cause: &str, effect: &str) -> Option<&CausalEdge> {
        let key = (cause.to_string(), effect.to_string());
        self.edges.get(&key)
    }

    fn curated_key_failed(&self, action_key: &str) -> bool {
        self.get_edge(action_key, EFFECT_PRESSURE_DROP)
            .is_some_and(|edge| edge.curated_host_treatment_failed())
    }

    /// Get the causal effectiveness of an action (confidence in causing pressure_drop).
    /// Returns None if not enough evidence.
    pub fn effectiveness(&self, action_key: &str) -> Option<f32> {
        let key = (action_key.to_string(), EFFECT_PRESSURE_DROP.to_string());
        self.edges.get(&key).and_then(|e| {
            if e.evidence_count >= 3 {
                Some(e.confidence)
            } else {
                None
            }
        })
    }

    /// Raw pressure-drop edges regardless of maturity. This accessor preserves
    /// observational graph consumers; world-model consumers must use
    /// [`Self::curated_prediction_evidence`] instead.
    pub fn pressure_drop_edges(&self) -> impl Iterator<Item = &CausalEdge> {
        self.edges
            .values()
            .filter(|e| e.effect == EFFECT_PRESSURE_DROP)
    }

    /// Gold-only action predictions projected for the active workload.
    /// Raw fast/slow causal observations are intentionally invisible here.
    pub fn curated_prediction_evidence<'a>(
        &'a self,
        workload: &'a str,
    ) -> impl Iterator<Item = (&'a str, CuratedPredictionEvidence)> + 'a {
        self.edges.values().filter_map(move |edge| {
            if edge.effect != EFFECT_PRESSURE_DROP || !edge.has_curated_evidence() {
                return None;
            }
            Some((
                edge.cause.as_str(),
                CuratedPredictionEvidence {
                    aggregate: edge.curated.aggregate,
                    contextual: edge.curated.contextual(workload),
                },
            ))
        })
    }

    pub fn curated_action_count(&self) -> usize {
        self.edges
            .values()
            .filter(|edge| edge.effect == EFFECT_PRESSURE_DROP && edge.has_curated_evidence())
            .count()
    }

    pub fn curated_gold_evidence_total(&self) -> u64 {
        self.edges
            .values()
            .filter(|edge| edge.effect == EFFECT_PRESSURE_DROP)
            .map(|edge| edge.curated.aggregate.observations as u64)
            .sum()
    }

    pub fn solid_edges(&self) -> Vec<&CausalEdge> {
        self.edges
            .values()
            .filter(|edge| edge.is_solid() && !edge.curated_host_treatment_failed())
            .collect()
    }

    /// Solid edges sorted by impact_score (confidence × avg_delta), highest first.
    /// Use this when prioritizing which actions to try — prefers actions that
    /// both reliably work AND produce large pressure reductions.
    pub fn solid_edges_by_impact(&self) -> Vec<&CausalEdge> {
        let mut edges: Vec<&CausalEdge> = self
            .edges
            .values()
            .filter(|edge| edge.is_solid() && !edge.curated_host_treatment_failed())
            .collect();
        edges.sort_by(|a, b| {
            b.impact_score()
                .partial_cmp(&a.impact_score())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        edges
    }

    /// Get all weak edges (low confidence despite evidence).
    pub fn weak_edges(&self) -> Vec<&CausalEdge> {
        self.edges.values().filter(|e| e.is_weak()).collect()
    }

    /// Number of edges in the graph.
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Number of solid causal links discovered.
    pub fn solid_count(&self) -> usize {
        self.edges.values().filter(|e| e.is_solid()).count()
    }

    /// Number of unique causes (nodes) in the graph.
    pub fn nodes_count(&self) -> usize {
        let mut unique_causes = std::collections::HashSet::new();
        for (cause, _) in self.edges.keys() {
            unique_causes.insert(cause.as_str());
        }
        unique_causes.len()
    }

    /// Total number of evictions due to capacity limits.
    pub fn evictions_total(&self) -> u64 {
        self.evictions_total
    }

    /// Age of the oldest pending action in cycles.
    pub fn oldest_pending_action_age_cycles(&self, current_cycle: u64) -> u64 {
        let oldest_fast = self
            .pending
            .iter()
            .map(|p| p.cycle)
            .min()
            .unwrap_or(current_cycle);
        let oldest_slow = self
            .pending_slow
            .iter()
            .map(|p| p.cycle)
            .min()
            .unwrap_or(current_cycle);

        let oldest = std::cmp::min(oldest_fast, oldest_slow);
        current_cycle.saturating_sub(oldest)
    }

    /// Count edges whose cause matches known ephemeral process patterns.
    /// This is an **observation-only** metric for Fase 2 planning.
    /// Does NOT filter or block anything — just reports how much of the
    /// graph's capacity is occupied by likely short-lived XPC/Helper processes.
    pub fn ephemeral_edge_count(&self) -> usize {
        self.edges
            .keys()
            .filter(|(cause, _)| {
                // Extract process name from "throttle:name" or "freeze:name".
                let name = cause
                    .strip_prefix("throttle:")
                    .or_else(|| cause.strip_prefix("freeze:"))
                    .unwrap_or(cause);
                Self::is_ephemeral_name(name)
            })
            .count()
    }

    /// Heuristic: does this process name look like a short-lived XPC or helper?
    /// Conservative: only matches patterns with very high confidence of being
    /// ephemeral. Does NOT match all com.apple.* (many are long-lived daemons).
    fn is_ephemeral_name(name: &str) -> bool {
        name == "xpcproxy"
            || name.contains("XPCService")
            || name.starts_with("com.apple.WebKit.WebContent")
            || name.starts_with("com.apple.WebKit.Networking")
            || name.starts_with("com.apple.WebKit.GPU")
            || name.contains("(Utility)")
            || name.contains("(Renderer)")
            || (name.contains("Helper") && name.contains("("))
    }

    /// Build a map of action_key → causal_confidence for use in decide_actions.
    /// Only includes actions with ≥5 evidence observations.
    /// [Granger 1969] Blends fast and slow horizons: takes the max of both,
    /// so delayed-effect processes aren't penalized by the fast window.
    pub fn confidence_map(&self) -> HashMap<String, f32> {
        let mut map = HashMap::new();
        for ((action_key, effect), edge) in &self.edges {
            if effect == EFFECT_PRESSURE_DROP && edge.evidence_count >= 5 {
                if edge.curated_host_treatment_failed() {
                    // Below the 0.20 causal skip. The raw solidity is not a prior.
                    map.insert(action_key.clone(), 0.15);
                    continue;
                }
                // Blend: use the better of fast and slow confidence.
                // A process that only shows effect at 7.5s still gets credit.
                let blended = edge.confidence.max(edge.slow_confidence);
                map.insert(action_key.clone(), blended);
            }
        }
        map
    }

    /// Build an impact-ranked map: action_key → impact_score for prioritization.
    /// Higher = more effective AND larger pressure drops.
    pub fn impact_map(&self) -> HashMap<String, f32> {
        let mut map = HashMap::new();
        for ((action_key, effect), edge) in &self.edges {
            if effect == EFFECT_PRESSURE_DROP && edge.evidence_count >= 5 {
                if edge.curated_host_treatment_failed() {
                    map.insert(action_key.clone(), 0.0);
                    continue;
                }
                map.insert(action_key.clone(), edge.impact_score());
            }
        }
        map
    }

    /// Get mechanism attribution for an action.
    /// Returns (primary_mechanism, rss_delta, cpu_delta, swap_delta) or None.
    pub fn mechanism(&self, action_key: &str) -> Option<(&str, f32, f32, f32)> {
        let key = (action_key.to_string(), EFFECT_PRESSURE_DROP.to_string());
        self.edges.get(&key).and_then(|e| {
            if e.mechanism.observations >= 3 {
                Some((
                    e.mechanism.primary(),
                    e.mechanism.rss_delta_mb,
                    e.mechanism.cpu_delta_pct,
                    e.mechanism.swap_delta_mb,
                ))
            } else {
                None
            }
        })
    }

    /// Returns `true` when causal evidence indicates that QoS tier demotion
    /// (set_tier → Background) is preferable to SIGSTOP for the given process.
    ///
    /// The heuristic: if the primary causal mechanism for this process is CPU
    /// reduction (not RSS release or swap avoidance), then a CPU scheduler hint
    /// achieves the pressure benefit while letting the process stay responsive
    /// to events — SIGSTOP would be unnecessarily invasive.
    ///
    /// Returns `false` when:
    /// - Fewer than 3 causal observations exist (conservative default: use SIGSTOP)
    /// - Primary mechanism is "rss" or "swap" (memory pages must actually stop being
    ///   touched — QoS tier alone won't achieve this)
    /// - Mechanism is "unknown" (insufficient data)
    ///
    /// [Pearl 2009 Ch.3] — mediation analysis: identify the causal pathway
    /// [Nygard 2018] — bulkhead: least-invasive intervention first
    pub fn prefer_qos_over_sigstop(&self, process_name: &str) -> bool {
        let action_key = format!("throttle:{process_name}");
        match self.mechanism(&action_key) {
            Some(("cpu", _, cpu_pct, _)) => {
                // Only prefer QoS if CPU reduction is the dominant effect
                // (not marginal: require at least 5% CPU delta on average).
                cpu_pct.abs() >= 5.0
            }
            _ => false, // no data or non-CPU mechanism → default SIGSTOP
        }
    }

    /// Returns all process names for which `prefer_qos_over_sigstop()` is true.
    /// Used by the execution pipeline to bulk-upgrade FreezeProcess → ThrottleProcess
    /// when causal evidence identifies CPU reduction as the primary mechanism.
    /// [Pearl 2009 §3] — identify causal pathway before choosing intervention
    pub fn qos_preferred_names(&self) -> std::collections::HashSet<String> {
        self.edges
            .keys()
            .filter_map(|(action_key, _)| {
                action_key.strip_prefix("throttle:").and_then(|name| {
                    if self.prefer_qos_over_sigstop(name) {
                        Some(name.to_string())
                    } else {
                        None
                    }
                })
            })
            .collect()
    }

    /// Count of edges with slow-horizon data (slow_confidence != 0.5 prior).
    pub fn slow_horizon_count(&self) -> usize {
        self.edges
            .values()
            .filter(|e| (e.slow_confidence - 0.5).abs() > 0.01)
            .count()
    }

    /// Snapshot edges for persistence. Raw edges need at least three samples;
    /// one Gold outcome is already valuable and must survive restart.
    pub fn to_persisted(&self) -> Vec<((String, String), CausalEdge)> {
        self.edges
            .iter()
            .filter(|(_, e)| e.evidence_count >= 3 || e.has_curated_evidence())
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect()
    }

    /// Restore edges from persisted snapshot. Merges with any existing edges.
    pub fn restore(&mut self, persisted: Vec<((String, String), CausalEdge)>) {
        let had_edges = !persisted.is_empty();
        for (key, edge) in persisted {
            // Raw and curated streams can advance independently. Preserve the
            // fresher stream from each side instead of replacing one whole edge
            // and accidentally discarding newer evidence from the other.
            let entry = self.edges.entry(key).or_insert_with(|| edge.clone());
            let existing_curated = entry.curated.clone();
            if entry.evidence_count < edge.evidence_count {
                *entry = edge;
                if existing_curated.aggregate.observations > entry.curated.aggregate.observations {
                    entry.curated = existing_curated;
                }
            } else if entry.curated.aggregate.observations < edge.curated.aggregate.observations {
                entry.curated = edge.curated;
            }
        }
        if had_edges {
            self.curated_revision = self.curated_revision.wrapping_add(1);
        }
    }

    /// Count of edges with mechanism attribution data.
    pub fn mechanism_count(&self) -> usize {
        self.edges
            .values()
            .filter(|e| e.mechanism.observations >= 3)
            .count()
    }

    /// Pearl-mediation breakdown: count causal edges by the dominant resource
    /// channel they attribute to.  Returns `(rss, cpu, swap, unknown)` where
    /// `unknown` covers edges that don't yet have ≥3 observations.
    ///
    /// Consumed as an observability surface in runtime metrics so an operator
    /// can tell at a glance *why* the daemon is choosing SIGSTOP vs throttle
    /// vs E-core demotion — RSS-dominant edges justify SIGSTOP, CPU-dominant
    /// edges justify QoS-background, swap-dominant edges justify page_reclaim.
    /// [Pearl 2009 §3] mediation analysis — intervention follows mechanism
    pub fn mechanism_breakdown(&self) -> (usize, usize, usize, usize) {
        let mut rss = 0usize;
        let mut cpu = 0usize;
        let mut swap = 0usize;
        let mut unknown = 0usize;
        for edge in self.edges.values() {
            if edge.mechanism.observations < 3 {
                unknown += 1;
                continue;
            }
            match edge.mechanism.primary() {
                "rss" => rss += 1,
                "cpu" => cpu += 1,
                "swap" => swap += 1,
                _ => unknown += 1,
            }
        }
        (rss, cpu, swap, unknown)
    }

    /// Co-occurrence cluster boosting: if process B co-occurs with solid process A
    /// (confidence > 0.70) ≥ 5 times, and B's own confidence is below skip threshold,
    /// boost B's confidence to the cluster average. [Pearl 2009] Ch.2: confounding —
    /// processes that always appear together share causal structure.
    pub fn apply_cluster_boost(
        &self,
        map: &mut HashMap<String, f32>,
        co_occurrence: &[(String, String, u32)],
    ) {
        // Build a set of solid action keys for fast lookup.
        let solid_keys: std::collections::HashSet<&str> = map
            .iter()
            .filter(|(_, &conf)| conf > 0.70)
            .map(|(k, _)| k.as_str())
            .collect();

        let mut boosts: Vec<(String, f32)> = Vec::new();

        for (a, b, count) in co_occurrence {
            if *count < 5 {
                continue;
            }
            let key_a = format!("throttle:{a}");
            let key_b = format!("throttle:{b}");

            let a_is_solid = solid_keys.contains(key_a.as_str());
            let b_is_solid = solid_keys.contains(key_b.as_str());

            // If A is solid and B is cold/weak, boost B. A gold refusal is not cold.
            if a_is_solid && !self.curated_key_failed(&key_b) {
                let b_conf = map.get(&key_b).copied().unwrap_or(0.5);
                if b_conf < 0.30 {
                    let a_conf = map[&key_a];
                    let boost = ((a_conf + b_conf) / 2.0).min(0.50);
                    boosts.push((key_b.clone(), boost));
                }
            }
            // Symmetric: if B is solid and A is cold/weak, boost A.
            if b_is_solid && !self.curated_key_failed(&key_a) {
                let a_conf = map.get(&key_a).copied().unwrap_or(0.5);
                if a_conf < 0.30 {
                    let b_conf = map.get(&key_b).copied().unwrap_or(0.5);
                    let boost = ((b_conf + a_conf) / 2.0).min(0.50);
                    boosts.push((key_a.clone(), boost));
                }
            }
        }

        for (key, boosted_conf) in boosts {
            let entry = map.entry(key).or_insert(0.5);
            if *entry < boosted_conf {
                *entry = boosted_conf;
            }
        }
    }

    /// Cluster boost is allowed to rescue a cold 0.15. It is not allowed to
    /// readmit a throttle whose recent sample regressed the host. Call this
    /// after `apply_cluster_boost`.
    pub fn cap_regressed_throttle_priors(
        map: &mut HashMap<String, f32>,
        experience: &crate::engine::outcome_tracker::ExperienceMemory,
        pressure: f64,
    ) {
        let mut names: Vec<String> = Vec::new();
        for record in experience.records() {
            if names.iter().any(|name| name == &record.process_name) {
                continue;
            }
            names.push(record.process_name.clone());
        }
        for name in names {
            if experience.throttle_sample_regresses_host(&name, pressure) {
                map.insert(format!("throttle:{name}"), 0.15);
            }
        }
    }

    /// NARS × Causal fusion: discount causal confidence by NARS belief stability.
    /// When concept drift is detected for a process (NARS confidence < 0.30 or
    /// frequency changed > 20pp), the learned causal relationship may no longer hold.
    /// Discount the causal confidence proportionally.
    /// [Pei Wang 2013] NARS §3.3.3 — stale beliefs should reduce decision weight.
    pub fn apply_nars_discount(
        map: &mut HashMap<String, f32>,
        drift_detector: &crate::engine::nars_belief::DriftDetector,
    ) {
        for (key, conf) in map.iter_mut() {
            // Extract process name from "throttle:ProcessName".
            let process_name = key.strip_prefix("throttle:").unwrap_or(key);
            if let Some(tv) = drift_detector.belief(process_name) {
                // Low NARS confidence = belief has been revised many times recently
                // (unstable). Discount causal confidence proportionally.
                // NARS conf 0.50+ → no discount. NARS conf < 0.30 → 40% discount.
                if tv.confidence < 0.50 {
                    let discount = 0.6 + 0.8 * tv.confidence; // 0.6..1.0
                    *conf *= discount;
                }
            }
        }
    }

    /// Experience-informed confidence: for processes with insufficient causal data
    /// (< 5 observations), fall back to experience memory as a Bayesian prior.
    /// [Kahneman & Tversky 1973] Availability heuristic: similar past episodes
    /// inform current prediction. [Pearl 2009] §3.6 priors from observational data.
    ///
    /// Returns a blended confidence map where cold processes get priors from
    /// experience memory, and warm processes use their causal graph confidence.
    pub fn confidence_map_with_experience(
        &self,
        experience: &crate::engine::outcome_tracker::ExperienceMemory,
        current_pressure: f64,
    ) -> HashMap<String, f32> {
        let mut map = self.confidence_map();

        // For each process in experience that isn't in the causal map yet,
        // compute a prior from similar episodes.
        let mut seen: std::collections::HashSet<String> = map.keys().cloned().collect();

        for record in experience.records() {
            let key = format!("throttle:{}", record.process_name);
            if seen.contains(&key) {
                continue;
            }
            seen.insert(key.clone());

            // A sample that dropped pressure by hurting fluidity or stalls is
            // not a warm start. The existing causal-skip fires below 0.20.
            if experience.throttle_sample_regresses_host(&record.process_name, current_pressure) {
                map.insert(key, 0.15);
                continue;
            }
            // Query experience for this process at current pressure. Clean
            // episodes only: a mixed sample must not inherit the harmful drop.
            if let Some((avg_drop, confidence)) =
                experience.query_similar_host_safe(&record.process_name, current_pressure)
            {
                // Convert experience effectiveness to causal prior.
                // avg_drop > 0.02 and confidence > 0.15 → warm prior.
                // Scale: a 0.05 average drop at 0.5 confidence → 0.65 prior.
                if confidence >= 0.15 {
                    let prior = if avg_drop >= 0.02 {
                        // Effective in similar conditions: prior 0.5 + scaled by drop magnitude.
                        (0.5 + (avg_drop * 3.0).min(0.4) as f32).min(0.85)
                    } else {
                        // Ineffective: low prior.
                        0.25
                    };
                    map.insert(key, prior);
                }
            }
        }

        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::data_medallion::{
        CuratedLabel, DataMedallion, MedallionObservation, MedallionTier,
    };
    use crate::engine::telemetry_medallion::{ActuatorObjective, HardwareRegime, WorldStateDelta};

    #[test]
    fn test_new_edge_uninformed() {
        let e = CausalEdge::new("throttle:Safari", "pressure_drop");
        assert_eq!(e.confidence, 0.5);
        assert_eq!(e.evidence_count, 0);
        assert!(!e.is_solid());
    }

    #[test]
    fn curated_stream_accepts_only_gold_and_tracks_workload() {
        let mut graph = CausalGraph::new();
        assert!(!graph.observe_curated_outcome(
            "freeze:Editor",
            "build",
            0.08,
            1,
            CuratedLabel::pipeline_disabled(),
        ));
        assert_eq!(graph.curated_action_count(), 0);

        let mut medallion = DataMedallion::new();
        let silver = medallion.curate(MedallionObservation {
            process_name: "pid:42",
            workload: "build",
            pre_pressure: 0.80,
            post_pressure: 0.72,
            cycle: 2,
            action_code: 1,
        });
        assert_eq!(silver.tier, MedallionTier::Silver);
        assert!(!graph.observe_curated_outcome("freeze:Editor", "build", 0.08, 2, silver,));

        let gold = medallion.curate(MedallionObservation {
            process_name: "Editor",
            workload: "build",
            pre_pressure: 0.80,
            post_pressure: 0.72,
            cycle: 3,
            action_code: 1,
        });
        assert!(gold.is_gold());
        assert!(graph.observe_curated_outcome("freeze:Editor", "build", 0.08, 3, gold,));

        let (_, evidence) = graph
            .curated_prediction_evidence("build")
            .next()
            .expect("Gold evidence must be visible to the world model");
        assert_eq!(evidence.aggregate.observations, 1);
        assert_eq!(evidence.aggregate.effective_observations, 1);
        assert_eq!(evidence.aggregate.avg_pressure_drop, 0.08);
        assert_eq!(evidence.contextual.unwrap().observations, 1);
        assert_eq!(graph.curated_action_count(), 1);
        assert_eq!(graph.curated_gold_evidence_total(), 1);
    }

    #[test]
    fn universal_gold_bridge_preserves_action_identity_without_legacy_duplicates() {
        let mut graph = CausalGraph::new();
        let evidence = ResolvedActuatorEvidence {
            id: 7,
            decision_id: None,
            family: ActuatorFamily::Boost,
            objective: ActuatorObjective::Responsiveness,
            action_key: "boost:Editor".to_string(),
            target: "Editor".to_string(),
            workload: "build".to_string(),
            issued_cycle: 10,
            resolved_cycle: 14,
            resolved_timestamp_unix: 1_800_000_000,
            hardware_regime: HardwareRegime::default(),
            installation_id: InstallationId(7),
            horizon_cycles: 4,
            tier: EvidenceTier::Gold,
            provenance: crate::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal,
            quality: 0.96,
            raw_utility_delta: 0.08,
            counterfactual_delta: 0.01,
            net_utility_delta: 0.07,
            attribution: Default::default(),
            calibration_provenance: Default::default(),
            world_model_bellman_target: None,

            world_model_state_prediction_error: None,
            learning_details: None,
            utility: Default::default(),
            perceptual_latency_improvement: 0.0,
            net_state_delta: WorldStateDelta {
                pressure: -0.05,
                fluidity: 0.04,
                ..WorldStateDelta::default()
            },
            context_before: Default::default(),
            effective: true,
            confounder_count: 0,
            target_present_after: Some(true),
            gold_distill: None,
        };

        assert!(graph.observe_actuator_outcome(&evidence, InstallationId(7)));
        let (_, prediction) = graph
            .curated_prediction_evidence("build")
            .next()
            .expect("bridged prediction");
        assert!((prediction.aggregate.avg_pressure_drop - 0.05).abs() < f32::EPSILON);

        let mut foreign = evidence.clone();
        foreign.installation_id = InstallationId(8);
        assert!(!graph.observe_actuator_outcome(&foreign, InstallationId(7)));

        let mut legacy = evidence;
        legacy.family = ActuatorFamily::Throttle;
        legacy.action_key = "throttle:Editor".to_string();
        assert!(!graph.observe_actuator_outcome(&legacy, InstallationId(7)));
        assert_eq!(graph.curated_gold_evidence_total(), 1);
    }

    #[test]
    fn actuator_gold_pressure_drop_does_not_train_when_the_host_regresses() {
        let mut graph = CausalGraph::new();
        let mut evidence = ResolvedActuatorEvidence {
            id: 11,
            decision_id: None,
            family: ActuatorFamily::Boost,
            objective: ActuatorObjective::Responsiveness,
            action_key: "boost:Mail".to_string(),
            target: "Mail".to_string(),
            workload: "build".to_string(),
            issued_cycle: 10,
            resolved_cycle: 14,
            resolved_timestamp_unix: 1_800_000_000,
            hardware_regime: HardwareRegime::default(),
            installation_id: InstallationId(7),
            horizon_cycles: 4,
            tier: EvidenceTier::Gold,
            provenance: crate::engine::telemetry_medallion::EvidenceProvenance::ObservedLocal,
            quality: 0.96,
            raw_utility_delta: 0.08,
            counterfactual_delta: 0.01,
            net_utility_delta: 0.07,
            attribution: Default::default(),
            calibration_provenance: Default::default(),
            world_model_bellman_target: None,

            world_model_state_prediction_error: None,
            learning_details: None,
            utility: Default::default(),
            perceptual_latency_improvement: 0.0,
            net_state_delta: WorldStateDelta {
                pressure: -0.05,
                fluidity: 0.04,
                ..WorldStateDelta::default()
            },
            context_before: Default::default(),
            effective: true,
            confounder_count: 0,
            target_present_after: Some(true),
            gold_distill: None,
        };
        evidence.utility.apollo_utility = -0.25;

        assert!(graph.observe_actuator_outcome(&evidence, InstallationId(7)));
        let (_, prediction) = graph
            .curated_prediction_evidence("build")
            .next()
            .expect("harmful gold stays visible");
        assert_eq!(prediction.aggregate.observations, 1);
        assert_eq!(prediction.aggregate.effective_observations, 0);
        assert_eq!(prediction.aggregate.avg_pressure_drop, 0.0);

        let mut fluidity = CausalGraph::new();
        evidence.utility.apollo_utility = 0.0;
        evidence.net_state_delta.fluidity = -0.40;
        assert!(fluidity.observe_actuator_outcome(&evidence, InstallationId(7)));
        let (_, prediction) = fluidity
            .curated_prediction_evidence("build")
            .next()
            .expect("fluidity regression stays visible");
        assert_eq!(prediction.aggregate.effective_observations, 0);
        assert_eq!(prediction.aggregate.avg_pressure_drop, 0.0);
    }

    #[test]
    fn curated_only_edge_survives_persistence_and_legacy_json_defaults_clean() {
        let mut graph = CausalGraph::new();
        assert!(graph.observe_curated_outcome(
            "throttle:Compiler",
            "build",
            0.04,
            9,
            CuratedLabel::trusted_legacy(),
        ));

        let persisted = graph.to_persisted();
        assert_eq!(persisted.len(), 1, "one Gold sample must survive restart");
        let mut restored = CausalGraph::new();
        restored.restore(persisted);
        assert_eq!(restored.curated_gold_evidence_total(), 1);

        let edge = CausalEdge::new("throttle:Legacy", EFFECT_PRESSURE_DROP);
        let mut legacy = serde_json::to_value(edge).unwrap();
        legacy.as_object_mut().unwrap().remove("curated");
        let restored_legacy: CausalEdge = serde_json::from_value(legacy).unwrap();
        assert!(!restored_legacy.has_curated_evidence());
    }

    #[test]
    fn restore_merges_raw_and_curated_freshness_without_losing_either() {
        let mut raw_newer = CausalEdge::new("throttle:Compiler", EFFECT_PRESSURE_DROP);
        raw_newer.evidence_count = 20;
        raw_newer.confidence = 0.80;
        let key = (
            "throttle:Compiler".to_string(),
            EFFECT_PRESSURE_DROP.to_string(),
        );
        let mut graph = CausalGraph::new();
        graph.restore(vec![(key.clone(), raw_newer)]);

        let mut curated_newer = CausalGraph::new();
        for cycle in 0..10 {
            assert!(curated_newer.observe_curated_outcome(
                "throttle:Compiler",
                "build",
                0.04,
                cycle,
                CuratedLabel::trusted_legacy(),
            ));
        }
        graph.restore(curated_newer.to_persisted());
        let merged = graph
            .get_edge("throttle:Compiler", EFFECT_PRESSURE_DROP)
            .unwrap();
        assert_eq!(merged.evidence_count, 20);
        assert_eq!(graph.curated_gold_evidence_total(), 10);

        let mut even_newer_raw = CausalEdge::new("throttle:Compiler", EFFECT_PRESSURE_DROP);
        even_newer_raw.evidence_count = 30;
        even_newer_raw.confidence = 0.90;
        graph.restore(vec![(key, even_newer_raw)]);
        let merged = graph
            .get_edge("throttle:Compiler", EFFECT_PRESSURE_DROP)
            .unwrap();
        assert_eq!(merged.evidence_count, 30);
        assert_eq!(graph.curated_gold_evidence_total(), 10);
    }

    #[test]
    fn curated_admission_enforces_cap_and_retains_mature_negative_evidence() {
        let mut graph = CausalGraph::new();
        let gold = CuratedLabel::trusted_legacy();
        for cycle in 0..10 {
            assert!(graph.observe_curated_outcome(
                "throttle:KnownFutile",
                "build",
                0.0,
                cycle,
                gold,
            ));
        }
        for action in 0..HOT_PATH_EDGE_CAP {
            assert!(graph.observe_curated_outcome(
                &format!("throttle:Noisy-{action}"),
                "build",
                0.04,
                (action + 10) as u64,
                gold,
            ));
        }

        assert_eq!(graph.edge_count(), HOT_PATH_EDGE_CAP);
        assert_eq!(graph.evictions_total(), 1);
        assert!(
            graph
                .get_edge("throttle:KnownFutile", EFFECT_PRESSURE_DROP)
                .is_some(),
            "mature negative evidence is useful for a do-nothing veto"
        );
    }

    #[test]
    fn test_edge_becomes_solid() {
        let mut e = CausalEdge::new("throttle:Dropbox", "pressure_drop");
        for _ in 0..20 {
            e.update(true);
        }
        assert!(e.confidence > 0.7);
        assert!(e.is_solid());
    }

    #[test]
    fn test_edge_becomes_weak() {
        let mut e = CausalEdge::new("throttle:contactsd", "pressure_drop");
        for _ in 0..20 {
            e.update(false);
        }
        assert!(e.confidence < 0.25);
        assert!(e.is_weak());
    }

    #[test]
    fn test_record_and_evaluate_effective() {
        let mut g = CausalGraph::new();
        g.record_action("throttle:Safari", 0.75, 10);
        // 3 cycles later, pressure dropped.
        g.evaluate(0.70, 13);
        let eff = g.effectiveness("throttle:Safari");
        assert!(eff.is_none()); // only 1 observation, need ≥3
                                // Add more observations.
        g.record_action("throttle:Safari", 0.75, 14);
        g.evaluate(0.70, 17);
        g.record_action("throttle:Safari", 0.75, 18);
        g.evaluate(0.70, 21);
        let eff = g.effectiveness("throttle:Safari").unwrap();
        assert!(eff > 0.5, "should be effective: {eff}");
    }

    #[test]
    fn test_record_and_evaluate_ineffective() {
        let mut g = CausalGraph::new();
        for cycle in 0..10 {
            g.record_action("throttle:contactsd", 0.75, cycle * 4);
            g.evaluate(0.74, cycle * 4 + 3); // pressure barely changed
        }
        let eff = g.effectiveness("throttle:contactsd").unwrap();
        assert!(eff < 0.4, "should be ineffective: {eff}");
    }

    #[test]
    fn a_gold_failed_treatment_is_not_a_warm_causal_prior() {
        let mut graph = CausalGraph::new();
        for cycle in [0_u64, 4, 8, 12, 16] {
            graph.record_action("throttle:Editor", 0.80, cycle);
            graph.evaluate(0.50, cycle + 3);
            graph.record_action("throttle:Mail", 0.80, cycle);
            graph.evaluate(0.50, cycle + 3);
        }
        assert!(graph.observe_curated_outcome(
            "throttle:Editor",
            "any",
            0.0,
            40,
            CuratedLabel::trusted_legacy(),
        ));
        let confidence = graph.confidence_map();
        assert_eq!(confidence["throttle:Editor"], 0.15);
        assert!(confidence["throttle:Mail"] > 0.70);
        assert_eq!(graph.impact_map()["throttle:Editor"], 0.0);
        assert!(!graph
            .solid_edges()
            .iter()
            .any(|edge| edge.cause == "throttle:Editor"));

        let mut boosted = confidence;
        graph.apply_cluster_boost(
            &mut boosted,
            &[("Mail".to_string(), "Editor".to_string(), 5)],
        );
        assert_eq!(boosted["throttle:Editor"], 0.15);
    }

    #[test]
    fn test_confidence_map() {
        let mut g = CausalGraph::new();
        for cycle in 0..10 {
            g.record_action("throttle:Safari", 0.80, cycle * 4);
            g.evaluate(0.70, cycle * 4 + 3);
        }
        let map = g.confidence_map();
        assert!(map.contains_key("throttle:Safari"));
        assert!(*map.get("throttle:Safari").unwrap() > 0.5);
    }

    #[test]
    fn test_pending_cap() {
        let mut g = CausalGraph::new();
        for i in 0..250 {
            g.record_action(&format!("action:{i}"), 0.7, i);
        }
        assert!(g.pending.len() <= 200);
    }

    // ── Multi-horizon tests ──────────────────────────────────────────────

    #[test]
    fn slow_horizon_captures_delayed_effect() {
        let mut g = CausalGraph::new();
        // Record action at cycle 10 with pressure 0.80.
        g.record_action("throttle:Safari", 0.80, 10);
        // Fast eval at cycle 13: pressure unchanged → fast says ineffective.
        g.evaluate(0.79, 13);
        let edge = g.get_edge("throttle:Safari", EFFECT_PRESSURE_DROP);
        // Fast confidence should be close to uninformed (slightly below 0.5).
        assert!(edge.is_some());

        // Slow eval at cycle 25 (15 cycles later): pressure dropped significantly.
        g.evaluate(0.65, 25);
        let edge = g.get_edge("throttle:Safari", EFFECT_PRESSURE_DROP).unwrap();
        // Slow confidence should reflect the delayed drop.
        assert!(
            edge.slow_confidence > 0.5,
            "slow should see effect: {}",
            edge.slow_confidence
        );
        assert!(edge.slow_avg_delta > 0.0, "slow delta should be positive");
    }

    #[test]
    fn slow_horizon_blends_into_confidence_map() {
        let mut g = CausalGraph::new();
        // Build a process with weak fast but strong slow signal.
        for cycle in 0..10u64 {
            g.record_action("throttle:compactd", 0.80, cycle * 20);
            // Fast eval: no change.
            g.evaluate(0.79, cycle * 20 + 3);
            // Slow eval: big drop.
            g.evaluate(0.60, cycle * 20 + 15);
        }
        let map = g.confidence_map();
        // confidence_map uses max(fast, slow), so slow signal should show.
        if let Some(&conf) = map.get("throttle:compactd") {
            assert!(conf > 0.5, "blended confidence should be > 0.5: {conf}");
        }
    }

    // ── Mechanism attribution tests ─────────────────────────────────────

    #[test]
    fn mechanism_attribution_tracks_resource_deltas() {
        let mut m = MechanismAttribution::default();
        assert_eq!(m.primary(), "unknown"); // not enough observations
        m.observe(100.0, 5.0, 0.0); // RSS dominant
        m.observe(120.0, 3.0, 0.0);
        m.observe(90.0, 4.0, 0.0);
        assert_eq!(m.primary(), "rss");
        // EMA with α=0.15 from 0: after 3 obs of ~100 → ~35 (not fully converged).
        assert!(
            m.rss_delta_mb > 10.0,
            "RSS EMA should be positive: {}",
            m.rss_delta_mb
        );
    }

    #[test]
    fn mechanism_cpu_dominant() {
        let mut m = MechanismAttribution::default();
        m.observe(5.0, 80.0, 0.0); // CPU dominant
        m.observe(3.0, 90.0, 0.0);
        m.observe(4.0, 85.0, 0.0);
        assert_eq!(m.primary(), "cpu");
    }

    #[test]
    fn mechanism_swap_dominant() {
        let mut m = MechanismAttribution::default();
        m.observe(0.0, 0.0, 500.0); // swap dominant
        m.observe(0.0, 0.0, 600.0);
        m.observe(0.0, 0.0, 400.0);
        assert_eq!(m.primary(), "swap");
    }

    #[test]
    fn evaluate_with_resources_populates_mechanism() {
        let mut g = CausalGraph::new();
        let res_before = ResourceSnapshot {
            rss_mb: 500.0,
            cpu_pct: 30.0,
            swap_mb: 1000.0,
        };
        for cycle in 0..5u64 {
            g.record_action_with_resources("throttle:Chrome", 0.80, cycle * 4, res_before.clone());
            let res_after = ResourceSnapshot {
                rss_mb: 350.0,
                cpu_pct: 10.0,
                swap_mb: 900.0,
            };
            g.evaluate_with_resources(0.70, cycle * 4 + 3, &res_after, 0.0, 0.0);
        }
        let mech = g.mechanism("throttle:Chrome");
        assert!(
            mech.is_some(),
            "should have mechanism data after 5 effective evals"
        );
        let (primary, rss, cpu, swap) = mech.unwrap();
        assert!(rss > 0.0, "RSS delta should be positive");
        assert!(cpu > 0.0, "CPU delta should be positive");
        assert!(swap > 0.0, "swap delta should be positive");
        assert_eq!(primary, "rss"); // 150MB RSS > 20% CPU > 100MB swap
    }

    // ── Impact score tests ──────────────────────────────────────────────

    #[test]
    fn impact_score_uses_max_of_fast_and_slow() {
        let mut e = CausalEdge::new("test", "pressure_drop");
        // Fast: low
        e.confidence = 0.30;
        e.avg_delta = 0.01;
        // Slow: high
        e.slow_confidence = 0.80;
        e.slow_avg_delta = 0.10;
        // Impact should use slow (0.08) > fast (0.003).
        assert!(
            e.impact_score() > 0.05,
            "should use slow: {}",
            e.impact_score()
        );
    }

    // ── Drift-adjusted avg_delta tests (net causal effect, Rubin 1974) ───
    //
    // avg_delta must store the NET causal effect (raw drop minus the
    // do-nothing natural drift), in the same units as the drift-adjusted
    // "actual" MetaCognition measures — not the inflated raw drop.

    /// Drift adjustment shrinks avg_delta: same raw observations, one graph
    /// fed drift 0.0, the other fed drift 0.03. The drift-adjusted graph's
    /// edge avg_delta must be strictly smaller and converge near net 0.07.
    #[test]
    fn drift_adjustment_shrinks_avg_delta() {
        // Raw delta per eval ≈ 0.80 - 0.70 = 0.10.
        let mut g0 = CausalGraph::new(); // drift 0.0
        let mut g3 = CausalGraph::new(); // drift 0.03
        for cycle in 0..40u64 {
            g0.record_action("throttle:Chrome", 0.80, cycle * 4);
            g0.evaluate_with_resources(0.70, cycle * 4 + 3, &ResourceSnapshot::default(), 0.0, 0.0);

            g3.record_action("throttle:Chrome", 0.80, cycle * 4);
            g3.evaluate_with_resources(
                0.70,
                cycle * 4 + 3,
                &ResourceSnapshot::default(),
                0.03,
                0.0,
            );
        }
        let d0 = g0
            .get_edge("throttle:Chrome", EFFECT_PRESSURE_DROP)
            .unwrap()
            .avg_delta;
        let d3 = g3
            .get_edge("throttle:Chrome", EFFECT_PRESSURE_DROP)
            .unwrap()
            .avg_delta;
        assert!(d3 < d0, "drift-adjusted avg_delta {d3} must be < raw {d0}");
        // Net target = 0.10 - 0.03 = 0.07.
        assert!(
            (d3 - 0.07).abs() < 0.02,
            "drift-adjusted avg_delta should converge near net 0.07, got {d3}"
        );
    }

    /// drift = 0.0 is a no-op: avg_delta converges toward the raw 0.10.
    /// Proves zero regression for the 2-arg evaluate() forwarding path.
    #[test]
    fn drift_zero_is_noop() {
        let mut g = CausalGraph::new();
        for cycle in 0..40u64 {
            g.record_action("throttle:X", 0.80, cycle * 4);
            g.evaluate_with_resources(0.70, cycle * 4 + 3, &ResourceSnapshot::default(), 0.0, 0.0);
        }
        let d = g
            .get_edge("throttle:X", EFFECT_PRESSURE_DROP)
            .unwrap()
            .avg_delta;
        assert!(
            (d - 0.10).abs() < 0.01,
            "drift=0 must converge to raw 0.10, got {d}"
        );
    }

    /// R2 calibration fix (2026-06-20): the signed-net accumulator — the honest
    /// "actual" for MetaCognition's CausalGraph debias — must track the SIGNED
    /// mean of post-action net deltas, NOT the rectified `avg_delta` that feeds
    /// decisions. Feed a symmetric +0.1/-0.1 stream: the action does nothing net
    /// (signed mean ~0), but `avg_delta` is E[max(0,net)] (~+0.1 on the drop
    /// edge). The OLD debias compared this rectified predicted against a
    /// no-action drift residual (~0) → ratio ~0.06 → pinned at the 0.25 floor.
    /// This proves the calibration mirror sees the signed truth on the matched
    /// population (fails before the fix: the field/accessor did not exist).
    #[test]
    fn realized_net_calibration_tracks_signed_mean_not_rectified() {
        let mut g = CausalGraph::new();
        let mut cycle = 0u64;
        for i in 0..400 {
            let net = if i % 2 == 0 { 0.1_f32 } else { -0.1_f32 };
            let p_action = 0.50_f32;
            let p_after = p_action - net; // delta = p_action - p_after = net
            g.record_action("FreezeProcess:test", p_action, cycle);
            cycle += 3; // == eval_delay (fast horizon)
            g.evaluate_with_resources(p_after, cycle, &ResourceSnapshot::default(), 0.0, 0.0);
            cycle += 1;
        }
        // (b) THE FIX: calibration accumulator = signed mean ~0 (no net effect).
        let net_ema = g
            .realized_net_delta_ema(10)
            .expect("warm after 400 action observations");
        assert!(
            net_ema.abs() < 0.03,
            "signed net EMA should converge to ~0.0 (action does nothing net), got {net_ema}"
        );
        // (a) the decision-feeding avg_delta on the drop edge stays RECTIFIED-
        //     positive — the fix does NOT touch it.
        let rectified = g
            .get_edge("FreezeProcess:test", EFFECT_PRESSURE_DROP)
            .expect("drop edge exists")
            .avg_delta;
        assert!(
            rectified > 0.03,
            "rectified avg_delta should be positive E[max(0,net)], got {rectified}"
        );
        // (c) the gap rectified − signed is the phantom over-promise the OLD
        //     comparison mis-attributed to a no-action ~0 residual.
        assert!(
            rectified - net_ema > 0.03,
            "rectified avg_delta must exceed signed net by the rectification bias, gap {}",
            rectified - net_ema
        );
    }

    /// Net clamps at 0 when the action underperforms drift: raw 0.05, drift
    /// 0.12 → net negative → clamped to 0. avg_delta ~0 and impact_score low.
    #[test]
    fn drift_net_negative_clamps_to_zero() {
        let mut g = CausalGraph::new();
        for cycle in 0..40u64 {
            // Raw delta = 0.80 - 0.75 = 0.05.
            g.record_action("throttle:Weak", 0.80, cycle * 4);
            // Drift exceeds raw drop on BOTH horizons → net negative → both
            // avg_delta and slow_avg_delta clamp to 0.
            g.evaluate_with_resources(
                0.75,
                cycle * 4 + 3,
                &ResourceSnapshot::default(),
                0.12,
                0.12,
            );
        }
        let edge = g.get_edge("throttle:Weak", EFFECT_PRESSURE_DROP).unwrap();
        assert!(
            edge.avg_delta < 1e-3,
            "net-negative effect must clamp avg_delta to ~0, got {}",
            edge.avg_delta
        );
        assert!(
            edge.impact_score() < 0.01,
            "clamped edge impact_score should be ~0, got {}",
            edge.impact_score()
        );
    }

    // ── Cluster boost tests ─────────────────────────────────────────────

    #[test]
    fn cluster_boost_rescues_cold_process() {
        let g = CausalGraph::new();
        let mut map = HashMap::new();
        map.insert("throttle:Safari".to_string(), 0.80_f32); // solid
        map.insert("throttle:cloudd".to_string(), 0.15_f32); // would be skipped
        let pairs = vec![
            ("Safari".to_string(), "cloudd".to_string(), 10), // co-occur 10 times
        ];
        g.apply_cluster_boost(&mut map, &pairs);
        let boosted = map["throttle:cloudd"];
        assert!(
            boosted > 0.20,
            "cloudd should be boosted above skip threshold: {boosted}"
        );
    }

    #[test]
    fn cluster_boost_ignores_low_cooccurrence() {
        let g = CausalGraph::new();
        let mut map = HashMap::new();
        map.insert("throttle:Safari".to_string(), 0.80_f32);
        map.insert("throttle:cloudd".to_string(), 0.15_f32);
        let pairs = vec![
            ("Safari".to_string(), "cloudd".to_string(), 3), // too few co-occurrences
        ];
        g.apply_cluster_boost(&mut map, &pairs);
        assert_eq!(map["throttle:cloudd"], 0.15); // unchanged
    }

    // ── NARS discount tests ─────────────────────────────────────────────

    #[test]
    fn nars_discount_reduces_drifted_confidence() {
        use crate::engine::nars_belief::DriftDetector;
        let mut dd = DriftDetector::new();
        // Create a belief with low confidence (many revisions → unstable).
        for _ in 0..5 {
            dd.observe("Safari", true);
        }
        for _ in 0..5 {
            dd.observe("Safari", false);
        }
        // The belief should have moderate-to-low confidence now.
        let tv = dd.belief("Safari").unwrap();

        let mut map = HashMap::new();
        map.insert("throttle:Safari".to_string(), 0.80_f32);
        CausalGraph::apply_nars_discount(&mut map, &dd);

        if tv.confidence < 0.50 {
            assert!(map["throttle:Safari"] < 0.80, "should be discounted");
        }
    }

    #[test]
    fn nars_discount_no_effect_on_stable_beliefs() {
        use crate::engine::nars_belief::DriftDetector;
        let mut dd = DriftDetector::new();
        // Consistent successes → high confidence.
        for _ in 0..20 {
            dd.observe("Dropbox", true);
        }
        let tv = dd.belief("Dropbox").unwrap();
        assert!(tv.confidence >= 0.50, "should be high confidence");

        let mut map = HashMap::new();
        map.insert("throttle:Dropbox".to_string(), 0.80_f32);
        CausalGraph::apply_nars_discount(&mut map, &dd);
        assert_eq!(map["throttle:Dropbox"], 0.80); // unchanged
    }

    // ── Slow horizon + pending_slow cap ─────────────────────────────────

    #[test]
    fn pending_slow_cap() {
        let mut g = CausalGraph::new();
        for i in 0..250u64 {
            g.record_action(&format!("action:{i}"), 0.7, i);
        }
        assert!(g.pending_slow.len() <= 200);
    }

    #[test]
    fn slow_horizon_count_tracks_updated_edges() {
        let mut g = CausalGraph::new();
        assert_eq!(g.slow_horizon_count(), 0);
        g.record_action("throttle:test", 0.80, 0);
        g.evaluate(0.60, 15); // triggers slow eval
        assert!(g.slow_horizon_count() > 0);
    }

    #[test]
    fn mechanism_count_tracks_attributed_edges() {
        let mut g = CausalGraph::new();
        assert_eq!(g.mechanism_count(), 0);
        let res = ResourceSnapshot {
            rss_mb: 500.0,
            cpu_pct: 30.0,
            swap_mb: 100.0,
        };
        for i in 0..5u64 {
            g.record_action_with_resources("throttle:X", 0.80, i * 4, res.clone());
            let after = ResourceSnapshot {
                rss_mb: 300.0,
                cpu_pct: 10.0,
                swap_mb: 50.0,
            };
            g.evaluate_with_resources(0.60, i * 4 + 3, &after, 0.0, 0.0);
        }
        assert!(g.mechanism_count() > 0);
    }

    #[test]
    fn natural_pressure_drift_cannot_manufacture_mechanism_wisdom() {
        let mut g = CausalGraph::new();
        let before = ResourceSnapshot {
            rss_mb: 500.0,
            cpu_pct: 30.0,
            swap_mb: 100.0,
        };
        for i in 0..5u64 {
            g.record_action_with_resources("throttle:natural", 0.80, i * 4, before.clone());
            let after = ResourceSnapshot {
                rss_mb: 300.0,
                cpu_pct: 10.0,
                swap_mb: 50.0,
            };
            // Raw pressure falls by 0.20, but the do-nothing trajectory was
            // already falling by the same amount. Net causal effect is zero.
            g.evaluate_with_resources(0.60, i * 4 + 3, &after, 0.20, 0.0);
        }
        assert_eq!(g.mechanism_count(), 0);
    }

    #[test]
    fn natural_slow_drift_cannot_manufacture_delayed_effect_confidence() {
        let mut g = CausalGraph::new();
        g.record_action("throttle:slow-natural", 0.80, 0);
        g.evaluate_with_resources(0.60, 15, &ResourceSnapshot::default(), 0.0, 0.20);
        let edge = g
            .get_edge("throttle:slow-natural", EFFECT_PRESSURE_DROP)
            .expect("slow horizon creates pressure-drop edge");
        assert!(edge.slow_confidence < 0.5);
        assert_eq!(edge.slow_avg_delta, 0.0);
    }

    #[test]
    fn mechanism_breakdown_empty_graph_returns_all_zero() {
        let g = CausalGraph::new();
        assert_eq!(g.mechanism_breakdown(), (0, 0, 0, 0));
    }

    #[test]
    fn mechanism_breakdown_classifies_dominant_channels() {
        // Build three distinct edges, each with a different dominant mechanism.
        let mut g = CausalGraph::new();

        // Edge 1: RSS-dominant (500MB → 300MB vs small CPU/swap).
        let before = ResourceSnapshot {
            rss_mb: 500.0,
            cpu_pct: 30.0,
            swap_mb: 100.0,
        };
        let after = ResourceSnapshot {
            rss_mb: 300.0,
            cpu_pct: 28.0,
            swap_mb: 98.0,
        };
        for i in 0..5u64 {
            g.record_action_with_resources("throttle:Rss", 0.80, i * 10, before.clone());
            g.evaluate_with_resources(0.60, i * 10 + 3, &after, 0.0, 0.0);
        }

        // Edge 2: CPU-dominant (80% → 10% vs small rss/swap delta).
        let before = ResourceSnapshot {
            rss_mb: 500.0,
            cpu_pct: 80.0,
            swap_mb: 100.0,
        };
        let after = ResourceSnapshot {
            rss_mb: 498.0,
            cpu_pct: 10.0,
            swap_mb: 99.0,
        };
        for i in 0..5u64 {
            g.record_action_with_resources("throttle:Cpu", 0.80, 100 + i * 10, before.clone());
            g.evaluate_with_resources(0.60, 100 + i * 10 + 3, &after, 0.0, 0.0);
        }

        // Edge 3: no observations yet → unknown.
        g.record_action("throttle:Cold", 0.80, 1000);

        let (rss, cpu, swap, unknown) = g.mechanism_breakdown();
        assert_eq!(
            rss,
            1,
            "expected 1 rss-dominant edge, breakdown={:?}",
            (rss, cpu, swap, unknown)
        );
        assert_eq!(
            cpu,
            1,
            "expected 1 cpu-dominant edge, breakdown={:?}",
            (rss, cpu, swap, unknown)
        );
        assert_eq!(swap, 0);
        assert!(
            unknown >= 1,
            "cold edge with 0 observations must land in unknown bucket"
        );
    }

    #[test]
    fn mechanism_breakdown_total_equals_edge_count() {
        // Invariant: every edge lands in exactly one bucket, so the four
        // buckets must sum to the total edge count.  Load-bearing if metrics
        // are ever wired to display percentages.
        let mut g = CausalGraph::new();
        for i in 0..3u64 {
            g.record_action(&format!("throttle:proc-{i}"), 0.80, i * 10);
        }
        let (rss, cpu, swap, unknown) = g.mechanism_breakdown();
        assert_eq!(rss + cpu + swap + unknown, g.edges.len());
    }

    // ── Causal Counterfactual Validity Contract [Pearl 2009 §3] ────────────

    #[test]
    fn causal_counterfactual_effective_action_strengthens_edge() {
        // If Apollo takes action A in context C and pressure drops,
        // the causal edge C→A must strengthen (more solid evidence).
        // [Pearl 2009 §3] causal mediation — effective actions build evidence.
        //
        // API: record_action(key, pressure_before, cycle) followed by
        // evaluate(pressure_after, cycle+delay). When pressure_before - pressure_after
        // >= MIN_DELTA (0.02), the action is deemed effective.
        // is_solid() requires confidence > 0.7 AND evidence_count >= 5.
        let mut g = CausalGraph::new();

        // Record action with pressure drop on each cycle (effective: 0.80 → 0.70, delta=0.10)
        for i in 0..20u64 {
            g.record_action("throttle:Safari", 0.80, i * 4);
            g.evaluate(0.70, i * 4 + 3); // 3 cycles later (eval_delay=3), pressure dropped
        }

        let solid_edges = g.solid_edges_by_impact();
        let safari_solid = solid_edges
            .iter()
            .any(|e| e.cause.contains("Safari") && e.effect == "pressure_drop");
        assert!(
            safari_solid,
            "Effective repeated action should produce solid causal edge for pressure_drop. \
             Edge count: {}, solid_edges: {:?}",
            g.edge_count(),
            solid_edges
                .iter()
                .map(|e| (&e.cause, &e.effect, e.confidence))
                .collect::<Vec<_>>()
        );

        // Also verify the edge confidence is substantial
        let drop_edge = g.get_edge("throttle:Safari", "pressure_drop");
        assert!(
            drop_edge.is_some(),
            "pressure_drop edge must exist after repeated effective actions"
        );
        let edge = drop_edge.unwrap();
        assert!(
            edge.confidence > 0.5,
            "Solid edge confidence should exceed 0.5, got {}",
            edge.confidence
        );
    }

    #[test]
    fn causal_counterfactual_ineffective_action_weakens_edge() {
        // If the action doesn't help, the pressure_drop edge should NOT become solid.
        // [Pearl 2009 §3] — spurious correlations must not elevate to solid.
        //
        // We record actions where pressure barely changes (0.75 → 0.74, delta=0.01 < MIN_DELTA=0.02)
        // so the action is consistently classified as NOT effective.
        let mut g = CausalGraph::new();

        // Record action with negligible pressure change (ineffective: delta < 0.02)
        for i in 0..20u64 {
            g.record_action("throttle:contactsd", 0.75, i * 4);
            g.evaluate(0.74, i * 4 + 3); // delta=0.01 < MIN_DELTA=0.02 → not effective
        }

        let solid_edges = g.solid_edges_by_impact();
        let contactsd_solid = solid_edges
            .iter()
            .any(|e| e.cause.contains("contactsd") && e.effect == "pressure_drop");
        assert!(
            !contactsd_solid,
            "Ineffective action should not produce solid causal edge for pressure_drop. \
             edge confidence: {:?}",
            g.get_edge("throttle:contactsd", "pressure_drop")
                .map(|e| e.confidence)
        );

        // The action should have produced a solid edge for pressure_no_change instead
        // (this validates the anti-edge correctly learns the right outcome)
        let no_change_edge = g.get_edge("throttle:contactsd", "pressure_no_change");
        assert!(
            no_change_edge.is_some(),
            "Repeated ineffective actions should register a pressure_no_change edge"
        );
        if let Some(edge) = no_change_edge {
            assert!(
                edge.confidence > 0.5,
                "pressure_no_change edge should be confident after repeated ineffective actions, \
                 got {}",
                edge.confidence
            );
        }
    }

    // ── Impact map test ─────────────────────────────────────────────────

    #[test]
    fn impact_map_ranks_by_score() {
        let mut g = CausalGraph::new();
        // Chrome: effective with big drops.
        for i in 0..10u64 {
            g.record_action("throttle:Chrome", 0.80, i * 4);
            g.evaluate(0.65, i * 4 + 3); // 0.15 drop
        }
        // contactsd: effective with tiny drops.
        for i in 0..10u64 {
            g.record_action("throttle:contactsd", 0.80, 100 + i * 4);
            g.evaluate(0.77, 100 + i * 4 + 3); // 0.03 drop
        }
        let map = g.impact_map();
        let chrome = map.get("throttle:Chrome").copied().unwrap_or(0.0);
        let contact = map.get("throttle:contactsd").copied().unwrap_or(0.0);
        assert!(
            chrome > contact,
            "Chrome ({chrome}) should rank higher than contactsd ({contact})"
        );
    }

    // ── prefer_qos_over_sigstop tests ──────────────────────────────────────

    /// CPU-dominant mechanism with ≥5% delta → prefer QoS over SIGSTOP.
    /// [Pearl 2009 Ch.3] — CPU reduction is the causal pathway, QoS is sufficient.
    #[test]
    fn prefer_qos_cpu_dominant() {
        let mut g = CausalGraph::new();
        let res_before = ResourceSnapshot {
            rss_mb: 200.0,
            cpu_pct: 40.0,
            swap_mb: 500.0,
        };
        // Simulate CPU-dominant effect: large CPU drop, small RSS/swap change
        for cycle in 0..5u64 {
            g.record_action_with_resources(
                "throttle:electron_bg",
                0.80,
                cycle * 4,
                res_before.clone(),
            );
            let res_after = ResourceSnapshot {
                rss_mb: 195.0,  // ~2.5% RSS change — minor
                cpu_pct: 15.0,  // 25% CPU freed — dominant
                swap_mb: 498.0, // ~0.4% swap — negligible
            };
            g.evaluate_with_resources(0.70, cycle * 4 + 3, &res_after, 0.0, 0.0);
        }
        assert!(
            g.prefer_qos_over_sigstop("electron_bg"),
            "CPU-dominant mechanism should prefer QoS over SIGSTOP"
        );
    }

    /// RSS-dominant mechanism → do NOT prefer QoS (SIGSTOP is required to stop page access).
    /// Memory pages must stop being touched — CPU scheduler hint alone is insufficient.
    #[test]
    fn prefer_sigstop_rss_dominant() {
        let mut g = CausalGraph::new();
        let res_before = ResourceSnapshot {
            rss_mb: 800.0,
            cpu_pct: 15.0,
            swap_mb: 500.0,
        };
        // RSS-dominant: large RSS freed, moderate CPU, small swap
        for cycle in 0..5u64 {
            g.record_action_with_resources(
                "throttle:chrome_renderer",
                0.80,
                cycle * 4,
                res_before.clone(),
            );
            let res_after = ResourceSnapshot {
                rss_mb: 400.0,  // 400MB RSS freed — dominant
                cpu_pct: 12.0,  // 3% CPU — minor
                swap_mb: 490.0, // 10MB swap — minor
            };
            g.evaluate_with_resources(0.70, cycle * 4 + 3, &res_after, 0.0, 0.0);
        }
        assert!(
            !g.prefer_qos_over_sigstop("chrome_renderer"),
            "RSS-dominant mechanism should prefer SIGSTOP (must stop page access)"
        );
    }

    /// No causal data → conservative default: prefer SIGSTOP (false).
    #[test]
    fn prefer_sigstop_when_no_causal_data() {
        let g = CausalGraph::new();
        assert!(
            !g.prefer_qos_over_sigstop("unknown_process"),
            "no causal data should default to SIGSTOP (conservative)"
        );
    }

    // ── Phase 4.2 — External-event causal attribution tests ────────────────
    //
    // Contract: when an external event (thermal, disk, network) fires
    // within `EXTERNAL_BLAME_WINDOW` BEFORE an Apollo action that ends up
    // being credited with a pressure drop, the resulting CausalEdge MUST
    // carry `external_blame: Some(kind)` so downstream confidence scoring
    // can recognize the credit is confounded.
    //
    // [Pearl 2009 §4] — without conditioning on the exogenous event, the
    // edge represents observational correlation, not interventional
    // effect; the blame tag is what makes the distinction visible.

    /// Phase 4.2 CONSUMER (Sprint 11) — verify that the impact_score
    /// of an edge tagged with `external_blame` is reduced by exactly
    /// the `EXTERNAL_BLAME_PENALTY` fraction. Closes the Pearl 2009
    /// confounder loop: an action that coincided with a thermal event
    /// gets a lower causal-effect estimate than the same action without
    /// the confounder, so ranking favours the legitimately effective one.
    #[test]
    fn impact_score_discounts_externally_blamed_edge() {
        let mut clean = CausalEdge::new("throttle:test", "pressure_drop");
        clean.confidence = 0.80;
        clean.avg_delta = 0.10;
        clean.slow_confidence = 0.60;
        clean.slow_avg_delta = 0.08;
        assert!(clean.external_blame.is_none());
        let clean_score = clean.impact_score();

        let mut blamed = clean.clone();
        blamed.external_blame = Some(ExternalEventKind::ThermalThrottle);
        let blamed_score = blamed.impact_score();

        // Blamed edge must score (1 - EXTERNAL_BLAME_PENALTY) × clean.
        let expected = clean_score * (1.0 - EXTERNAL_BLAME_PENALTY);
        assert!(
            (blamed_score - expected).abs() < 1e-6,
            "blamed score {blamed_score} must equal clean × (1 - penalty) = {expected} (penalty={EXTERNAL_BLAME_PENALTY})",
        );
        // And blamed must rank strictly lower than clean.
        assert!(
            blamed_score < clean_score,
            "blamed {blamed_score} must rank below clean {clean_score}",
        );
    }

    #[test]
    fn external_event_within_window_taints_subsequent_edge() {
        let mut g = CausalGraph::new();
        // Thermal event fires "now".
        g.record_external_event(ExternalEventKind::ThermalThrottle, 0.80, SystemTime::now());

        // Apollo records an action moments later (inside window).
        g.record_action("throttle:safari", 0.80, 10);
        // 3 cycles later, pressure dropped enough to credit the edge.
        g.evaluate(0.70, 13);

        let edge = g
            .get_edge("throttle:safari", "pressure_drop")
            .expect("pressure_drop edge must exist");
        assert_eq!(
            edge.external_blame,
            Some(ExternalEventKind::ThermalThrottle),
            "edge must inherit blame tag from recent external event"
        );

        // And the per-kind counter aggregation must reflect the taint.
        let attributions = g.recent_external_attributions();
        let thermal_count: u32 = attributions
            .iter()
            .find(|(k, _)| *k == ExternalEventKind::ThermalThrottle)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        assert!(
            thermal_count >= 1,
            "thermal attribution count must be >=1, got attributions={attributions:?}"
        );
    }

    /// External event fires; action recorded AFTER the window has expired;
    /// edge must NOT be tagged.
    #[test]
    fn external_event_outside_window_does_not_taint() {
        let mut g = CausalGraph::new();
        // Backdate the event to (now - 2*window) so it's well outside.
        let stale_ts = SystemTime::now() - (EXTERNAL_BLAME_WINDOW * 2);
        g.record_external_event(ExternalEventKind::DiskIOSpike, 0.80, stale_ts);

        // Action recorded long after — should be clean attribution.
        g.record_action("throttle:firefox", 0.80, 10);
        g.evaluate(0.70, 13);

        let edge = g
            .get_edge("throttle:firefox", "pressure_drop")
            .expect("pressure_drop edge must exist");
        assert_eq!(
            edge.external_blame,
            None,
            "edge must NOT inherit blame from a stale external event \
             (ts {:?} ago, window {:?})",
            stale_ts.elapsed().ok(),
            EXTERNAL_BLAME_WINDOW
        );

        // Recent-attributions accessor must report no tags.
        let attributions = g.recent_external_attributions();
        assert!(
            attributions.is_empty(),
            "no edges tainted means accessor must return empty Vec, got {attributions:?}"
        );
    }

    /// The external-event ring buffer must cap at EXTERNAL_RING_CAP entries.
    /// O(1) amortized append is the bounded-work contract.
    #[test]
    fn external_ring_buffer_caps_at_100() {
        let mut g = CausalGraph::new();
        // Push more than the cap; spread timestamps far apart so we don't
        // accidentally test window-windowing behaviour here.
        let base = SystemTime::now() - Duration::from_secs(10 * 3600);
        for i in 0..250u64 {
            g.record_external_event(
                ExternalEventKind::NetworkLatencySpike,
                0.50,
                base + Duration::from_secs(i),
            );
        }
        assert!(
            g.external_events.len() <= EXTERNAL_RING_CAP,
            "ring buffer must cap at {}, observed len={}",
            EXTERNAL_RING_CAP,
            g.external_events.len()
        );
    }

    /// recent_external_attributions must count per-kind correctly across
    /// multiple tainted edges. Builds a scenario with 2 thermal-tainted
    /// and 1 disk-tainted action and asserts the counts.
    #[test]
    fn recent_external_attributions_counts_kinds() {
        let mut g = CausalGraph::new();

        // Event 1: thermal — triggers two consecutive actions.
        g.record_external_event(ExternalEventKind::ThermalThrottle, 0.80, SystemTime::now());
        g.record_action("throttle:proc_a", 0.80, 10);
        g.evaluate(0.70, 13);
        g.record_action("throttle:proc_b", 0.80, 20);
        g.evaluate(0.70, 23);

        // Event 2: disk — triggers one action.
        g.record_external_event(ExternalEventKind::DiskIOSpike, 0.80, SystemTime::now());
        g.record_action("throttle:proc_c", 0.80, 30);
        g.evaluate(0.70, 33);

        let attributions = g.recent_external_attributions();
        let thermal: u32 = attributions
            .iter()
            .find(|(k, _)| *k == ExternalEventKind::ThermalThrottle)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        let disk: u32 = attributions
            .iter()
            .find(|(k, _)| *k == ExternalEventKind::DiskIOSpike)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        let net: u32 = attributions
            .iter()
            .find(|(k, _)| *k == ExternalEventKind::NetworkLatencySpike)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        assert!(
            thermal >= 2,
            "expected >=2 thermal blames (2 actions × 1+ horizons), got {thermal} in {attributions:?}"
        );
        assert!(
            disk >= 1,
            "expected >=1 disk blame, got {disk} in {attributions:?}"
        );
        assert_eq!(
            net, 0,
            "no network event was emitted, count must be 0; got {net} in {attributions:?}"
        );
    }
}
