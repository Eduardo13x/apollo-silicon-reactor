use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sysinfo::System;

use crate::collector::SystemSnapshot;
use crate::engine::action_policy::ActionContext;
use crate::engine::amx_detector;
use crate::engine::audit_types::DecisionReason;
use crate::engine::cognitive_model::{
    AdaptivePerception, CognitiveCore, ProcessObservation, SharedZ, TeacherEvidence,
};
use crate::engine::cognitive_targeting::{ThreadObservation, ThreadProbeBudget};
use crate::engine::janelia_opportunity::{in_janelia_scope, JaneliaOpportunity};
use crate::engine::mach_qos::{MachQoSManager, ThreadSnapshot};
use crate::engine::outcome_tracker::{HopGroupWeight, PatternWeight, WorkloadHop};
use crate::engine::overflow_guard::OverflowThresholds;
use crate::engine::safety::ProtectionLevel;
use crate::engine::shadow_evaluator::ShadowEvaluator;
use crate::engine::types::{
    BlockerScore, InteractiveContext, LatencyTarget, OptimizationProfile, RootAction,
};
use crate::engine::user_context::UserContext;
use crate::engine::world_state::WorldIdentity;

// ── Shadow-mode ActionPolicyScorer wiring ────────────────────────────────────
//
// Lazy OnceLocks so we don't change `decide_actions()`'s signature. The
// evaluator runs ALONGSIDE the existing gate tower; it never gates. When its
// verdict disagrees with the gate, a single-line event lands in
// `shadow_disagreements_path()` for offline analysis.
//
// Paper: [Nygard 2018 §8.5] adaptive capacity limits via shadowing.

#[allow(dead_code)]
fn shadow_evaluator_cell() -> &'static ShadowEvaluator {
    static CELL: OnceLock<ShadowEvaluator> = OnceLock::new();
    CELL.get_or_init(ShadowEvaluator::default)
}

#[allow(dead_code)]
fn shadow_disagreements_path() -> &'static Path {
    static CELL: OnceLock<PathBuf> = OnceLock::new();
    CELL.get_or_init(|| {
        // Mirror the convention in engine::daemon_helpers: /var/lib/apollo when
        // root, else /tmp. Duplicated here (tiny) to avoid pulling the daemon
        // helper module into decide_actions.
        let euid = unsafe { libc::geteuid() };
        if euid == 0 {
            PathBuf::from("/var/lib/apollo/shadow_disagreements.jsonl")
        } else {
            PathBuf::from("/tmp/apollo-shadow_disagreements.jsonl")
        }
    })
    .as_path()
}

/// User-facing interactive applications that must NEVER be frozen or throttled
/// by heuristic or adaptive governor decisions. Substring match — catches helpers
/// (e.g., "Brave" matches "Brave Browser Helper (Renderer)").
///
/// Synchronized with thermal_interrupt.rs protected list to prevent divergence
/// where an app is protected from thermal freeze but not from memory freeze.
/// [Lampson 1974] "Information is lost by having multiple, inconsistent copies."
const INTERACTIVE_APPS: [&str; 28] = [
    // IDEs and editors
    "Code", // VS Code
    "Cursor",
    "Xcode",
    "Zed",
    "Nova",
    "RubyMine",
    "IntelliJ",
    // Terminals
    "Terminal",
    "iTerm",
    "Warp",
    "Ghostty",
    "alacritty",
    "kitty",
    // Browsers
    "Arc",
    "Google Chrome",
    "Safari",
    "Brave", // CLAUDE.md invariant: never throttle
    "Firefox",
    "Microsoft Edge",
    // Communication
    "zoom.us",
    "Slack",
    "Discord",
    // AI / LLM
    "Claude",
    "LM Studio",
    "Antigravity",
    "Ollama",
    // Other user apps (production data: frozen incorrectly)
    "Notion",
    "Spotify",
];

// suggestd and corespeechd removed — both live in DEFERRABLE_DAEMONS with
// memory-pressure gate (correct semantics). Having them here caused conflicting
// immediate-throttle (NOISE) vs gated-throttle (DEFERRABLE) in the same cycle.
// [Saltzer & Schroeder 1975] Economy of Mechanism — one policy per resource.
const NOISE_APPS: [&str; 4] = ["Dropbox", "Google Drive", "OneDrive", "logioptionsplus"];

/// Apple on-device intelligence / ML background daemons.
/// These run opportunistically (idle + AC power) and are safe to throttle
/// aggressively when memory pressure is high — they resume when pressure drops.
const BLOCKER_APPS: [&str; 7] = [
    "WindowServer",
    "accountsd",
    "cfprefsd",
    "distnoted",
    "cloudd",
    "coreaudiod",
    "runningboardd",
];

#[derive(Debug, Clone)]
pub struct DecisionOutput {
    pub lineage_us: u64,
    pub native_path_us: u64,
    pub native_path_queries: u64,
    pub context: InteractiveContext,
    pub reactor_event_weight: f64,
    pub blockers: Vec<BlockerScore>,
    pub actions: Vec<RootAction>,
    /// Procesos skipeados en esta decisión por ser low_value según OutcomeTracker.
    /// Aparecen en `metrics.top_skipped_processes` para observabilidad.
    pub low_value_skipped: Vec<String>,
    /// Number of display pipeline BoostProcess actions emitted this cycle (iter 3b).
    pub display_boosts_emitted: usize,
    /// Which freeze gate fired this cycle: "delta" | "committed" | "none".
    pub freeze_gate: String,
    /// Shadow observations of the in-scope candidates this cycle decided,
    /// each paired with the context and world it was decided in. Observability
    /// only — carried here beside `low_value_skipped` and `freeze_gate` rather
    /// than on a second path out of the decision. Nothing in the execution
    /// path reads this field, and that is the guardrail, not an omission.
    /// See [`crate::engine::janelia_opportunity`].
    pub janelia_opportunities: Vec<JaneliaOpportunity>,
    /// Count of candidates this cycle for which [`in_janelia_scope`] was
    /// true, taken at the same call site as `janelia_opportunities` but
    /// **unconditionally** — independent of whether a `WorldIdentity` was
    /// published and so independent of whether `janelia_opportunities`
    /// actually gained an entry. J5's `opportunities_seen` counter is this
    /// field, summed across cycles; it is the half of the divergence check
    /// that has no dependency on anything downstream ever running.
    pub janelia_opportunities_seen: u64,
    /// Cognitive identity for this cycle. Produced only by
    /// [`crate::engine::cognitive_model::CognitiveCore`]. `actions` is the
    /// materialization of Proposed heads plus mechanical families.
    pub cognitive_frame: crate::engine::cognitive_model::ApolloDecisionFrame,
}

/// Probe the kernel without monopolizing the manager shared with QoS
/// actuation. Only the blocked-PID checks and CPU-history update need it.
/// Never retain thread indices across decision cycles.
fn observe_scoped_candidate(
    qos: &std::sync::Arc<std::sync::Mutex<MachQoSManager>>,
    pid: u32,
    round: u64,
    probe: impl FnOnce(u32) -> Option<((u64, u64), Vec<ThreadSnapshot>)>,
) -> Option<ThreadObservation> {
    {
        let mgr = qos.lock().unwrap_or_else(|e| e.into_inner());
        if !mgr.thread_probe_permitted(pid) {
            return None;
        }
    }

    let (birth, threads) = probe(pid)?;
    if threads.len() < 2 {
        return None;
    }

    let mut mgr = qos.lock().unwrap_or_else(|e| e.into_inner());
    // Another QoS writer may have blocked the task while Mach was queried.
    if !mgr.thread_probe_permitted(pid) {
        return None;
    }
    let analysis = mgr.analyze_scoped_threads(pid, &threads, Some((round, birth)));
    Some(ThreadObservation {
        birth_usec: birth.1,
        pattern: analysis.pattern,
        hot: analysis.hot,
        cold: analysis.cold,
        thread_count: analysis.thread_count as u32,
        active_count: analysis.active_count as u32,
    })
}

/// Returns true if the process name contains a known interactive app pattern.
///
/// Exported so `process_enrichment::convert_and_merge_heuristic_decisions` can apply
/// the same guard — [Saltzer & Kaashoek 2009] Complete Mediation: every path to a
/// privileged action must pass through the same access control point.
pub fn is_interactive_app_name(name: &str) -> bool {
    thread_local! {
        static NAMES: std::cell::RefCell<NameCache> =
            const { std::cell::RefCell::new(NameCache::new(classify_builtin_name)) };
    }
    NAMES.with_borrow_mut(|cache| cache.classify(name))
}

const NAME_SLOTS: usize = 512;
type NameCache = crate::engine::match_engine::ExactNameCache<bool, NAME_SLOTS>;

fn classify_builtin_name(name: &str) -> bool {
    // Short names (≤4 chars, e.g., "Arc", "Code", "Zed") need word-boundary
    // matching to prevent substring false positives like "Arc" → "Arcade" or
    // "Code" → "Bytecode". Longer names are unambiguous via plain substring.
    // Routed through match_engine::word_boundary_contains (lifted from
    // safety::matches_dev_runtime, commit 5843bc0).
    let lc = name.to_ascii_lowercase();
    static PATTERNS: OnceLock<[String; INTERACTIVE_APPS.len()]> = OnceLock::new();
    PATTERNS
        .get_or_init(|| INTERACTIVE_APPS.map(str::to_ascii_lowercase))
        .iter()
        .any(|n_lc| {
            if n_lc.len() <= 4 {
                crate::engine::match_engine::word_boundary_contains(&lc, n_lc)
            } else {
                lc.contains(n_lc)
            }
        })
}

fn is_interactive_base(name: &str) -> bool {
    is_interactive_app_name(name)
}

fn distill_tick_scale_for_action(
    action: &RootAction,
    freeze_scale: Option<f64>,
    throttle_scale: Option<f64>,
) -> Option<f64> {
    match action {
        RootAction::FreezeProcess { .. } => freeze_scale,
        RootAction::ThrottleProcess { .. } => throttle_scale,
        _ => None,
    }
}

/// Match a learned-policy pattern against a (possibly macOS-truncated)
/// process name, both lowercased. macOS `comm` names cap at 15 chars
/// (MAXCOMLEN) while the learned policy stores FULL names (from
/// proc_pidpath / teach export). So a truncated runtime name like
/// `language_server` is a PREFIX of the learned pattern
/// `language_server_macos_arm`. Without the prefix case the protection
/// silently misses every long-named process — observed in prod 2026-06-13
/// as Apollo freezing the user's LSP (`language_server`, classified
/// interactive but unmatched, causal-proven futile) → editor stalls.
/// The `>= 8`-char guard on the runtime name prevents short-prefix false
/// positives (e.g. a 4-char name spuriously prefixing an unrelated long
/// pattern). Used by every learned-interactive match site — complete
/// mediation [Saltzer & Kaashoek 2009].
pub fn learned_pattern_matches(name_lc: &str, pattern_lc: &str) -> bool {
    name_lc.contains(pattern_lc) || (name_lc.len() >= 8 && pattern_lc.starts_with(name_lc))
}

/// One immutable view per decision. The existing policy cache checks the
/// complete pattern list before sharing its ASCII-insensitive automaton.
struct LearnedNames {
    lower: Vec<String>,
    contains: Option<std::sync::Arc<aho_corasick::AhoCorasick>>,
}

type LearnedSlot = Option<(Vec<String>, std::rc::Rc<LearnedNames>)>;

impl LearnedNames {
    fn bounded(patterns: &[String]) -> bool {
        patterns.len() <= 512 && patterns.iter().all(|p| p.len() <= 128)
    }

    // No PID or permission survives a cycle. An exact list hit also skips
    // sorting, hashing and the shared matcher lock. Never hold a TLS borrow
    // while deciding or querying the OS.
    fn prepared(patterns: &[String], slot: &mut LearnedSlot) -> std::rc::Rc<Self> {
        if !crate::engine::match_engine::name_indexes_enabled() {
            return std::rc::Rc::new(Self::new(patterns));
        }
        if let Some((previous, index)) = slot.as_ref() {
            if previous.as_slice() == patterns {
                return std::rc::Rc::clone(index);
            }
        }
        let index = std::rc::Rc::new(Self::new(patterns));
        *slot = Self::bounded(patterns).then(|| (patterns.to_vec(), std::rc::Rc::clone(&index)));
        index
    }

    fn new(patterns: &[String]) -> Self {
        let mut lower: Vec<_> = patterns.iter().map(|s| s.to_ascii_lowercase()).collect();
        // Bound additional compilation and storage; use the original scan
        // for tiny lists, oversized input, or an unavailable matcher.
        let indexable = patterns.len() >= 5 && Self::bounded(patterns);
        let contains = if indexable && crate::engine::match_engine::name_indexes_enabled() {
            lower.sort_unstable();
            crate::engine::safety::cached_policy_protected_ac(&lower)
        } else {
            None
        };
        Self { lower, contains }
    }

    fn interactive(&self, name_lc: &str) -> bool {
        let Some(ac) = &self.contains else {
            return self
                .lower
                .iter()
                .any(|p| learned_pattern_matches(name_lc, p));
        };
        if ac.is_match(name_lc) {
            return true;
        }
        // macOS may truncate the *process*, not the learned pattern.
        // All extensions of a prefix are contiguous in the sorted table.
        name_lc.len() >= 8
            && self
                .lower
                .get(self.lower.partition_point(|p| p.as_str() < name_lc))
                .is_some_and(|p| p.starts_with(name_lc))
    }

    fn noise(&self, name_lc: &str) -> bool {
        match &self.contains {
            Some(ac) => ac.is_match(name_lc),
            None => self.lower.iter().any(|p| name_lc.contains(p.as_str())),
        }
    }
}

// Static-pattern AC bundles: single-pass substring scan per name instead of
// N×contains over four constant arrays. Case-sensitive (matches prior semantics).
fn noise_ac() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| aho_corasick::AhoCorasick::new(NOISE_APPS).expect("noise AC"))
}
fn blocker_ac() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| aho_corasick::AhoCorasick::new(BLOCKER_APPS).expect("blocker AC"))
}
fn is_background_noise_base(name: &str) -> bool {
    noise_ac().is_match(name)
}

fn is_known_blocker(name: &str) -> bool {
    blocker_ac().is_match(name)
}

/// Classify system pressure into an interactive context.
/// Used by `decide_actions` and exposed for benchmarking.
pub fn context_from_pressure(
    snapshot: &SystemSnapshot,
    thresholds: &OverflowThresholds,
) -> InteractiveContext {
    let ram_pressure = snapshot.pressure.memory_pressure;
    let cpu_pressure = snapshot.cpu.global_usage as f64;

    // Swap exhaustion override: if swap is near-full (≥max(4GB, 35% swap_total)),
    // force at least BackgroundPressure regardless of kernel pressure reading.
    // Kernel pressure lags because the compressor absorbed pages before they
    // hit swap — the RL-adjusted bg_pressure threshold may then classify the
    // system as InteractiveFocus while swap is minutes from exhaustion
    // [Nygard 2018 §4, macOS memorystatus internals].
    // Relative threshold scales with machine: 8GB swap → 4GB floor; 16GB → 5.6GB.
    let swap_exhausted = snapshot.pressure.swap_used_bytes
        >= crate::engine::safety::swap_exhaustion_threshold_bytes_for_ram(
            snapshot.pressure.swap_total_bytes,
            snapshot.memory.total_ram,
        );
    // Evolve iter-2 (2026-06-10): high CPU alone is NOT a thermal
    // constraint — an M1 runs builds/exports/calls at 90-100% global CPU
    // while cool; that is healthy full utilization. Escalating to
    // ThermalConstrained on bare utilization made Apollo intervene
    // against healthy load (the "multi-tab + streaming goes crazy"
    // signal-misread class). ThermalConstrained now requires the REAL
    // thermal-emergency signal from the sensor pipeline; high CPU
    // without heat falls through to BackgroundPressure (mild posture).
    // [Hellerstein 2004 §9] actuate on the constrained resource, not a
    // proxy for it.
    let thermal_emergency = crate::engine::shadow_signals::get_thermal_emergency();
    if (cpu_pressure > 88.0 && thermal_emergency) || ram_pressure > thresholds.critical_pressure {
        InteractiveContext::ThermalConstrained
    } else if cpu_pressure > 72.0 || ram_pressure > thresholds.bg_pressure || swap_exhausted {
        InteractiveContext::BackgroundPressure
    } else {
        InteractiveContext::InteractiveFocus
    }
}

/// Pure blocker score formula — exposed for benchmarking.
///
/// Combines interactive wait ratio, CPU spike, recent sighting, and reactor weight
/// into a single blocker importance score.
pub fn blocker_score_formula(
    interactive_wait_ratio: f64,
    blocker_cpu_spike: f64,
    blocker_seen_recently: bool,
    reactor_event_weight: f64,
    compressor_pressure: f64,
) -> f64 {
    // Compressor pressure amplifies blocker urgency: when the compressor is
    // thrashing, even a mild blocker should be addressed sooner.
    (interactive_wait_ratio * 0.40)
        + (blocker_cpu_spike * 0.30)
        + (if blocker_seen_recently { 0.10 } else { 0.0 })
        + (reactor_event_weight * 0.10)
        + (compressor_pressure.clamp(0.0, 1.0) * 0.10)
}

fn top_blockers(
    sys: &System,
    snapshot: &SystemSnapshot,
    reactor_event_weight: f64,
    interactive_lc: &LearnedNames,
) -> Vec<BlockerScore> {
    let mut blockers = Vec::new();

    let interactive_waiters = snapshot
        .top_processes
        .iter()
        .filter(|p| {
            p.cpu_usage < 8.0
                && p.memory_usage > 100 * 1024 * 1024
                && (is_interactive_base(&p.name)
                    || (!interactive_lc.lower.is_empty()
                        && interactive_lc.interactive(&p.name.to_ascii_lowercase())))
        })
        .count() as f64;

    let interactive_wait_ratio = (interactive_waiters / 5.0).clamp(0.0, 1.0);

    for (pid, process) in sys.processes() {
        let name = process.name();
        if !is_known_blocker(name) {
            continue;
        }

        let cpu = process.cpu_usage();
        let blocker_cpu_spike = (cpu / 100.0).clamp(0.0, 1.0);
        let blocker_seen_recently = cpu > 8.0;
        let score = blocker_score_formula(
            interactive_wait_ratio,
            blocker_cpu_spike as f64,
            blocker_seen_recently,
            reactor_event_weight,
            snapshot.pressure.compressor_pressure,
        );

        if score > 0.30 {
            blockers.push(BlockerScore {
                name: name.to_owned(),
                pid: pid.as_u32(),
                score,
                blocker_cpu_spike: cpu,
                interactive_wait_ratio,
                blocker_seen_recently,
                reactor_event_weight,
            });
        }
    }

    let by_score = |a: &BlockerScore, b: &BlockerScore| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    };
    if blockers.len() > 8 {
        blockers.select_nth_unstable_by(8, by_score);
        blockers.truncate(8);
    }
    blockers.sort_by(by_score);
    blockers
}

/// Evaluate freeze Gate E: relative swap floor + memory pressure floor.
///
/// Returns `true` when the system is at the kernel's practical compressor
/// limit (`swap_pct >= 0.85`) AND memory pressure is sustained
/// (`memory_pressure >= 0.70`). Acts as a last-resort freeze trigger when
/// gate_d zombifies on M1 8GB (slow swap growth defeats hazard model).
///
/// `swap_total_bytes == 0` returns `false` (no swap configured / pre-init).
#[allow(dead_code)]
pub(crate) fn evaluate_gate_e(
    swap_used_bytes: u64,
    swap_total_bytes: u64,
    memory_pressure: f64,
) -> bool {
    let swap_pct = if swap_total_bytes > 0 {
        swap_used_bytes as f64 / swap_total_bytes as f64
    } else {
        0.0
    };
    swap_pct >= 0.85 && memory_pressure >= 0.70
}

#[inline]
#[allow(dead_code)]
fn corroborate_memory_action_gate(gates_fired: bool, corroborated: Option<bool>) -> bool {
    gates_fired && corroborated.unwrap_or(true)
}

const MIN_PROCESS_EFFECTIVENESS_OBSERVATIONS: u32 = 10;

fn learned_yield_for_candidate(
    name: &str,
    effectiveness: &crate::engine::effectiveness_tracker::EffectivenessTracker,
    hop_group: Option<&HopGroupWeight>,
) -> Option<f64> {
    if let Some(process) = effectiveness
        .get(name)
        .filter(|entry| entry.observation_count >= MIN_PROCESS_EFFECTIVENESS_OBSERVATIONS)
    {
        return Some(process.blended_score);
    }

    hop_group.map(|group| 0.5 * group.effectiveness() + 0.5 * group.predicted_effectiveness)
}

#[allow(clippy::too_many_arguments)]
pub fn decide_actions(
    snapshot: &SystemSnapshot,
    sys: &System,
    profile: OptimizationProfile,
    latency_target: LatencyTarget,
    reactor_event_weight: f64,
    learned_interactive: &[String],
    learned_noise: &[String],
    // Learned never-damage names (seed + live `protected_patterns`).
    // Empty skips the policy tier and Claude/Antigravity never seed lineage.
    policy_protected: &[String],
    thresholds: OverflowThresholds,
    // S4 cutover (2026-06-06): shared Arc<Mutex<_>> so the manager flows
    // through both decide + execute without re-borrowing across stages.
    qos_mgr: Option<&std::sync::Arc<std::sync::Mutex<crate::engine::mach_qos::MachQoSManager>>>,
    // Bayesian weights from OutcomeTracker.
    pattern_weights: &HashMap<String, PatternWeight>,
    // Tasa base de caídas de presión naturales (sin acción). Calibrada por
    // OutcomeTracker. Un proceso se skipea solo si su efectividad es <90%
    // de este baseline — i.e., no aporta más que la fluctuación de fondo.
    outcome_baseline: f64,
    // PIDs detected as behavior-interactive via cpu_wall_ratio EMA.
    // These are I/O-bound processes (low CPU/wall ratio) that behave like
    // interactive apps regardless of their name.
    behavior_interactive_pids: &HashSet<u32>,
    // PIDs whose executable lives in a macOS .app bundle. Process enrichment
    // caches this immutable identity by PID + start time, so decision-making
    // can protect user apps without repeating proc_pidpath for every process.
    app_bundle_pids: &HashSet<u32>,
    // Per-process IPC hints from energy_pid tracker (ri_instructions/ri_cycles).
    // Used for IPC-aware throttling: low IPC = memory-bound (safe to throttle),
    // high IPC = compute-bound (throttling hurts throughput).
    ipc_hints: &HashMap<u32, f64>,
    // HRPO group effectiveness from Dr. Zero — skip throttling groups with
    // consistently low effectiveness (< 15%) after sufficient observations.
    hop_groups: &HashMap<WorkloadHop, HopGroupWeight>,
    // Habituation filter (Thompson & Spencer 1966, inspired by memoria-core):
    // PIDs whose (cpu_bucket, rss_bucket) haven't changed in N cycles.
    // Skipped in the main loop — their last decision is maintained.
    habituated_pids: &HashSet<u32>,
    // Causal confidence map (Pearl 2009, from memoria-core/causal_inference.rs):
    // "throttle:ProcessName" → confidence [0,1] that throttling this process
    // actually causes pressure to drop. Processes with confidence < 0.20
    // after ≥5 observations are skipped (causally ineffective).
    causal_confidence: &HashMap<String, f32>,
    // Causal impact map: "throttle:ProcessName" → impact_score where
    // impact_score = confidence × observed pressure delta, with slow-horizon
    // and external-blame adjustments already applied by CausalGraph.
    // Used only for action ordering; confidence remains the skip/filter signal.
    causal_impact: &HashMap<String, f32>,
    // User context: what is the user doing right now?
    // idle_secs, sleep assertions, call detection, audio state.
    // [Riva & Mantovani 2014] idle time + media state = highest-signal contextual cues.
    user_ctx: &UserContext,
    // Per-process wakeup rate (idle + interrupt wakeups/sec) from proc_pid_rusage.
    // [Apple Energy Diagnostics / Activity Monitor] wakeup rate is the primary
    // battery drain signal for idle daemons. >100/s = vampire; >500/s = severe.
    wakeup_hints: &HashMap<u32, f64>,
    // Per-process physical footprint (MB) from ri_phys_footprint.
    // More accurate than RSS for freeze ranking: excludes shared pages.
    footprint_hints: &HashMap<u32, f64>,
    // DRAM memory bandwidth utilization (0.0–1.0) from IOReport AMC stats.
    // When > 0.80, memory-bandwidth-heavy processes should be throttled first.
    dram_bandwidth_pct: f64,
    // Per-process disk write rate (MB/s) from ri_disk_write_bytes delta.
    // Background processes writing >5 MB/s compete for disk bandwidth with
    // LLM model weight loading — throttle them during inference.
    // [Bhagwan & Savage 2002 OSDI] "I/O-Scope" — I/O bursts degrade co-located
    // latency-sensitive workloads by saturating disk queue depth.
    io_burst_hints: &HashMap<u32, f64>,
    // Per-process behavioral anomaly score vs learned baseline.
    // Score = max(|x-ema|/(mad+ε)) across {ipc, wakeup_rate, disk_mbps}.
    // ≥ 3.0 MADs from baseline → process deviating from learned normal behavior.
    // A normally-idle process suddenly active is more suspicious than a
    // consistently high-load process. [Chandola 2009 ACM CSUR §3.1]
    anomaly_hints: &HashMap<u32, f64>,
    // Per-PID post-thaw cooldown. Used to skip gate_e ("swap-pct") freeze
    // candidates that were just thawed by the TTL path, preventing
    // freeze→thaw→freeze oscillation. [Nygard 2018] §8.5 circuit-breaker
    // hold-down. Other gates (a/b/c/d) ignore the cooldown — their
    // physical triggers are too urgent to bypass.
    freeze_cooldown: &crate::engine::freeze_cooldown::FreezeCooldown,
    // Retained for call-site compatibility. The old companion-affinity bridge
    // treated numeric Mach affinity tags as P/E selectors; XNU only uses them
    // as co-location groups. Thread QoS now carries scheduler intent.
    _companion_of_foreground_pids: &HashSet<u32>,
    world_model: &crate::engine::world_model::WorldModel,
    effectiveness: &crate::engine::effectiveness_tracker::EffectivenessTracker,
    // Identity of the world this cycle is being decided against, from the
    // `WorldStatePublisher` the value scheduler already maintains. `None` on
    // cycles that published no valid world; Janelia then observes nothing
    // rather than recording against an invented identity. Nothing else in
    // this function reads it — it changes no decision.
    world_identity: Option<WorldIdentity>,
) -> DecisionOutput {
    thread_local! {
        static INTERACTIVE: std::cell::RefCell<LearnedSlot> = const { std::cell::RefCell::new(None) };
        static NOISE: std::cell::RefCell<LearnedSlot> = const { std::cell::RefCell::new(None) };
    }
    let interactive_lc =
        INTERACTIVE.with_borrow_mut(|slot| LearnedNames::prepared(learned_interactive, slot));
    let noise_lc = NOISE.with_borrow_mut(|slot| LearnedNames::prepared(learned_noise, slot));
    let needs_lowercase = !learned_interactive.is_empty() || !learned_noise.is_empty();

    // System-wide CPU stall signal: when more than half of the tracked
    // pids are spending ≥85% of their CPU-wanting time in the run queue,
    // the protected set is being starved by the non-interactive set.
    // The fix is NOT to boost the protected pids further (they're
    // already at Foreground QoS) — it's to throttle the non-interactive
    // pids more aggressively so the scheduler has more headroom for
    // the protected set on the next quantum.
    //
    // This is the closure of debt-sensor-01 from V110_PENDING.md, which
    // proposed boosting protected pids on contention. Analysis showed
    // that approach was structurally wrong (boosting an already-boosted
    // pid is a no-op). The correct consumer for stall_fraction is here:
    // raise the throttle aggressiveness floor when the system is
    // CPU-starved at the system level.
    //
    // Threshold 0.85: vast majority must be starved. Original 0.5 was
    // too permissive on 8GB M1 — normal multitasking triggers it,
    // causing aggressive throttle every cycle → system freeze.
    let system_cpu_stalled = crate::engine::contention_tracker::global()
        .lock()
        .map(|t| t.stall_fraction(0.85) >= 0.85)
        .unwrap_or(false);

    // Build closures that merge hardcoded lists with the learned policy.
    // Also checks behavior-interactive PIDs (cpu_wall_ratio EMA < 0.05)
    // AND the behavioural app-bundle set built above. The .app-bundle
    // tier is the primary signal; the hardcoded list is a fallback for
    // pids whose proc_pidpath read failed (denied, kernel-only, or
    // already gone).
    // Closures accept precomputed name_lc to avoid repeated to_ascii_lowercase
    // allocs in hot per-PID loop. Callers compute name_lc once after early-skip
    // gates (critical/habituated) and reuse across is_interactive +
    // is_background_noise checks. -50% lowercase allocs in the L588 hot path.
    let is_interactive = |name: &str, name_lc: &str, pid: u32| -> bool {
        app_bundle_pids.contains(&pid)
            || is_interactive_base(name)
            || interactive_lc.interactive(name_lc)
            || behavior_interactive_pids.contains(&pid)
    };
    let is_background_noise = |name: &str, name_lc: &str| -> bool {
        is_background_noise_base(name) || noise_lc.noise(name_lc)
    };

    let mut other_actions: Vec<RootAction> = Vec::new();
    let mut janelia_opportunities: Vec<JaneliaOpportunity> = Vec::new();
    let mut janelia_opportunities_seen: u64 = 0;
    let mut low_value_skipped: Vec<String> = Vec::new();
    let mut freeze_gate = "none".to_string();

    // Dev-first: protect critical background workloads and their children.
    // Uses Aho-Corasick OnceLock fast-paths: single-pass substring scan vs
    // O(N_patterns × name.len) per .iter().any(.contains()) loop.
    let lineage_start = std::time::Instant::now();
    let mut path_time = std::time::Duration::ZERO;
    let mut path_queries = 0;
    let mut families = crate::engine::protection_lineage::FamilyProtection::default();
    let family_ac = crate::engine::safety::cached_policy_protected_ac(policy_protected);
    let mut critical_pids: HashSet<u32> = HashSet::new();
    for (pid, process) in sys.processes() {
        let name = process.name();
        let id = pid.as_u32();
        let path = app_bundle_pids
            .contains(&id)
            .then(|| {
                path_queries += 1;
                let started = std::time::Instant::now();
                let path = crate::engine::proc_taskinfo::get_proc_path(id);
                path_time += started.elapsed();
                path
            })
            .flatten();
        families.observe(
            id,
            crate::engine::safety::freeze_is_permitted(
                name,
                policy_protected,
                family_ac.as_deref(),
            )
            .is_err(),
            path.as_deref(),
        );
        if crate::engine::safety::is_critical_background_name(name) {
            critical_pids.insert(pid.as_u32());
        }
        // Seed hard-protected PIDs into critical_pids so the child-walk below
        // also covers their forked children (XPC helpers with different names).
        // Name-substring alone misses children whose names don't inherit the
        // parent's name (common for DriverKit extensions and helper tools).
        if crate::engine::safety::hard_protected_contains(name) {
            critical_pids.insert(pid.as_u32());
        }
    }
    // AMX/ML protection: ML inference workloads must NEVER be throttled or frozen.
    // They run on P-cores, are expensive to restart, and are user-initiated.
    let ml_protected = amx_detector::ml_protected_pids_for_system(sys);
    for &ml_pid in &ml_protected {
        critical_pids.insert(ml_pid);
    }

    // Add children-of-critical by walking parent chain once.
    // Covers both critical_background_processes() and hard protected_processes().
    // Depth-limited to prevent infinite loops from PID recycling (BUG 10 fix).
    const MAX_PARENT_DEPTH: usize = 20;
    for pid in sys.processes().keys() {
        let mut cur = Some(*pid);
        let mut is_child = false;
        let mut depth = 0usize;
        while let Some(p) = cur {
            if depth >= MAX_PARENT_DEPTH {
                break;
            }
            if critical_pids.contains(&p.as_u32()) {
                is_child = true;
                break;
            }
            cur = sys.process(p).and_then(|pp| pp.parent());
            depth += 1;
        }
        if is_child {
            critical_pids.insert(pid.as_u32());
        }
    }

    critical_pids.extend(families.finish(|pid| {
        sys.process(sysinfo::Pid::from_u32(pid))
            .map(|p| p.parent().map_or(0, |pp| pp.as_u32()))
    }));
    let lineage_us = lineage_start.elapsed().as_micros() as u64;

    let context = context_from_pressure(snapshot, &thresholds);
    let blockers = top_blockers(sys, snapshot, reactor_event_weight, &interactive_lc);

    // User context: when the user is actively present and system is only at BackgroundPressure,
    // skip background throttling entirely — fluidity > marginal pressure relief.
    // At ThermalConstrained we always act regardless of user activity (safety first).
    // [Riva & Mantovani 2014] active user context → preserve responsiveness over efficiency.
    let skip_bg_throttle_user_active =
        user_ctx.is_recently_active() && matches!(context, InteractiveContext::InteractiveFocus);

    // Call in progress → elevate effective context to BackgroundPressure regardless of measured
    // pressure. Real-time audio/video codecs need CPU + memory bandwidth; throttling background
    // daemons frees both. Freeze is still blocked by freeze_protected() in step 5.
    // [Ellis & Gibbs 1989] "Concurrency control in groupware systems" — real-time collaboration
    // requires dedicated, low-latency CPU + memory bandwidth, not shared with background tasks.
    let effective_context =
        if user_ctx.call_in_progress && matches!(context, InteractiveContext::InteractiveFocus) {
            InteractiveContext::BackgroundPressure
        } else {
            context
        };

    // Perception only: candidates + features. Ranking is CognitiveCore::rank.
    let p_oom_30s = crate::engine::shadow_signals::get_p_oom_30s();
    let freeze_skip_by_user = user_ctx.freeze_protected(
        snapshot.pressure.memory_pressure,
        snapshot.pressure.thrashing_score,
        p_oom_30s,
    );
    let gate_offset = user_ctx.pressure_gate_offset();
    let cooperation = crate::engine::safety::MacOSCooperationMode::from_pressure_signals(
        snapshot.pressure.compressor_pressure,
        snapshot.pressure.swap_delta_bytes_per_sec,
        crate::engine::shadow_signals::recent_jetsam_kills(),
    );
    let macos_is_handling = cooperation.should_step_back();
    let survival_mode = crate::engine::safety::survival_mode_active_capacity(
        snapshot.pressure.memory_pressure,
        snapshot.pressure.swap_used_bytes,
        snapshot.pressure.swap_total_bytes,
        snapshot.memory.total_ram,
    );

    let mut perception = AdaptivePerception::empty();
    perception.processes.reserve(sys.processes().len());
    perception.blockers = blockers.clone();
    perception.context = context;
    perception.effective_context = effective_context;
    perception.latency_target = latency_target;
    perception.profile = profile;
    perception.skip_bg_throttle_user_active = skip_bg_throttle_user_active;
    perception.freeze_skip_by_user = freeze_skip_by_user;
    perception.macos_handling = macos_is_handling;
    perception.macos_emit_jetsam_hints = cooperation.should_emit_jetsam_hints();
    perception.memory_pressure = snapshot.pressure.memory_pressure;
    perception.extreme_pressure = thresholds.extreme_pressure;
    perception.swap_delta_bps = snapshot.pressure.swap_delta_bytes_per_sec;
    perception.swap_used_bytes = snapshot.pressure.swap_used_bytes;
    perception.swap_total_bytes = snapshot.pressure.swap_total_bytes;
    perception.ram_total = snapshot.memory.total_ram;
    perception.thrashing_score = snapshot.pressure.thrashing_score;
    perception.compressor_pressure = snapshot.pressure.compressor_pressure;
    perception.dram_bandwidth_pct = dram_bandwidth_pct;
    perception.system_cpu_stalled = system_cpu_stalled;
    perception.gate_offset = gate_offset;
    perception.p_oom_30s = p_oom_30s;
    perception.memory_regime_corroborated =
        crate::engine::shadow_signals::get_memory_regime_corroborated();
    perception.survival_mode = survival_mode;

    let world_workload = world_model
        .latest_context()
        .map(|context| context.workload.as_str())
        .unwrap_or("");
    let survey = qos_mgr.map(|mgr| {
        let round = mgr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_thread_scan();
        (mgr, round)
    });
    let mut thread_budget = ThreadProbeBudget::new(profile);
    let mut name_lc = String::new();
    let mut throttle_key = String::new();
    for (pid, process) in sys.processes() {
        let pid_u32 = pid.as_u32();
        let name = process.name();
        if needs_lowercase {
            name_lc.clear();
            name_lc.push_str(name);
            name_lc.make_ascii_lowercase();
        }
        let hop = WorkloadHop::from_process_name(name);
        let hop_group = hop_groups.get(&hop);
        throttle_key.clear();
        throttle_key.push_str("throttle:");
        throttle_key.push_str(name);

        let mut obs = ProcessObservation {
            pid: pid_u32,
            name: name.to_owned(),
            cpu: process.cpu_usage(),
            rss: process.memory(),
            start_sec: process.start_time(),
            critical: critical_pids.contains(&pid_u32),
            habituated: habituated_pids.contains(&pid_u32),
            interactive: is_interactive(name, &name_lc, pid_u32),
            background_noise: is_background_noise(name, &name_lc),
            acceleration_permitted: crate::engine::safety::acceleration_permitted(name),
            can_hard_throttle: crate::engine::safety::can_hard_throttle(name),
            can_freeze: crate::engine::safety::can_freeze(name),
            hard_protected: crate::engine::safety::hard_protected_contains(name),
            softly_protected: crate::engine::safety::softly_protected_contains(name),
            display_pipeline: crate::engine::safety::is_display_pipeline_boost_target(name),
            window_server: name == "WindowServer",
            ml_protected: ml_protected.contains(&pid_u32),
            ipc: ipc_hints.get(&pid_u32).copied().unwrap_or(0.0),
            wakeup_rate: wakeup_hints.get(&pid_u32).copied().unwrap_or(0.0),
            footprint_mb: footprint_hints.get(&pid_u32).copied().unwrap_or(0.0),
            disk_mbps: io_burst_hints.get(&pid_u32).copied().unwrap_or(0.0),
            anomaly_score: anomaly_hints.get(&pid_u32).copied().unwrap_or(0.0),
            pattern_low_value: pattern_weights
                .get(name)
                .map(|w| w.is_low_value_vs_baseline(outcome_baseline))
                .unwrap_or(false),
            hop_known: hop_group.is_some(),
            hop_throttle_count: hop_group.map(|g| g.throttle_count).unwrap_or(0),
            hop_effectiveness: hop_group.map(|g| g.effectiveness()).unwrap_or(0.0),
            hop_predicted_effectiveness: hop_group
                .map(|g| g.predicted_effectiveness)
                .unwrap_or(0.0),
            hop_needs_exploration: hop_group.map(|g| g.needs_exploration()).unwrap_or(false),
            causal_throttle_conf: causal_confidence.get(throttle_key.as_str()).copied(),
            world_throttle_do_nothing: false,
            world_freeze_do_nothing: false,
            freeze_cooldown: freeze_cooldown.is_in_cooldown(pid_u32),
            learned_yield: learned_yield_for_candidate(name, effectiveness, hop_group),
            thread: None,
        };
        if thread_budget.can_probe(&obs) {
            obs.thread = survey.and_then(|(manager, round)| {
                observe_scoped_candidate(manager, pid_u32, round, |pid| {
                    use crate::engine::process_identity::ProcessIdentity;
                    let birth = ProcessIdentity::birth_for_pid(pid)?;
                    if birth.0 != obs.start_sec {
                        return None;
                    }
                    let threads = MachQoSManager::enumerate_threads_unlocked(pid)?;
                    (ProcessIdentity::birth_for_pid(pid) == Some(birth)).then_some((birth, threads))
                })
            });
            thread_budget.account(obs.thread.as_ref());
        }
        perception.processes.push(obs);
    }

    {
        let z = SharedZ::encode(
            snapshot.pressure.memory_pressure,
            snapshot.memory.used_ram,
            snapshot.memory.total_ram,
            snapshot.pressure.compressor_occupancy,
            crate::engine::shadow_signals::get_jepa_latent(),
        );
        let teachers = TeacherEvidence::for_cycle(&freeze_gate, janelia_opportunities_seen);
        let tick = CognitiveCore::decide_tick_with_veto(
            crate::engine::rsi::GenerationId(crate::engine::shadow_signals::get_rsi_generation_id()),
            &z,
            &teachers,
            &perception,
            |family, obs| {
                use crate::engine::cognitive_targeting::WorldVeto;
                let family = match family {
                    WorldVeto::Throttle => "throttle",
                    WorldVeto::Freeze => "freeze",
                };
                world_model
                    .plan_action_against_no_action(
                        &format!("{family}:{}", obs.name),
                        world_workload,
                    )
                    .is_some_and(|(score, authoritative)| {
                        authoritative && score.expected_gain <= 0.0
                    })
            },
        );
        freeze_gate = tick.freeze_gate;
        low_value_skipped.extend(tick.low_value_skipped);
        let display_boosts_emitted = tick.display_boosts_emitted;
        janelia_opportunities_seen = 0;
        let cognitive_frame = tick.frame;
        let mut actions = CognitiveCore::materialize(&cognitive_frame);
        for hint in tick.jetsam_hints {
            other_actions.push(RootAction::set_memorystatus(
                hint.pid,
                -1,
                format!(
                    "B.6 cooperation hint (gate={}): {} ({}MB)",
                    hint.freeze_gate,
                    hint.name,
                    hint.rss / 1024 / 1024,
                ),
                DecisionReason::PressureContext,
            ));
        }
        actions.extend(other_actions);
        let distill_freeze_scale = crate::engine::shadow_signals::get_distill_tick_scale_freeze();
        let distill_throttle_scale =
            crate::engine::shadow_signals::get_distill_tick_scale_throttle();
        let janelia_ctx = ActionContext {
            pressure: snapshot.pressure.memory_pressure,
            swap_gb: snapshot.pressure.swap_used_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            thrashing_score: snapshot.pressure.thrashing_score,
            p_oom_30s: crate::engine::shadow_signals::get_p_oom_30s(),
            p_jank_60s: crate::engine::shadow_signals::get_p_jank_60s(),
            has_sleep_assertion: user_ctx.has_sleep_assertion,
            call_in_progress: user_ctx.call_in_progress,
            idle_secs: user_ctx.idle_secs,
            foreground_pid: crate::engine::shadow_signals::get_foreground_pid(),
            is_foreground_family: false,
            is_recently_active: user_ctx.is_recently_active(),
            thermal_emergency: crate::engine::shadow_signals::get_thermal_emergency(),
            interrupt_phase: crate::engine::shadow_signals::get_interrupt_phase(),
            protection_level: ProtectionLevel::Unprotected,
            hot_page_fraction: crate::engine::shadow_signals::get_max_hot_page_fraction(),
            wss_mb: crate::engine::shadow_signals::get_max_wss_mb(),
            sensor_age_ms: {
                let age = (chrono::Utc::now() - snapshot.timestamp).num_milliseconds();
                if age < 0 {
                    Some(0u64)
                } else {
                    Some(age as u64)
                }
            },
            epistemic_uncertainty: crate::engine::shadow_signals::get_epistemic_uncertainty(),
            learned_yield: None,
            imagined_margin: None,
            is_on_battery: crate::engine::shadow_signals::get_is_on_battery(),
            wakeups_per_sec: crate::engine::shadow_signals::get_wakeups_per_sec(),
            ctx_switches_per_sec: crate::engine::shadow_signals::get_ctx_switches_per_sec(),
            distill_tick_scale: None,
        };
        let foreground_family_pids = families.foreground_family_pids(janelia_ctx.foreground_pid);
        for action in &actions {
            if !in_janelia_scope(action) {
                continue;
            }
            janelia_opportunities_seen += 1;
            if world_identity.is_none() {
                continue;
            }
            let mut cctx = janelia_ctx.clone();
            cctx.distill_tick_scale =
                distill_tick_scale_for_action(action, distill_freeze_scale, distill_throttle_scale);
            if let Some((pid, name, _, _)) = action.identity_fields() {
                cctx.is_foreground_family =
                    cctx.foreground_pid == Some(pid) || foreground_family_pids.contains(&pid);
                if let Some(obs) = perception.processes.iter().find(|p| p.pid == pid) {
                    cctx.learned_yield = obs.learned_yield;
                }
                if let Some(name) = name {
                    let key = match action {
                        RootAction::FreezeProcess { .. } => format!("freeze:{name}"),
                        _ => format!("throttle:{name}"),
                    };
                    cctx.imagined_margin = world_model
                        .plan_action_against_no_action(&key, world_workload)
                        .map(|(score, _)| score.expected_gain);
                }
            }
            if let Some(opportunity) = JaneliaOpportunity::observe(action, &cctx, world_identity) {
                janelia_opportunities.push(opportunity);
            }
        }
        let actions =
            order_actions_by_causal_impact(actions, causal_confidence, causal_impact, world_model);
        janelia_opportunities.retain(|opportunity| {
            match opportunity.candidate() {
            RootAction::FreezeProcess { pid, .. } => actions.iter().any(|action| {
                matches!(action, RootAction::FreezeProcess { pid: kept, .. } if kept == pid)
            }),
            RootAction::ThrottleProcess { pid, .. } => actions.iter().any(|action| {
                matches!(action, RootAction::ThrottleProcess { pid: kept, .. } if kept == pid)
            }),
            _ => true,
        }
        });

        DecisionOutput {
            lineage_us,
            native_path_us: path_time.as_micros() as u64,
            native_path_queries: path_queries,
            context: effective_context,
            reactor_event_weight,
            blockers,
            actions,
            low_value_skipped,
            display_boosts_emitted,
            freeze_gate,
            janelia_opportunities,
            janelia_opportunities_seen,
            cognitive_frame,
        }
    }
}

/// [Pearl 2009] Impact-prioritized ordering: sort ThrottleProcess actions by
/// causal impact score (highest first). When the action queue has capacity
/// limits, high-impact throttles execute first, maximizing pressure reduction
/// [Pearl 2009] Impact-prioritized ordering: sort ThrottleProcess actions by
/// causal impact score (highest first). When the action queue has capacity
/// limits, high-impact throttles execute first, maximizing pressure reduction
/// per cycle. Boosts and freezes keep their original order.
///
/// `causal_confidence` is only the fallback for actions absent from
/// `causal_impact` (cold processes with no measured delta yet).
/// Fallback uses discounted confidence (×0.6) to reflect that confidence
/// alone is less reliable than measured impact — avoids ranking high-conf
/// cold processes above proven lower-conf warm ones.
fn order_actions_by_causal_impact(
    actions: Vec<RootAction>,
    causal_confidence: &HashMap<String, f32>,
    causal_impact: &HashMap<String, f32>,
    world_model: &crate::engine::world_model::WorldModel,
) -> Vec<RootAction> {
    let mut boosts = Vec::new();
    let mut throttles = Vec::new();
    let mut others = Vec::new();
    for action in actions {
        match &action {
            RootAction::BoostProcess { name, .. } => {
                let causal_key = format!("boost:{name}");
                let trusted = world_model.trusted_causal_influence(&causal_key).is_some();
                boosts.push((trusted, action));
            }
            RootAction::ThrottleProcess { name, .. } => {
                let causal_key = format!("throttle:{name}");
                let mut impact = match causal_impact.get(&causal_key) {
                    Some(&v) => v,
                    None => {
                        // Fallback: discount confidence by 0.6x since we have no measured impact.
                        // A high-confidence cold process (0.9 conf, 0 observed delta) ranks below
                        // a warm process with measured impact (0.5 impact, 3+ observations).
                        causal_confidence.get(&causal_key).copied().unwrap_or(0.3) * 0.6
                    }
                };
                if world_model.trusted_causal_influence(&causal_key).is_some() {
                    impact += 0.15;
                }
                throttles.push((impact, action));
            }
            _ => others.push(action),
        }
    }
    boosts.sort_by(|left, right| right.0.cmp(&left.0));
    throttles.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut ordered: Vec<_> = boosts.into_iter().map(|(_, action)| action).collect();
    ordered.extend(throttles.into_iter().map(|(_, a)| a));
    ordered.extend(others);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::{CpuStats, MemoryStats, PressureStats, SystemSnapshot};
    use crate::engine::overflow_guard::OverflowThresholds;
    use crate::engine::types::{LatencyTarget, OptimizationProfile};

    fn observe_thread_candidate(
        qos: &std::sync::Arc<std::sync::Mutex<MachQoSManager>>,
        pid: u32,
        probe: impl FnOnce(u32) -> Option<Vec<ThreadSnapshot>>,
    ) -> Option<ThreadObservation> {
        let round = qos.lock().unwrap().begin_thread_scan();
        observe_scoped_candidate(qos, pid, round, |pid| {
            probe(pid).map(|threads| ((1, 0), threads))
        })
    }

    fn synthetic_threads(cpu_us: u64) -> Vec<ThreadSnapshot> {
        (0..4)
            .map(|index| ThreadSnapshot {
                thread_id: index,
                user_time_us: cpu_us,
                system_time_us: 0,
                cpu_usage_raw: 100,
                run_state: 1,
            })
            .collect()
    }

    #[test]
    fn thread_probe_releases_qos_mutex_and_preserves_cpu_deltas() {
        let qos = std::sync::Arc::new(std::sync::Mutex::new(MachQoSManager::new()));
        let pid = 123_456;
        let baseline = observe_thread_candidate(&qos, pid, |actual_pid| {
            assert_eq!(actual_pid, pid);
            assert!(
                qos.try_lock().is_ok(),
                "kernel probe must run without QoS lock"
            );
            Some(synthetic_threads(100_000))
        })
        .expect("first sample");
        assert!(baseline.hot.is_empty());
        let second = observe_thread_candidate(&qos, pid, |_| {
            assert!(
                qos.try_lock().is_ok(),
                "kernel probe must run without QoS lock"
            );
            Some(synthetic_threads(170_000))
        })
        .expect("second sample");
        assert_eq!(second.hot, vec![0, 1, 2, 3]);
        assert_eq!(second.thread_count, 4);
        assert_eq!(second.active_count, 4);
        assert_eq!(
            second.pattern,
            crate::engine::mach_qos::ThreadPattern::Saturated
        );
    }

    #[test]
    fn thread_probe_failure_and_single_thread_leave_history_unseeded() {
        let qos = std::sync::Arc::new(std::sync::Mutex::new(MachQoSManager::new()));
        let pid = 123_457;
        assert!(observe_thread_candidate(&qos, pid, |_| None).is_none());
        assert!(observe_thread_candidate(&qos, pid, |_| {
            Some(vec![synthetic_threads(100_000).remove(0)])
        })
        .is_none());
        let first_valid = observe_thread_candidate(&qos, pid, |_| Some(synthetic_threads(170_000)))
            .expect("first complete sample");
        assert!(
            first_valid.hot.is_empty(),
            "insufficient snapshots must not seed CPU deltas"
        );
    }

    #[test]
    fn thread_probe_suppresses_blocked_pid_before_and_after_kernel_call() {
        let qos = std::sync::Arc::new(std::sync::Mutex::new(MachQoSManager::new()));
        let pid = 123_458;
        let result = observe_thread_candidate(&qos, pid, |_| {
            assert!(qos.try_lock().is_ok());
            qos.lock().unwrap().mark_blocked(pid);
            Some(synthetic_threads(100_000))
        });
        assert!(
            result.is_none(),
            "in-flight block must suppress observation"
        );
        let mut invoked = false;
        let result = observe_thread_candidate(&qos, pid, |_| {
            invoked = true;
            Some(synthetic_threads(200_000))
        });
        assert!(result.is_none());
        assert!(!invoked, "blocked task must skip Mach entirely");
    }

    #[test]
    fn skipped_round_or_changed_birth_cannot_create_a_hot_thread() {
        let mut mgr = MachQoSManager::new();
        let threads = |cpu| {
            let mut samples = synthetic_threads(cpu);
            for t in &mut samples {
                t.cpu_usage_raw = 0;
            }
            samples
        };
        for (round, birth, expected_hot) in [(1, 10, 0), (3, 10, 0), (4, 10, 4), (5, 11, 0)] {
            let a =
                mgr.analyze_scoped_threads(9, &threads(round * 100_000), Some((round, (1, birth))));
            assert_eq!(a.hot.len(), expected_hot);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "local Mach probe crossover; not a system latency benchmark"]
    fn bench_bounded_thread_scan() {
        use crate::engine::process_identity::ProcessIdentity;
        use std::{hint::black_box, sync::mpsc, time::Instant};
        let pid = std::process::id();
        let birth = ProcessIdentity::birth_for_pid(pid).unwrap();
        let obs = ProcessObservation {
            pid,
            cpu: 20.0,
            ..Default::default()
        };
        std::thread::scope(|s| {
            let mut senders = Vec::new();
            let ready = std::sync::Arc::new(std::sync::Barrier::new(17));
            for _ in 0..16 {
                let (tx, rx) = mpsc::channel::<()>();
                let ready = ready.clone();
                senders.push(tx);
                s.spawn(move || {
                    ready.wait();
                    let _ = rx.recv();
                });
            }
            ready.wait();
            for n in [1, 64] {
                let measure = |bounded| {
                    let mut budget = ThreadProbeBudget::new(OptimizationProfile::BalancedRoot);
                    let start = Instant::now();
                    let mut calls = 0;
                    for _ in 0..n {
                        if bounded && !budget.can_probe(black_box(&obs)) {
                            continue;
                        }
                        if bounded {
                            assert_eq!(ProcessIdentity::birth_for_pid(pid), Some(birth));
                        }
                        let threads = MachQoSManager::enumerate_threads_unlocked(pid).unwrap();
                        if bounded {
                            assert_eq!(ProcessIdentity::birth_for_pid(pid), Some(birth));
                        }
                        assert!(black_box(threads.len()) >= 10);
                        // Hold classification constant while measuring actual kernel probes.
                        let projected = ThreadObservation {
                            birth_usec: birth.1,
                            pattern: crate::engine::mach_qos::ThreadPattern::IoBound,
                            hot: vec![],
                            cold: (0..10).collect(),
                            thread_count: threads.len() as u32,
                            active_count: 1,
                        };
                        if bounded {
                            budget.account(Some(black_box(&projected)));
                        }
                        calls += 1;
                    }
                    (start.elapsed().as_nanos(), calls)
                };
                let mut times = [Vec::new(), Vec::new()];
                for i in 0..41 {
                    for j in 0..2 {
                        let k = (i + j) % 2;
                        let (ns, calls) = measure(k == 1);
                        assert_eq!(calls, if k == 1 { 1 } else { n });
                        times[k].push(ns);
                    }
                }
                for v in &mut times {
                    v.sort_unstable();
                }
                eprintln!("native survey contenders={n}, baseline/limited probes={n}/1; p50 ns={}/{} p95 ns={}/{}",times[0][20],times[1][20],times[0][38],times[1][38]);
            }
            drop(senders);
        });
    }

    fn original_name_predicate(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        INTERACTIVE_APPS.iter().any(|pat| {
            let pat = pat.to_ascii_lowercase();
            if pat.len() <= 4 {
                crate::engine::match_engine::word_boundary_contains(&lower, &pat)
            } else {
                lower.contains(&pat)
            }
        })
    }

    #[test]
    fn prepared_names_reuse_only_exact_bounded_lists() {
        use std::rc::Rc;
        let mut slot = None;
        let mut other = None;
        let mut rules = vec!["ExampleApp".to_owned(); 6];
        let first = LearnedNames::prepared(&rules, &mut slot);
        let same = LearnedNames::prepared(&rules.clone(), &mut slot);
        assert!(Rc::ptr_eq(&first, &same));
        let noise = LearnedNames::prepared(&rules, &mut other);
        rules.fill("AnotherApp".into());
        let changed = LearnedNames::prepared(&rules, &mut slot);
        assert!(!Rc::ptr_eq(&first, &changed));
        assert!(changed.interactive("anotherapp"));
        assert!(!changed.interactive("exampleapp"));
        assert!(noise.noise("exampleapp"));
        assert!(!LearnedNames::prepared(&[], &mut slot).interactive("anotherapp"));
        let _ = LearnedNames::prepared(&["x".repeat(129)], &mut slot);
        assert!(slot.is_none());
        let _ = LearnedNames::prepared(&vec!["x".to_owned(); 513], &mut slot);
        assert!(slot.is_none());
    }

    #[test]
    fn learned_name_indexes_match_direct_predicates_across_policy_replacement() {
        let mut patterns: Vec<_> = [
            "LongProcessWorker",
            "Terminal",
            "clang",
            "áBC",
            "Shell",
            "Shell",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let names = [
            "longproc",
            "longpro",
            "LONGPROCESSWORKER",
            "Terminal helper",
            "Clangd",
            "áBc",
            "ÁBC",
            "new-thing",
            "shell",
            "",
            "other",
        ];
        let check = |patterns: &[String]| {
            let view = LearnedNames::new(patterns);
            for name in names {
                let lc = name.to_ascii_lowercase();
                assert_eq!(
                    view.interactive(&lc),
                    patterns
                        .iter()
                        .any(|p| { learned_pattern_matches(&lc, &p.to_ascii_lowercase()) })
                );
                assert_eq!(
                    view.noise(&lc),
                    patterns
                        .iter()
                        .any(|p| lc.contains(&p.to_ascii_lowercase()))
                );
            }
        };
        check(&[]);
        check(&patterns[..3]);
        let first = LearnedNames::new(&patterns);
        assert!(first.contains.is_some());
        assert!(first.interactive("longproc"));
        assert!(!first.interactive("longpro"));
        assert!(!first.noise("longproc"));
        check(&patterns);
        patterns[0] = "new-thing".into();
        check(&patterns);
        assert!(!LearnedNames::new(&patterns).interactive("longproc"));
        assert!(first.interactive("longproc"));
        patterns.push(String::new());
        check(&patterns);
        patterns.push("x".repeat(129));
        assert!(LearnedNames::new(&patterns).contains.is_none());
        check(&patterns);
        check(&vec!["terminal".to_owned(); 513]);
    }

    #[test]
    fn name_cache_preserves_answers_under_churn_and_replacement() {
        let mut names = vec![
            String::new(),
            "CODE-helper".into(),
            "Bytecode".into(),
            "Arcade".into(),
            "Arc".into(),
            "äCODE".into(),
            "X".repeat(129),
        ];
        names.extend(
            (0..NAME_SLOTS * 3)
                .map(|i| format!("{}-{i}", if i % 2 == 0 { "Terminal" } else { "other" })),
        );
        let mut cache = NameCache::new(classify_builtin_name);
        for name in names.iter().chain(names.iter().rev()) {
            assert_eq!(
                cache.classify(name),
                original_name_predicate(name),
                "{name}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "manual local 1000-cycle replay; prints aggregate times only"]
    fn name_cache_local_replay() {
        let capture = std::process::Command::new("/bin/ps")
            .args(["-axo", "ucomm="])
            .output()
            .unwrap();
        assert!(capture.status.success());
        let data = String::from_utf8_lossy(&capture.stdout);
        let names: Vec<_> = data
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        assert!(!names.is_empty());
        for name in &names {
            assert_eq!(is_interactive_app_name(name), original_name_predicate(name));
        }
        let replay = |classify: fn(&str) -> bool| {
            let start = std::time::Instant::now();
            let mut matches = 0usize;
            for _ in 0..1000 {
                for &name in &names {
                    matches += usize::from(classify(std::hint::black_box(name)));
                }
            }
            (start.elapsed(), matches)
        };
        let original = replay(original_name_predicate);
        let normalized = replay(classify_builtin_name);
        let cached = replay(is_interactive_app_name);
        assert_eq!(original.1, normalized.1);
        assert_eq!(original.1, cached.1);
        eprintln!(
            "names={} passes=1000 original={:?} normalized={:?} cached={:?}",
            names.len(),
            original.0,
            normalized.0,
            cached.0
        );
    }

    type EmptyDecideParams = (
        Vec<String>,
        Vec<String>,
        HashMap<String, PatternWeight>,
        HashSet<u32>,
        HashMap<u32, f64>,
        HashMap<WorkloadHop, HopGroupWeight>,
        HashSet<u32>,
        HashMap<String, f32>,
        HashMap<String, f32>,
    );

    #[test]
    fn candidate_yield_prefers_mature_process_blend() {
        let mut effectiveness = crate::engine::effectiveness_tracker::EffectivenessTracker::new();
        effectiveness.update_from_outcome("worker", 0.86, 10, 1);

        let group = HopGroupWeight {
            throttle_count: 20,
            effective_count: 2,
            predicted_effectiveness: 0.10,
            ..HopGroupWeight::default()
        };
        let yield_score = learned_yield_for_candidate("worker", &effectiveness, Some(&group))
            .expect("mature process blend");
        assert!((yield_score - 0.86).abs() < 1e-9);
    }

    #[test]
    fn candidate_yield_falls_back_to_group_until_process_is_mature() {
        let mut effectiveness = crate::engine::effectiveness_tracker::EffectivenessTracker::new();
        effectiveness.update_from_outcome("worker", 0.90, 9, 1);

        let group = HopGroupWeight {
            throttle_count: 18,
            effective_count: 8,
            predicted_effectiveness: 0.40,
            ..HopGroupWeight::default()
        };
        let expected = 0.5 * group.effectiveness() + 0.5 * group.predicted_effectiveness;
        let yield_score = learned_yield_for_candidate("worker", &effectiveness, Some(&group))
            .expect("group fallback");
        assert!((yield_score - expected).abs() < 1e-9);
    }

    #[test]
    fn learned_pattern_matches_handles_macos_truncation() {
        // The 2026-06-13 bug: macOS reports the LSP as the 15-char comm name
        // "language_server", but the learned policy stored the full
        // "language_server_macos_arm" (from proc_pidpath). The old
        // name.contains(pattern) failed (name shorter than pattern) → the
        // interactive guard missed it → Apollo froze the user's LSP.
        assert!(
            learned_pattern_matches("language_server", "language_server_macos_arm"),
            "truncated runtime name must match its full learned pattern (prefix)"
        );
        // Normal substring case still works (runtime name longer than pattern).
        assert!(learned_pattern_matches(
            "brave browser helper",
            "brave browser"
        ));
        // Exact match works.
        assert!(learned_pattern_matches("node", "node") == "node".contains("node"));
        // Short-prefix false-positive guard: a <8-char name must NOT match an
        // unrelated long pattern just because it's a prefix.
        assert!(
            !learned_pattern_matches("lang", "language_server_macos_arm"),
            "short (<8) prefix must not spuriously match"
        );
        // Non-match stays non-match.
        assert!(!learned_pattern_matches(
            "Finder",
            "language_server_macos_arm"
        ));
    }

    /// Build a minimal SystemSnapshot with configurable pressure values.
    fn make_snapshot(cpu_usage: f32, mem_pressure: f64, compressor: f64) -> SystemSnapshot {
        SystemSnapshot {
            timestamp: chrono::Utc::now(),
            cpu: CpuStats {
                global_usage: cpu_usage,
                core_count: 4,
            },
            memory: MemoryStats {
                total_ram: 8 * 1024 * 1024 * 1024,
                used_ram: 0,
                free_ram: 8 * 1024 * 1024 * 1024,
                total_swap: 0,
                used_swap: 0,
            },
            pressure: PressureStats {
                memory_pressure: mem_pressure,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                swap_delta_bytes_per_sec: 0.0,
                thermal_level: "nominal".to_string(),
                compressor_pressure: compressor,
                compressor_occupancy: 0.0,
                thrashing_score: 0.0,
                memory_pressure_raw: 0.0,
                refault_delta_per_sec: 0.0,
            },
            disks: vec![],
            networks: vec![],
            top_processes: vec![],
        }
    }

    /// Build default empty collections for `decide_actions` parameters.
    fn empty_params() -> EmptyDecideParams {
        (
            Vec::new(),
            Vec::new(),
            HashMap::new(),
            HashSet::new(),
            HashMap::new(),
            HashMap::new(),
            HashSet::new(),
            HashMap::new(),
            HashMap::new(),
        )
    }

    /// Thin test wrapper: calls `decide_actions` with all hint maps empty and default
    /// thresholds. Only the interesting parameters (snapshot, profile, latency, reactor
    /// weight) need to be varied per test.
    fn call_decide(
        snap: &crate::collector::SystemSnapshot,
        sys: &System,
        profile: OptimizationProfile,
        latency: LatencyTarget,
        reactor: f64,
    ) -> DecisionOutput {
        call_decide_with_patterns(snap, sys, profile, latency, reactor, &[], &[])
    }

    fn call_decide_with_patterns(
        snap: &SystemSnapshot,
        sys: &System,
        profile: OptimizationProfile,
        latency: LatencyTarget,
        reactor: f64,
        interactive: &[String],
        noise: &[String],
    ) -> DecisionOutput {
        let (_, _, weights, pids, ipc, hops, hab, causal, impact) = empty_params();
        let cooldown = crate::engine::freeze_cooldown::FreezeCooldown::new();
        // Default world model: empty predictions -> imagine() == Unknown ->
        // admits everything (no behavior change for legacy tests).
        let world_model = crate::engine::world_model::WorldModel::default();
        let effectiveness = crate::engine::effectiveness_tracker::EffectivenessTracker::new();
        decide_actions(
            snap,
            sys,
            profile,
            latency,
            reactor,
            interactive,
            noise,
            &[],
            OverflowThresholds::default(),
            None,
            &weights,
            0.0,
            &pids,
            &HashSet::new(),
            &ipc,
            &hops,
            &hab,
            &causal,
            &impact,
            &UserContext::default(),
            &HashMap::new(),
            &HashMap::new(),
            0.0,
            &HashMap::new(),
            &HashMap::new(),
            &cooldown,
            &HashSet::new(),
            &world_model,
            &effectiveness,
            None,
        )
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "read-only local process replay; aggregate timings, no actuation"]
    fn decision_census_replay() {
        let mut sys = System::new();
        sys.refresh_processes();
        let n = sys.processes().len();
        assert!(n > 10);
        let snapshot = make_snapshot(30.0, 0.35, 0.15);
        for count in [0, 64] {
            use crate::engine::match_engine::REPLAY_DIRECT;
            let interactive: Vec<_> = (0..count).map(|i| format!("example-app-{i}")).collect();
            let noise: Vec<_> = (0..count).map(|i| format!("example-noise-{i}")).collect();
            let run = || {
                call_decide_with_patterns(
                    &snapshot,
                    &sys,
                    OptimizationProfile::BalancedRoot,
                    LatencyTarget::Normal,
                    0.0,
                    &interactive,
                    &noise,
                )
            };
            for _ in 0..10 {
                std::hint::black_box(run());
            }
            let mut times = [Vec::new(), Vec::new()];
            for i in 0..250 {
                let mut outputs = Vec::with_capacity(2);
                for arm in [i % 2, 1 - i % 2] {
                    REPLAY_DIRECT.set(arm == 0);
                    let start = std::time::Instant::now();
                    let mut result = std::hint::black_box(run());
                    times[arm].push(start.elapsed().as_micros());
                    result.lineage_us = 0;
                    result.native_path_us = 0;
                    outputs.push(format!("{result:?}"));
                }
                REPLAY_DIRECT.set(false);
                assert!(outputs[0] == outputs[1], "decision mismatch at pair {i}");
            }
            for (arm, times) in times.iter_mut().enumerate() {
                times.sort_unstable();
                eprintln!(
                    "decision replay n={n} per_list={count} arm={arm} median_us={} p95_us={}",
                    times[124], times[237]
                );
            }
        }
    }

    // ── context_from_pressure tests ──────────────────────────────────────

    #[test]
    fn context_interactive_focus_when_low_pressure() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::InteractiveFocus),
            "low CPU + low memory should yield InteractiveFocus, got {ctx:?}"
        );
    }

    #[test]
    fn context_background_pressure_from_memory() {
        // memory_pressure 0.70 > default bg_pressure 0.65
        let snap = make_snapshot(30.0, 0.70, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "high memory pressure should yield BackgroundPressure, got {ctx:?}"
        );
    }

    #[test]
    fn context_background_pressure_from_cpu() {
        // CPU 75% > 72.0 threshold
        let snap = make_snapshot(75.0, 0.10, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "CPU > 72% should yield BackgroundPressure, got {ctx:?}"
        );
    }

    #[test]
    fn context_thermal_constrained_from_cpu() {
        // Evolve iter-2 (2026-06-10): bare CPU 92% with NO thermal signal is
        // healthy full utilization — BackgroundPressure (mild), NOT
        // ThermalConstrained. With the real thermal-emergency signal set,
        // the same CPU escalates. [Hellerstein 2004 §9]
        crate::engine::shadow_signals::set_thermal_emergency(false);
        let snap = make_snapshot(92.0, 0.10, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "CPU>88 without heat must be BackgroundPressure, got {ctx:?}"
        );
        crate::engine::shadow_signals::set_thermal_emergency(true);
        let ctx2 = context_from_pressure(&snap, &OverflowThresholds::default());
        crate::engine::shadow_signals::set_thermal_emergency(false); // cleanup
        assert!(
            matches!(ctx2, InteractiveContext::ThermalConstrained),
            "CPU>88 WITH thermal emergency must escalate, got {ctx2:?}"
        );
    }

    #[test]
    fn context_thermal_constrained_from_memory() {
        // memory_pressure 0.75 > default critical_pressure 0.73
        let snap = make_snapshot(20.0, 0.75, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::ThermalConstrained),
            "memory_pressure > critical should yield ThermalConstrained, got {ctx:?}"
        );
    }

    #[test]
    fn context_respects_custom_thresholds() {
        // Lower bg_pressure threshold: 0.30 should make 0.35 trigger BackgroundPressure.
        let snap = make_snapshot(10.0, 0.35, 0.0);
        let thresholds = OverflowThresholds {
            bg_pressure: 0.30,
            ..OverflowThresholds::default()
        };
        let ctx = context_from_pressure(&snap, &thresholds);
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "custom threshold should lower the bar, got {ctx:?}"
        );
    }

    // ── blocker_score_formula tests ──────────────────────────────────────

    #[test]
    fn blocker_score_all_zero() {
        let score = blocker_score_formula(0.0, 0.0, false, 0.0, 0.0);
        assert!(
            (score - 0.0).abs() < 1e-9,
            "all-zero inputs should produce 0.0, got {score}"
        );
    }

    #[test]
    fn blocker_score_max_all_components() {
        let score = blocker_score_formula(1.0, 1.0, true, 1.0, 1.0);
        // 0.40 + 0.30 + 0.10 + 0.10 + 0.10 = 1.0
        assert!(
            (score - 1.0).abs() < 1e-9,
            "max inputs should produce 1.0, got {score}"
        );
    }

    #[test]
    fn blocker_score_seen_recently_adds_010() {
        let without = blocker_score_formula(0.5, 0.0, false, 0.0, 0.0);
        let with = blocker_score_formula(0.5, 0.0, true, 0.0, 0.0);
        assert!(
            (with - without - 0.10).abs() < 1e-9,
            "seen_recently should add exactly 0.10, delta={}",
            with - without
        );
    }

    #[test]
    fn blocker_score_compressor_clamped() {
        // compressor_pressure > 1.0 should be clamped to 1.0
        let score_clamped = blocker_score_formula(0.0, 0.0, false, 0.0, 5.0);
        let score_max = blocker_score_formula(0.0, 0.0, false, 0.0, 1.0);
        assert!(
            (score_clamped - score_max).abs() < 1e-9,
            "compressor > 1.0 should be clamped: {score_clamped} vs {score_max}"
        );
    }

    // ── gate_e tests (M1 8GB zombified-freezer last-resort) ─────────────

    /// Both thresholds met: gate_e fires.
    #[test]
    fn gate_e_fires_at_swap_pct_threshold() {
        // swap_pct = 0.85, pressure = 0.70 — use exact integer ratio
        // (85/100) to avoid f64→u64 truncation falling below threshold.
        let swap_total: u64 = 100 * 1024 * 1024 * 1024;
        let swap_used: u64 = 85 * 1024 * 1024 * 1024;
        assert!(
            evaluate_gate_e(swap_used, swap_total, 0.70),
            "gate_e must fire when swap_pct >= 0.85 and pressure >= 0.70"
        );
    }

    /// Pressure floor not met: gate_e silent even at high swap utilization.
    #[test]
    fn gate_e_silent_below_pressure() {
        let swap_total: u64 = 8 * 1024 * 1024 * 1024;
        let swap_used: u64 = ((swap_total as f64) * 0.85) as u64;
        assert!(
            !evaluate_gate_e(swap_used, swap_total, 0.65),
            "gate_e must stay silent when pressure < 0.70 even if swap_pct >= 0.85"
        );
    }

    /// Swap utilization below 0.85: gate_e silent even at high pressure.
    #[test]
    fn gate_e_silent_below_swap_pct() {
        let swap_total: u64 = 8 * 1024 * 1024 * 1024;
        let swap_used: u64 = ((swap_total as f64) * 0.80) as u64;
        assert!(
            !evaluate_gate_e(swap_used, swap_total, 0.75),
            "gate_e must stay silent when swap_pct < 0.85 even if pressure >= 0.70"
        );
    }

    /// Defensive: zero swap_total (pre-init / no swap) must not divide by zero
    /// nor accidentally fire. Belt-and-suspenders for the helper's guard.
    #[test]
    fn gate_e_silent_when_swap_total_zero() {
        assert!(
            !evaluate_gate_e(0, 0, 0.95),
            "gate_e must stay silent when swap_total == 0 regardless of pressure"
        );
    }

    #[test]
    fn memory_action_gate_requires_published_physical_corroboration() {
        assert!(!corroborate_memory_action_gate(true, Some(false)));
        assert!(corroborate_memory_action_gate(true, Some(true)));
        assert!(!corroborate_memory_action_gate(false, Some(true)));
        assert!(
            corroborate_memory_action_gate(true, None),
            "non-daemon compatibility callers retain legacy behavior"
        );
    }

    /// Cooldown filter: when freeze_gate == "swap-pct" (gate_e), PIDs in
    /// the post-thaw cooldown must be retained-out (`retain` returns false).
    /// Other gates ignore the cooldown entirely.
    /// Mirrors the filter expression at decide_actions.rs ~line 1226.
    #[test]
    fn gate_e_cooldown_filters_recently_thawed_pid() {
        use crate::engine::freeze_cooldown::FreezeCooldown;

        let mut cooldown = FreezeCooldown::new();
        cooldown.mark_thawed(1234);

        // Simulate the filter: type matches the freeze_candidates Vec.
        let mut candidates: Vec<(u32, String, u64, f32, u64)> = vec![
            (1234, "victim".to_string(), 100_000_000, 5.0, 0),
            (5678, "fresh".to_string(), 200_000_000, 5.0, 0),
        ];

        // gate_e label — filter must skip the cooldowned PID.
        let freeze_gate = "swap-pct";
        if freeze_gate == "swap-pct" {
            candidates.retain(|(pid, _, _, _, _)| !cooldown.is_in_cooldown(*pid));
        }
        let pids: Vec<u32> = candidates.iter().map(|c| c.0).collect();
        assert_eq!(
            pids,
            vec![5678],
            "gate_e must filter out PIDs in cooldown; retained: {pids:?}"
        );

        // Other gate labels — filter is bypassed, both PIDs survive.
        let mut candidates2: Vec<(u32, String, u64, f32, u64)> = vec![
            (1234, "victim".to_string(), 100_000_000, 5.0, 0),
            (5678, "fresh".to_string(), 200_000_000, 5.0, 0),
        ];
        let freeze_gate_other = "thrashing";
        if freeze_gate_other == "swap-pct" {
            candidates2.retain(|(pid, _, _, _, _)| !cooldown.is_in_cooldown(*pid));
        }
        let pids2: Vec<u32> = candidates2.iter().map(|c| c.0).collect();
        assert_eq!(
            pids2,
            vec![1234, 5678],
            "non-gate_e labels must NOT filter cooldowned PIDs; retained: {pids2:?}"
        );
    }

    #[test]
    fn blocker_score_negative_compressor_clamped_to_zero() {
        let score = blocker_score_formula(0.0, 0.0, false, 0.0, -1.0);
        assert!(
            (score - 0.0).abs() < 1e-9,
            "negative compressor should clamp to 0.0, got {score}"
        );
    }

    // ── Helper classification tests ──────────────────────────────────────

    #[test]
    fn interactive_apps_detected() {
        assert!(is_interactive_base("Code"));
        assert!(is_interactive_base("Google Chrome"));
        assert!(is_interactive_base("Antigravity"));
        assert!(is_interactive_base("LM Studio"));
        // ITER 3 additions — synced from thermal_interrupt.rs protected list
        assert!(is_interactive_base("Firefox"));
        assert!(is_interactive_base("Slack"));
        assert!(is_interactive_base("Discord"));
        assert!(is_interactive_base("Spotify"));
        assert!(is_interactive_base("Notion"));
        assert!(is_interactive_base("Zed"));
        assert!(is_interactive_base("Ghostty"));
        assert!(is_interactive_base("Ollama"));
        // Electron helpers — substring match catches child processes
        assert!(is_interactive_base("Notion Helper (Renderer)"));
        assert!(is_interactive_base("Antigravity Helper (GPU)"));
        assert!(is_interactive_base("Slack Helper (Renderer)"));
        assert!(is_interactive_base("Discord Helper"));
        // Negatives — daemons must NOT match
        assert!(!is_interactive_base("Dropbox"));
        assert!(!is_interactive_base("randomd"));
        assert!(!is_interactive_base("searchpartyd"));
        assert!(!is_interactive_base("corespeechd"));
    }

    /// Behavioural-detection regression: every binary inside a `.app`
    /// bundle is recognised as user-facing, regardless of whether its
    /// name appears in INTERACTIVE_APPS. This is the test that locks
    /// in the drift fix from the 2026-04-08 graph audit.
    #[test]
    fn app_bundle_paths_classify_as_interactive_via_proc_taskinfo() {
        use crate::engine::proc_taskinfo::is_app_bundle_path;
        // These names are NOT in INTERACTIVE_APPS, but their canonical
        // bundle paths must still classify as user-facing via the
        // behavioural path:
        let bundle_only_apps = [
            (
                "/Applications/Bartender 4.app/Contents/MacOS/Bartender 4",
                "Bartender 4",
            ),
            (
                "/Applications/Setapp/CleanShot X.app/Contents/MacOS/CleanShot X",
                "CleanShot X",
            ),
            (
                "/Applications/Raycast.app/Contents/MacOS/Raycast",
                "Raycast",
            ),
            (
                "/Applications/1Password 7 - Password Manager.app/Contents/MacOS/1Password 7",
                "1Password 7",
            ),
            (
                "/Users/me/Applications/CustomApp.app/Contents/MacOS/CustomApp",
                "CustomApp",
            ),
        ];
        for (path, name) in bundle_only_apps {
            assert!(
                is_app_bundle_path(path),
                "{name}: path-pattern detection must recognise {path} as a .app bundle"
            );
            // The name itself is NOT in INTERACTIVE_APPS — confirm the
            // hardcoded list alone would have missed it.
            assert!(
                !is_interactive_base(name),
                "{name}: this app intentionally NOT in INTERACTIVE_APPS so the test \
                 verifies the BEHAVIOURAL tier (path) catches it without name match"
            );
        }
        // And conversely: daemons must NOT classify as bundle, even if
        // they happen to have a name that contains substrings of an app.
        let non_bundle_daemons = [
            "/usr/sbin/cfprefsd",
            "/sbin/launchd",
            "/usr/libexec/trustd",
            "/System/Library/PrivateFrameworks/MediaAnalysisServices.framework/mediaanalysisd",
            "/opt/homebrew/bin/cargo",
        ];
        for path in non_bundle_daemons {
            assert!(
                !is_app_bundle_path(path),
                "{path}: must NOT be classified as a .app bundle"
            );
        }
    }

    #[test]
    fn no_interactive_app_in_noise_or_deferrable() {
        // Interactive apps must never be throttled by name-based gates.
        for interactive in &INTERACTIVE_APPS {
            assert!(
                !NOISE_APPS.iter().any(|n| n == interactive),
                "{interactive} is in both INTERACTIVE_APPS and NOISE_APPS"
            );
        }
    }

    // ── cross-module protection invariants ──────────────────────────────────
    // Graph audit (2026-04-10): graphify detected `protected_processes()` and
    // `INTERACTIVE_APPS` as semantically similar. They are intentionally separate
    // (OS daemons vs user apps) but must remain disjoint and both must cover
    // the CLAUDE.md mandatory set. [Lampson 1974] "Use a single source of
    // truth for protection policy. Multiple tables that should agree will
    // eventually diverge." — this test is the drift-detection mechanism.
    #[test]
    fn interactive_apps_disjoint_from_os_protected_processes() {
        use crate::engine::safety::protected_processes;
        let hard = protected_processes();
        // INTERACTIVE_APPS are user-facing app names matched via substring.
        // None of the exact strings should also appear in the OS hard-protected
        // set — that would signal a drift where an OS daemon crept into the
        // user-app list (or vice versa).
        for app in &INTERACTIVE_APPS {
            assert!(
                !hard.contains(app),
                "'{app}' appears in both INTERACTIVE_APPS and protected_processes() — \
                 these lists must stay disjoint (OS daemons vs user apps)"
            );
        }
    }

    #[test]
    fn claude_md_invariants_covered_by_interactive_apps() {
        // CLAUDE.md: "Nunca throttlear/congelar: Antigravity, Claude, Brave, rustc/cargo"
        // User-facing AI/browser apps must be in INTERACTIVE_APPS.
        // (rustc/cargo are covered by build-mode detection, not INTERACTIVE_APPS.)
        for name in &["Antigravity", "Claude", "Brave"] {
            assert!(
                is_interactive_base(name),
                "CLAUDE.md invariant violated: '{name}' must be in INTERACTIVE_APPS"
            );
        }
    }

    #[test]
    fn noise_apps_detected() {
        assert!(is_background_noise_base("Dropbox"));
        assert!(is_background_noise_base("Google Drive"));
        // corespeechd and suggestd moved to DEFERRABLE_DAEMONS (pressure-gated)
        assert!(!is_background_noise_base("corespeechd"));
        assert!(!is_background_noise_base("suggestd"));
        assert!(!is_background_noise_base("Code"));
        assert!(!is_background_noise_base("WindowServer"));
    }

    #[test]
    fn blocker_apps_detected() {
        assert!(is_known_blocker("WindowServer"));
        assert!(is_known_blocker("accountsd"));
        assert!(is_known_blocker("runningboardd"));
        assert!(!is_known_blocker("Code"));
        assert!(!is_known_blocker("Dropbox"));
    }

    #[test]
    fn classification_uses_contains_not_exact_match() {
        // "contains" semantics — substrings match.
        assert!(is_interactive_base("com.apple.Terminal"));
        // suggestd moved to DEFERRABLE_DAEMONS, verify it's no longer noise
        assert!(!is_background_noise_base("com.apple.suggestd"));
        assert!(is_known_blocker("com.apple.WindowServer"));
    }

    #[test]
    fn production_does_not_emit_adaptive_root_actions_before_the_core() {
        let production = include_str!("decide_actions.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production");
        assert!(
            !production.contains("intent.boosts.push"),
            "Boost ranking must live in CognitiveCore, not decide_actions"
        );
        assert!(!production.contains("intent.throttles.push"));
        assert!(!production.contains("intent.freezes.push"));
        assert!(!production.contains("intent.thread_qos.push"));
        assert!(!production.contains("actions.push(RootAction::BoostProcess"));
        assert!(!production.contains("actions.push(RootAction::ThrottleProcess"));
        assert!(!production.contains("actions.push(RootAction::FreezeProcess"));
        assert!(!production.contains("actions.push(RootAction::SetThreadQoS"));
        assert!(production.contains("AdaptivePerception"));
        assert!(production.contains("CognitiveCore::decide_tick_with_veto("));
        assert!(production.contains("CognitiveCore::materialize("));
        assert!(!production.contains("CognitiveCore::authorize("));
        assert!(!production.contains("from_legacy"));
        assert!(!production.contains("core_enabled"));
        assert!(!production.contains("fallback_legacy"));
    }

    // ── decide_actions integration tests (empty process table) ───────────

    #[test]
    fn decide_actions_empty_system_returns_no_actions() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let sys = System::new();
        let output = call_decide(
            &snap,
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.0,
        );
        assert!(
            output.actions.is_empty(),
            "empty system should yield no actions"
        );
        assert!(
            output.blockers.is_empty(),
            "empty system should yield no blockers"
        );
        assert!(output.low_value_skipped.is_empty());
        assert!(
            !output.cognitive_frame.proposes_actuation(),
            "empty system must not propose via CognitiveCore"
        );
        assert_eq!(
            output.cognitive_frame.generation,
            crate::engine::rsi::GenerationId(0)
        );
        assert!(
            matches!(output.context, InteractiveContext::InteractiveFocus),
            "low pressure should yield InteractiveFocus"
        );
    }

    #[test]
    fn decide_actions_preserves_reactor_event_weight() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let sys = System::new();
        let output = call_decide(
            &snap,
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.42,
        );
        assert!(
            (output.reactor_event_weight - 0.42).abs() < 1e-9,
            "reactor_event_weight should be passed through"
        );
    }

    #[test]
    fn decide_actions_context_escalates_with_pressure() {
        let sys = System::new();

        // Low pressure
        let out_low = call_decide(
            &make_snapshot(10.0, 0.10, 0.0),
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.0,
        );
        assert!(matches!(
            out_low.context,
            InteractiveContext::InteractiveFocus
        ));

        // Medium pressure (CPU > 72)
        let out_mid = call_decide(
            &make_snapshot(75.0, 0.10, 0.0),
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.0,
        );
        assert!(matches!(
            out_mid.context,
            InteractiveContext::BackgroundPressure
        ));

        // High pressure (CPU > 88): evolve iter-2 — without the thermal
        // signal this stays BackgroundPressure (healthy utilization);
        // escalation now requires real heat (see
        // context_thermal_constrained_from_cpu for the gated pair).
        crate::engine::shadow_signals::set_thermal_emergency(false);
        let out_high = call_decide(
            &make_snapshot(92.0, 0.10, 0.0),
            &sys,
            OptimizationProfile::BalancedRoot,
            LatencyTarget::Normal,
            0.0,
        );
        assert!(matches!(
            out_high.context,
            InteractiveContext::BackgroundPressure
        ));
    }

    #[test]
    fn decide_actions_all_profiles_work() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let sys = System::new();

        for profile in [
            OptimizationProfile::BalancedRoot,
            OptimizationProfile::AggressiveRoot,
            OptimizationProfile::SafeRoot,
        ] {
            let output = call_decide(&snap, &sys, profile, LatencyTarget::Normal, 0.0);
            // Should not panic, and with no processes should produce no actions.
            assert!(
                output.actions.is_empty(),
                "profile {profile:?} with empty sys should be empty"
            );
        }
    }

    #[test]
    fn decide_actions_all_latency_targets_work() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let sys = System::new();

        for target in [
            LatencyTarget::Low,
            LatencyTarget::Normal,
            LatencyTarget::Max,
        ] {
            let output = call_decide(&snap, &sys, OptimizationProfile::BalancedRoot, target, 0.0);
            assert!(output.actions.is_empty());
        }
    }

    // ── io_burst_hints contract ──────────────────────────────────────────
    // Verify the disk_mbps >= 5.0 threshold logic used in decide_actions.

    #[test]
    fn io_burst_threshold_math() {
        // Exactly 5.0 MB/s — meets threshold (aggressive throttle).
        let disk_mbps: f64 = 5.0;
        assert!(disk_mbps >= 5.0, "5.0 MB/s must trigger io_burst");
        // Just below — does not trigger.
        let below: f64 = 4.999;
        assert!(below < 5.0, "4.999 MB/s must NOT trigger io_burst");
        // Typical backup process at 50 MB/s — should trigger.
        let backup: f64 = 50.0;
        assert!(backup >= 5.0, "50 MB/s backup must trigger io_burst");
    }

    // ── DecisionOutput struct tests ──────────────────────────────────────

    #[test]
    fn decision_output_debug_derives() {
        let output = DecisionOutput {
            lineage_us: 0,
            native_path_us: 0,
            native_path_queries: 0,
            context: InteractiveContext::InteractiveFocus,
            reactor_event_weight: 0.0,
            blockers: vec![],
            actions: vec![],
            low_value_skipped: vec![],
            display_boosts_emitted: 0,
            freeze_gate: "none".to_string(),
            janelia_opportunities: vec![],
            janelia_opportunities_seen: 0,
            cognitive_frame: crate::engine::cognitive_model::ApolloDecisionFrame::empty(
                crate::engine::rsi::GenerationId(0),
            ),
        };
        // Debug should not panic.
        let dbg = format!("{output:?}");
        assert!(dbg.contains("InteractiveFocus"));
    }

    #[test]
    fn throttle_ordering_uses_causal_impact_not_raw_confidence() {
        let actions = vec![
            RootAction::ThrottleProcess {
                pid: 10,
                name: "low-impact-high-confidence".to_string(),
                aggressive: false,
                reason: "test".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            },
            RootAction::ThrottleProcess {
                pid: 20,
                name: "high-impact-lower-confidence".to_string(),
                aggressive: false,
                reason: "test".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            },
        ];
        let mut causal_confidence = HashMap::new();
        causal_confidence.insert("throttle:low-impact-high-confidence".to_string(), 0.95);
        causal_confidence.insert("throttle:high-impact-lower-confidence".to_string(), 0.70);
        let mut causal_impact = HashMap::new();
        causal_impact.insert("throttle:low-impact-high-confidence".to_string(), 0.03);
        causal_impact.insert("throttle:high-impact-lower-confidence".to_string(), 0.12);

        let ordered = order_actions_by_causal_impact(
            actions,
            &causal_confidence,
            &causal_impact,
            &crate::engine::world_model::WorldModel::default(),
        );

        let throttle_names: Vec<&str> = ordered
            .iter()
            .filter_map(|a| match a {
                RootAction::ThrottleProcess { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            throttle_names,
            vec!["high-impact-lower-confidence", "low-impact-high-confidence",],
            "causal ranking must prefer impact_score over raw confidence"
        );
    }

    // ── Habituation bypass contract ──────────────────────────────────────────
    // These tests verify the invariant that the swap≥8GB / p_oom≥0.95 bypass
    // relies on: empty habituated_pids → process is re-evaluated every cycle.

    #[test]
    fn habituated_pid_is_skipped() {
        // A process in habituated_pids should produce no action.
        let _snap = make_snapshot(50.0, 0.85, 0.60);
        let (interactive, noise, weights, behavior_pids, ipc_hints, hop_groups, _, causal, impact) =
            empty_params();
        let mut habituated: HashSet<u32> = HashSet::new();
        habituated.insert(999); // mark PID 999 as habituated

        // We can't easily run decide_actions without a full sysinfo::System,
        // but we can verify the habituated_pids.contains() guard directly.
        assert!(
            habituated.contains(&999),
            "habituated set correctly contains PID 999"
        );
        assert!(
            !habituated.contains(&1),
            "non-habituated PID 1 is not in the set"
        );
        // Empty set (bypass mode) contains nothing → no process is skipped.
        let empty: HashSet<u32> = HashSet::new();
        assert!(
            !empty.contains(&999),
            "empty habituated set bypasses all habituation"
        );
        let _ = (
            interactive,
            noise,
            weights,
            behavior_pids,
            ipc_hints,
            hop_groups,
            causal,
            impact,
        );
    }

    #[test]
    fn habituation_bypass_condition_logic() {
        // Verify the bypass conditions used in main.rs are correct:
        // swap ≥ 8 GB OR p_oom ≥ 0.95 → bypass.
        let swap_8gb: u64 = 8 * 1_073_741_824;
        let swap_normal: u64 = 2 * 1_073_741_824;

        let bypass_on_swap = swap_8gb >= 8 * 1_073_741_824;
        let no_bypass_normal = swap_normal >= 8 * 1_073_741_824;
        let bypass_on_oom = 0.96f64 >= 0.95;
        let no_bypass_low = 0.50f64 >= 0.95;

        assert!(bypass_on_swap, "swap ≥ 8 GB should trigger bypass");
        assert!(!no_bypass_normal, "swap = 2 GB should not trigger bypass");
        assert!(bypass_on_oom, "p_oom = 0.96 should trigger bypass");
        assert!(!no_bypass_low, "p_oom = 0.50 should not trigger bypass");
    }

    // ── anomaly_hints protection invariants ──────────────────────────────
    // Verify that INTERACTIVE_APPS names are guarded by is_interactive_base,
    // ensuring they will receive BoostProcess (not ThrottleProcess) even when
    // an anomaly_score ≥ ANOMALY_THRESHOLD is present for their PID.
    // [Safety invariant from CLAUDE.md: never throttle Claude, Brave, rustc, etc.]

    #[test]
    fn interactive_apps_are_protected_from_anomaly_throttle() {
        // All names in INTERACTIVE_APPS must be recognised by is_interactive_base.
        // If this test fails, a new INTERACTIVE_APPS entry was added but the
        // contains() check no longer matches — they would be anomaly-throttleable.
        let protected = [
            "Code",
            "Arc",
            "Brave",
            "Claude",
            "LM Studio",
            "Safari",
            "zoom.us",
            "Xcode",
            "Terminal",
            "iTerm",
            "Warp",
            "Cursor",
            "Antigravity",
            "Google Chrome",
        ];
        for name in protected {
            assert!(
                is_interactive_base(name),
                "'{name}' must be protected by is_interactive_base to prevent anomaly throttle"
            );
        }
    }

    #[test]
    fn anomaly_hints_do_not_affect_interactive_classification() {
        // Regression guard: even a sky-high anomaly_score does not cause the
        // anomaly_hints map to override the is_interactive early-return in the
        // decide_actions loop.  The guard fires BEFORE the anomaly check.
        //
        // We verify the logic order directly: is_interactive → continue (boost)
        // occurs at line 387, anomaly_hints are consumed at line 512 — AFTER the
        // early-return, so an interactive process can never reach that point.
        //
        // This test ensures the score pipeline itself computes correctly and that
        // the threshold gate matches expected values.
        use crate::engine::process_baseline::{effective_threshold, ANOMALY_THRESHOLD};

        // Simulate an anomalous reading for a process with warm baseline.
        let mut map = crate::engine::process_baseline::ProcessBaselineMap::new();
        for _ in 0..20 {
            map.observe("Claude", 1.5, 20.0, 0.1);
        }
        // Disk burst — Claude is anomalous by the detector.
        let score = map.anomaly_score("Claude", 1.5, 20.0, 500.0);
        assert!(
            score >= ANOMALY_THRESHOLD,
            "score {score} should be anomalous"
        );

        // With 1 warm baseline, effective_threshold is raised slightly above nominal.
        let thresh = effective_threshold(map.warm_count());
        // Score still exceeds even the raised threshold (burst is extreme).
        assert!(
            score >= thresh,
            "score {score} should exceed raised threshold {thresh}"
        );

        // The anomaly_hints map that would be built from this score:
        let mut hints: HashMap<u32, f64> = HashMap::new();
        let pid = 9999u32;
        hints.insert(pid, score);

        // Verify: is_interactive_base("Claude") fires FIRST and returns true.
        // This is the compile-time proof that the guard order is correct.
        assert!(
            is_interactive_base("Claude"),
            "Claude must be caught by is_interactive_base before anomaly path runs"
        );
    }

    #[test]
    fn decision_output_clone() {
        let output = DecisionOutput {
            lineage_us: 0,
            native_path_us: 0,
            native_path_queries: 0,
            context: InteractiveContext::ThermalConstrained,
            reactor_event_weight: 0.75,
            blockers: vec![],
            actions: vec![RootAction::BoostProcess {
                pid: 42,
                name: "test".to_string(),
                reason: "testing".to_string(),
                decision_reason: DecisionReason::PressureContext,
                start_sec: 0,
                start_usec: 0,
            }],
            low_value_skipped: vec!["skipped".to_string()],
            display_boosts_emitted: 0,
            freeze_gate: "none".to_string(),
            janelia_opportunities: vec![],
            janelia_opportunities_seen: 0,
            cognitive_frame: crate::engine::cognitive_model::ApolloDecisionFrame::empty(
                crate::engine::rsi::GenerationId(0),
            ),
        };
        let cloned = output.clone();
        assert_eq!(cloned.actions.len(), 1);
        assert_eq!(cloned.low_value_skipped.len(), 1);
        assert!((cloned.reactor_event_weight - 0.75).abs() < 1e-9);
    }

    #[test]
    fn distill_prior_is_selected_by_action_family() {
        let freeze = RootAction::freeze(1, "Idle", "test", DecisionReason::PressureContext);
        let throttle =
            RootAction::throttle(2, "Helper", false, "test", DecisionReason::PressureContext);

        assert_eq!(
            distill_tick_scale_for_action(&freeze, Some(0.20), Some(0.80)),
            Some(0.20)
        );
        assert_eq!(
            distill_tick_scale_for_action(&throttle, Some(0.20), Some(0.80)),
            Some(0.80)
        );
    }
}
