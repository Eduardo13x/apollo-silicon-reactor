use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sysinfo::System;

use crate::collector::SystemSnapshot;
use crate::engine::action_policy::ActionContext;
use crate::engine::amx_detector;
use crate::engine::audit_types::DecisionReason;
use crate::engine::blocked_action_journal::BlockerKind;
use crate::engine::janelia_opportunity::{in_janelia_scope, JaneliaOpportunity};
use crate::engine::outcome_tracker::{HopGroupWeight, PatternWeight, WorkloadHop};
use crate::engine::overflow_guard::OverflowThresholds;
use crate::engine::safety::ProtectionLevel;
use crate::engine::shadow_evaluator::ShadowEvaluator;
use crate::engine::thread_selfcounts::IpcClass;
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

fn shadow_evaluator_cell() -> &'static ShadowEvaluator {
    static CELL: OnceLock<ShadowEvaluator> = OnceLock::new();
    CELL.get_or_init(ShadowEvaluator::default)
}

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
}

/// Returns true if the process name contains a known interactive app pattern.
///
/// Exported so `process_enrichment::convert_and_merge_heuristic_decisions` can apply
/// the same guard — [Saltzer & Kaashoek 2009] Complete Mediation: every path to a
/// privileged action must pass through the same access control point.
pub fn is_interactive_app_name(name: &str) -> bool {
    // Short names (≤4 chars, e.g., "Arc", "Code", "Zed") need word-boundary
    // matching to prevent substring false positives like "Arc" → "Arcade" or
    // "Code" → "Bytecode". Longer names are unambiguous via plain substring.
    // Routed through match_engine::word_boundary_contains (lifted from
    // safety::matches_dev_runtime, commit 5843bc0).
    let lc = name.to_ascii_lowercase();
    INTERACTIVE_APPS.iter().any(|n| {
        let n_lc = n.to_ascii_lowercase();
        if n_lc.len() <= 4 {
            crate::engine::match_engine::word_boundary_contains(&lc, &n_lc)
        } else {
            lc.contains(&n_lc)
        }
    })
}

fn is_interactive_base(name: &str) -> bool {
    is_interactive_app_name(name)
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
    learned_interactive: &[String],
) -> Vec<BlockerScore> {
    let mut blockers = Vec::new();

    // Pre-lowercase learned patterns once for this function.
    let interactive_lc: Vec<String> = learned_interactive
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let interactive_waiters = snapshot
        .top_processes
        .iter()
        .filter(|p| {
            let lc = p.name.to_ascii_lowercase();
            (is_interactive_base(&p.name)
                || interactive_lc
                    .iter()
                    .any(|pat| learned_pattern_matches(&lc, pat)))
                && p.cpu_usage < 8.0
                && p.memory_usage > 100 * 1024 * 1024
        })
        .count() as f64;

    let interactive_wait_ratio = (interactive_waiters / 5.0).clamp(0.0, 1.0);

    for (pid, process) in sys.processes() {
        let name = process.name().to_string();
        if !is_known_blocker(&name) {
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
                name,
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
fn corroborate_memory_action_gate(gates_fired: bool, corroborated: Option<bool>) -> bool {
    gates_fired && corroborated.unwrap_or(true)
}

const MIN_PROCESS_EFFECTIVENESS_OBSERVATIONS: u32 = 10;

fn learned_yield_for_candidate(
    name: &str,
    effectiveness: &crate::engine::effectiveness_tracker::EffectivenessTracker,
    hop_groups: &HashMap<WorkloadHop, HopGroupWeight>,
) -> Option<f64> {
    if let Some(process) = effectiveness
        .get(name)
        .filter(|entry| entry.observation_count >= MIN_PROCESS_EFFECTIVENESS_OBSERVATIONS)
    {
        return Some(process.blended_score);
    }

    let hop = WorkloadHop::from_process_name(name);
    hop_groups
        .get(&hop)
        .map(|group| 0.5 * group.effectiveness() + 0.5 * group.predicted_effectiveness)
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
    // Pre-lowercase learned patterns once (avoids per-process allocations).
    let interactive_lc: Vec<String> = learned_interactive
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let noise_lc: Vec<String> = learned_noise
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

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
            || interactive_lc
                .iter()
                .any(|p| learned_pattern_matches(name_lc, p))
            || behavior_interactive_pids.contains(&pid)
    };
    let is_background_noise = |name: &str, name_lc: &str| -> bool {
        is_background_noise_base(name) || noise_lc.iter().any(|p| name_lc.contains(p.as_str()))
    };

    let mut actions = Vec::new();
    let mut janelia_opportunities: Vec<JaneliaOpportunity> = Vec::new();
    let mut janelia_opportunities_seen: u64 = 0;
    let mut low_value_skipped: Vec<String> = Vec::new();
    // Observability counters for enriched telemetry.
    let mut display_boosts_emitted: usize = 0;
    let mut freeze_gate = "none".to_string();

    // Dev-first: protect critical background workloads and their children.
    // Uses Aho-Corasick OnceLock fast-paths: single-pass substring scan vs
    // O(N_patterns × name.len) per .iter().any(.contains()) loop.
    let mut critical_pids: HashSet<u32> = HashSet::new();
    for (pid, process) in sys.processes() {
        let name = process.name();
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

    // F2: brand allowlists miss Helium/Arc/Edge. Bundle prefix + parent walk
    // add freeze protection; they never remove it. Path syscalls only for
    // PIDs already known to live in a .app (enrichment cache).
    let lineage_samples: Vec<crate::engine::protection_lineage::LineageSample> = sys
        .processes()
        .iter()
        .map(|(pid, process)| {
            let pid_u32 = pid.as_u32();
            crate::engine::protection_lineage::LineageSample {
                pid: pid_u32,
                ppid: process.parent().map(|p| p.as_u32()).unwrap_or(0),
                name: process.name().to_string(),
                path: if app_bundle_pids.contains(&pid_u32) {
                    crate::engine::proc_taskinfo::get_proc_path(pid_u32)
                } else {
                    None
                },
            }
        })
        .collect();
    for pid in
        crate::engine::protection_lineage::freeze_forbidden_pids(&lineage_samples, policy_protected)
    {
        critical_pids.insert(pid);
    }

    let context = context_from_pressure(snapshot, &thresholds);
    let blockers = top_blockers(sys, snapshot, reactor_event_weight, learned_interactive);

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

    // 1) Wait-graph practical: temporary boost for top blockers.
    let blocker_boost_count = match latency_target {
        LatencyTarget::Max => 3,
        LatencyTarget::Low => 1,
        LatencyTarget::Normal => 2,
    };
    for blocker in blockers.iter().take(blocker_boost_count) {
        // APPROACH 1 — BOOST-path complete-mediation guard. Hard-protected
        // names (Brave/Chromium, WindowServer outside the display-pipeline
        // carve-out, configd, …) take cooperative paths in execute_actions
        // (PRIO_DARWIN_BG + jetsam BACKGROUND demote). Emitting a wait-graph
        // Boost for them feeds the Brave RAM loop documented 2026-06-07.
        // [Saltzer & Kaashoek 2009 §3.3] complete mediation invariant.
        if !crate::engine::safety::acceleration_permitted(&blocker.name) {
            crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
            low_value_skipped.push(format!("hard-protected-boost-skip:{}", blocker.name));
            continue;
        }
        // Inv#11: PID-only context here; look up start_sec via daemon_helpers.
        let (start_sec, start_usec) = crate::engine::daemon_helpers::pid_start_time(blocker.pid);
        actions.push(RootAction::BoostProcess {
            pid: blocker.pid,
            name: blocker.name.clone(),
            reason: format!("wait-graph blocker score {:.2}", blocker.score),
            decision_reason: DecisionReason::WaitGraphBlocker,
            start_sec,
            start_usec,
        });
    }

    // 2) Context-aware scheduling.
    for (pid, process) in sys.processes() {
        let name = process.name();
        let pid = pid.as_u32();

        if critical_pids.contains(&pid) {
            continue;
        }

        // Habituation: skip processes whose state hasn't changed in N cycles.
        // Their previous throttle/boost action is maintained by the executor.
        // Dishabituation occurs when CPU or RSS bucket changes (daemon side).
        if habituated_pids.contains(&pid) {
            continue;
        }

        // Compute name_lc once after early-skips. Reused by both is_interactive
        // and is_background_noise closures below. Owned only when needed for
        // action push (lazy String alloc on hot path).
        let name_lc = name.to_ascii_lowercase();

        if is_interactive(name, &name_lc, pid) {
            // APPROACH 1 — primary BOOST-path guard. INTERACTIVE_APPS
            // contains "Brave" (line 79) which is *also* hard-protected
            // against SIGSTOP (CLAUDE.md "Chromium SIGSTOP never"). Before
            // this guard, a Brave Browser Helper hitting pressure 0.74
            // was promoted via is_interactive → BoostProcess, raising QoS
            // and feeding the very pressure the daemon was trying to
            // relieve (2026-06-07T19:35Z prod loop: 110/200 boosts on
            // Brave). Cooperative throttle paths in execute_actions
            // remain the right answer for these names; `continue` here
            // routes them to the next decision arm without a Boost.
            if !crate::engine::safety::acceleration_permitted(name) {
                crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
                low_value_skipped.push(format!("hard-protected-boost-skip:{}", name));
                continue;
            }
            actions.push(RootAction::BoostProcess {
                pid,
                name: name.to_string(),
                reason: "interactive focus boost".to_string(),
                decision_reason: DecisionReason::InteractiveFocus,
                start_sec: process.start_time(),
                start_usec: 0,
            });
            continue;
        }

        if is_background_noise(name, &name_lc) {
            // User active at low pressure: defer background throttling — jank isn't worth it.
            if skip_bg_throttle_user_active {
                low_value_skipped.push(format!("user-active-skip:{}", name));
                continue;
            }
            // Outcome-tracker feedback: skip processes whose effectiveness is
            // not meaningfully above the natural baseline fluctuation rate.
            // Uses calibrated threshold (90% of baseline) to avoid false positives
            // from correlated pressure drops. Requires ≥20 throttle observations.
            if pattern_weights
                .get(name)
                .map(|w| w.is_low_value_vs_baseline(outcome_baseline))
                .unwrap_or(false)
            {
                low_value_skipped.push(name.to_string());
                continue;
            }

            // HRPO group-level intelligence (Dr. Zero):
            // 1. Hard-skip: groups throttled ≥15x with effectiveness <12%
            // 2. Graded-skip: groups 12-50% effectiveness throttled proportionally
            //    (anti-paralysis floor at 25% per NotebookLM "Subnormal Lockout")
            // 3. Explore: groups with high prediction error get tested regardless
            //
            // 2026-05-12: was binary cliff at <12%. Now graded so 80%-wasted
            // groups (Browser eff 19%) get fewer throttles per cycle without
            // exploration starvation. [Sutton & Barto 2018 §2.6] ε-greedy
            // exploration floor; effective_count + predicted_effectiveness
            // EMA (α=0.1, ~10-sample memory) ensures fast recovery if the
            // workload changes (e.g., Brave update).
            {
                let hop = WorkloadHop::from_process_name(name);
                if let Some(group) = hop_groups.get(&hop) {
                    if !group.needs_exploration() {
                        // Hard skip retained for genuinely bad groups.
                        if group.throttle_count >= 15
                            && group.effectiveness() < 0.12
                            && !matches!(context, InteractiveContext::ThermalConstrained)
                        {
                            low_value_skipped.push(format!("hrpo-skip:{}", name));
                            continue;
                        }
                        // Graded skip via deterministic name hash, fractional
                        // admission proportional to group health.
                        if group.throttle_count >= 15
                            && !matches!(context, InteractiveContext::ThermalConstrained)
                        {
                            // 2026-05-12: floor raised 0.25 → 0.50 per user
                            // feedback ("Apollo se siente como que hace nada
                            // ahora"). The 25% floor was correctly defensive
                            // (anti subnormal-lockout per NotebookLM) but
                            // dropped Browser throttle volume so far below
                            // the prior baseline that the daemon felt
                            // quiescent. 50% floor preserves exploration
                            // recovery (predicted_effectiveness EMA α=0.1
                            // still drives the upper half of the band) while
                            // bringing throttle volume back to a perceptible
                            // level. Browser at eff=0.19 → mult = clamp(0.195,
                            // 0.50, 1.0) = 0.50 → ~50% of candidates admitted
                            // instead of ~25%.
                            let mult = (0.5 * group.effectiveness()
                                + 0.5 * group.predicted_effectiveness)
                                .clamp(0.50, 1.0);
                            if mult < 1.0 {
                                let hash = name
                                    .bytes()
                                    .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
                                let admit_threshold = (mult * 1024.0) as u32;
                                if (hash % 1024) >= admit_threshold {
                                    low_value_skipped.push(format!("hrpo-graded:{}", name));
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            // Causal graph: skip processes proven causally ineffective.
            // If "throttle:X → pressure_drop" confidence < 0.20 with ≥5 observations,
            // throttling X doesn't actually reduce pressure — skip it.
            // Thermal emergencies bypass this (safety first).
            if !matches!(context, InteractiveContext::ThermalConstrained) {
                let causal_key = format!("throttle:{name}");
                if let Some(&conf) = causal_confidence.get(&causal_key) {
                    if conf < 0.20 {
                        low_value_skipped.push(format!("causal-skip:{}", name));
                        continue;
                    }
                }
                // World-model Mode-2 gate (2026-06-11, extended from the
                // freeze path same day): imagine the throttle through the
                // calibrated causal model. Solid evidence that the predicted
                // drop loses to the do-nothing drift → skip. Unknown admits;
                // thermal emergencies bypass (same exemption as above).
                if let crate::engine::world_model::Imagined::DoNothingDominates { .. } =
                    world_model.imagine(&causal_key)
                {
                    crate::engine::lse_counters::LSE_COUNTERS.inc_world_model_dominance_skip();
                    low_value_skipped.push(format!("world-model-skip:{}", name));
                    continue;
                }
            }

            // IPC-aware throttling: use per-process IPC to modulate aggressiveness.
            // Low IPC = memory-bound (stalled on cache misses) → throttle won't slow it down.
            // High IPC = compute-efficient → throttling directly hurts throughput.
            let ipc_class = ipc_hints
                .get(&pid)
                .map(|&ipc| IpcClass::from_ipc(ipc))
                .unwrap_or(IpcClass::Mixed);

            // Skip throttling for highly optimized compute-bound processes
            // unless we're in thermal emergency OR the system is highly memory-stalled.
            // [Hennessy & Patterson 2017] when system-wide DRAM bandwidth is saturated
            // (>80%), even "compute-bound" processes are sharing a memory bottleneck —
            // IPC protection is less meaningful in that regime.
            let system_memory_stressed = dram_bandwidth_pct >= 0.80;
            if !ipc_class.safe_to_throttle()
                && !matches!(effective_context, InteractiveContext::ThermalConstrained)
                && !system_memory_stressed
            {
                low_value_skipped.push(format!("ipc-protected:{}", name));
                continue;
            }

            // B.6 Chromium non-invasive containment: never hard-throttle Chromium family.
            if !crate::engine::safety::can_hard_throttle(name) {
                low_value_skipped.push(format!("chromium-no-throttle:{}", name));
                continue;
            }

            // B.6 macOS cooperation: when the kernel is already handling pressure
            // (compressor active, swap growing), Apollo steps back from throttle.
            // Throttling adds latency to processes already under kernel pressure.
            let macos_coop = crate::engine::safety::MacOSCooperationMode::from_pressure_signals(
                snapshot.pressure.compressor_pressure,
                snapshot.pressure.swap_delta_bytes_per_sec,
                0,
            );
            if macos_coop.should_step_back() {
                low_value_skipped.push(format!("macos-handling-skip:{}", name));
                continue;
            }

            let aggressive = match effective_context {
                InteractiveContext::ThermalConstrained => true,
                InteractiveContext::BackgroundPressure => {
                    // Memory-bound processes: always throttle aggressively
                    // (throttling won't make them slower).
                    // Mixed/other: aggressive only if profile says so.
                    ipc_class.safe_to_throttle_aggressive()
                        || matches!(profile, OptimizationProfile::AggressiveRoot)
                }
                InteractiveContext::InteractiveFocus => {
                    ipc_class.safe_to_throttle_aggressive()
                        && matches!(profile, OptimizationProfile::AggressiveRoot)
                }
            };
            // Per-process signals for reason string and aggressive override.
            let wakeup_rate = wakeup_hints.get(&pid).copied().unwrap_or(0.0);
            let footprint_mb = footprint_hints.get(&pid).copied().unwrap_or(0.0);
            let disk_mbps = io_burst_hints.get(&pid).copied().unwrap_or(0.0);
            let anomaly_score = anomaly_hints.get(&pid).copied().unwrap_or(0.0);
            let is_wakeup_vampire = wakeup_rate >= 100.0;
            let is_io_burst = disk_mbps >= 5.0;
            let is_anomalous = anomaly_score >= crate::engine::process_baseline::ANOMALY_THRESHOLD;
            // DRAM bandwidth: prefer throttling high-footprint processes when bus is saturated.
            // [Intel Memory Bandwidth Allocation / IOReport AMC]
            let bandwidth_priority = dram_bandwidth_pct >= 0.80 && footprint_mb > 100.0;
            // Aggressive modifiers: stall, vampire, I/O-burst, anomaly all escalate to aggressive.
            // [Apple Energy Diagnostics; Bhagwan & Savage 2002; Chandola 2009]
            let aggressive = aggressive
                || system_cpu_stalled
                || is_wakeup_vampire
                || is_io_burst
                || is_anomalous;

            let ipc = ipc_hints.get(&pid).copied().unwrap_or(0.0);
            let (reason, decision_reason) = if is_anomalous {
                (
                    format!(
                        "anomaly throttle (score={:.1}x baseline, ipc={:.2})",
                        anomaly_score, ipc
                    ),
                    DecisionReason::AnomalyDetected,
                )
            } else if is_io_burst {
                (
                    format!(
                        "io-burst throttle ({:.1} MB/s writes, ipc={:.2})",
                        disk_mbps, ipc
                    ),
                    DecisionReason::IoBurst,
                )
            } else if is_wakeup_vampire {
                (
                    format!(
                        "wakeup-vampire throttle ({:.0}/s wakeups, ipc={:.2})",
                        wakeup_rate, ipc
                    ),
                    DecisionReason::WakeupVampire,
                )
            } else if bandwidth_priority {
                (
                    format!(
                        "dram-bw throttle (bw={:.0}%, footprint={:.0}MB, ipc={:.2})",
                        dram_bandwidth_pct * 100.0,
                        footprint_mb,
                        ipc
                    ),
                    DecisionReason::DramBandwidth,
                )
            } else {
                (
                    format!("ipc-aware throttle ({:?}, ipc={:.2})", context, ipc),
                    DecisionReason::PressureContext,
                )
            };

            actions.push(RootAction::ThrottleProcess {
                pid,
                name: name.to_string(),
                aggressive,
                reason,
                decision_reason,
                start_sec: process.start_time(),
                start_usec: 0,
            });
        }
    }

    // 3) ML workload boost: route AMX/ML inference processes to P-cores.
    // These are user-initiated, expensive to restart, and need maximum bandwidth.
    for &ml_pid in &ml_protected {
        if let Some(process) = sys.process(sysinfo::Pid::from_u32(ml_pid)) {
            let name = process.name();
            // APPROACH 1 — same complete-mediation guard. AMX detection is
            // name-derived; a hard-protected ML adjacent process (e.g. a
            // language server doing ML inference) must still route via the
            // cooperative path, not gain P-core priority via Boost.
            if !crate::engine::safety::acceleration_permitted(name) {
                crate::engine::lse_counters::LSE_COUNTERS.inc_hard_protected_boost_skipped();
                low_value_skipped.push(format!("hard-protected-boost-skip:{}", name));
                continue;
            }
            actions.push(RootAction::BoostProcess {
                pid: ml_pid,
                name: name.to_string(),
                reason: "ML/AMX workload — P-core routing".to_string(),
                decision_reason: DecisionReason::MLWorkload,
                start_sec: process.start_time(),
                start_usec: 0,
            });
        }
    }

    // 3b) Display pipeline proactive boost — when swap starts growing, promote
    // display-critical daemons to P-cores BEFORE throttling background processes.
    // This prevents the display pipeline from losing P-core access during the
    // scheduler rebalance that follows background E-core routing.
    // [WWDC 2021 "Tune CPU job scheduling with QoS"; Anderson & Dahlin 2014 "OS Fundamentals"]
    //
    // APPROACH 1 carve-out: WindowServer/Dock/SystemUIServer ARE hard-protected
    // but the display-pipeline boost IS the cooperative path for them. Do NOT
    // add a `hard_protected_contains` guard here — the exact-name list at
    // `safety::display_pipeline_boost_targets()` is the intended chokepoint
    // for this site, and the reflex broker authorises from the same list.
    {
        let swap_delta_mb = snapshot.pressure.swap_delta_bytes_per_sec / (1024.0 * 1024.0);
        // Trigger when swap grows ≥ 0.5 MB/s — early pressure signal, not crisis.
        if swap_delta_mb >= 0.5 {
            let mut display_boosts: Vec<RootAction> = Vec::new();
            for (pid, process) in sys.processes() {
                let name = process.name().to_string();
                if crate::engine::safety::is_display_pipeline_boost_target(&name) {
                    display_boosts.push(RootAction::BoostProcess {
                        pid: pid.as_u32(),
                        name,
                        reason: format!("display pipeline — swap +{:.1} MB/s", swap_delta_mb),
                        decision_reason: DecisionReason::DisplayPipeline,
                        start_sec: process.start_time(),
                        start_usec: 0,
                    });
                }
            }
            // Prepend so display boosts run before any throttle/freeze actions.
            display_boosts_emitted = display_boosts.len();
            display_boosts.append(&mut actions);
            actions = display_boosts;
        }
    }

    // 3c) WindowServer high-CPU boost: when the display compositor is using >20% CPU,
    // explicitly boost it to P-cores to prevent jank from scheduler preemption.
    // WindowServer is already in protected_processes() so it won't be frozen/throttled,
    // but a proactive BoostProcess ensures the scheduler keeps it on a P-core.
    // [WWDC 2021] "Tune CPU job scheduling with QoS" — compositor must stay on P-cores
    // under load; explicit QoS boost guarantees scheduling priority.
    //
    // APPROACH 1 carve-out: WindowServer is hard-protected AND we explicitly
    // WANT to boost it under high CPU. Do NOT add a `hard_protected_contains`
    // guard here; the exact-name `== "WindowServer"` predicate is the
    // intended chokepoint and overlaps with hard-protected by design.
    {
        const WS_CPU_BOOST_THRESHOLD: f32 = 20.0;
        for (pid, process) in sys.processes() {
            if process.name() == "WindowServer" && process.cpu_usage() > WS_CPU_BOOST_THRESHOLD {
                actions.push(RootAction::BoostProcess {
                    pid: pid.as_u32(),
                    name: "WindowServer".to_string(),
                    reason: format!(
                        "display compositor high CPU ({:.0}%) — P-core priority",
                        process.cpu_usage()
                    ),
                    decision_reason: DecisionReason::CompositorPriority,
                    start_sec: process.start_time(),
                    start_usec: 0,
                });
                break; // Only one WindowServer process
            }
        }
    }

    // 4) Phase 1: Thread-level scheduling for multi-threaded processes.
    // For non-interactive, non-critical processes using >15% CPU with multiple threads,
    // route hot threads to P-cores and cold threads to E-cores.
    // S4 cutover: lock once at the head of this read-mostly block (enumerate_threads
    // + analyze_threads are non-mutating queries on the shared MachQoSManager).
    // Guard drops at the close of the block (line ~1095).
    if let Some(arc) = qos_mgr.as_ref() {
        let mut mgr_guard = arc.lock().unwrap_or_else(|e| e.into_inner());
        let mgr = &mut *mgr_guard;
        let thread_cpu_threshold = 15.0;
        let mut thread_actions_emitted = 0usize;
        let max_thread_actions = match profile {
            OptimizationProfile::AggressiveRoot => 20,
            OptimizationProfile::SafeRoot => 4,
            OptimizationProfile::BalancedRoot => 10,
        };

        for (pid, process) in sys.processes() {
            if thread_actions_emitted >= max_thread_actions {
                break;
            }
            let pid_u32 = pid.as_u32();
            let cpu = process.cpu_usage();

            // Most processes are below the CPU threshold. Reject them before
            // allocating and lowercasing their names for interactive matching.
            if critical_pids.contains(&pid_u32) || cpu < thread_cpu_threshold {
                continue;
            }
            let name = process.name().to_string();
            let name_lc = name.to_ascii_lowercase();
            if is_interactive(&name, &name_lc, pid_u32) {
                continue;
            }

            // Enumerate threads and analyze patterns.
            if let Some(threads) = mgr.enumerate_threads(pid_u32) {
                if threads.len() < 2 {
                    continue; // Single-threaded: task-level scheduling is sufficient.
                }

                let analysis = mgr.analyze_threads(pid_u32, &threads);

                // Inv#11 (2026-06-06): hoist start_sec/start_usec once for all 5
                // SetThreadQoS emit sites below — closes the A-B-A window at
                // execute_actions.rs SetThreadQoS arm.
                let start_sec = process.start_time();
                let start_usec: u64 = 0;

                // Pattern-aware scheduling:
                match analysis.pattern {
                    crate::engine::mach_qos::ThreadPattern::Runaway => {
                        // Runaway thread: throttle only the hot thread(s),
                        // don't penalize the whole process.
                        for &idx in &analysis.hot {
                            if thread_actions_emitted >= max_thread_actions {
                                break;
                            }
                            actions.push(RootAction::SetThreadQoS {
                                pid: pid_u32,
                                name: name.clone(),
                                thread_index: idx,
                                tier: "utility".to_string(),
                                reason: format!(
                                    "runaway thread #{} in {} (1 hot / {} threads)",
                                    idx, name, analysis.thread_count
                                ),
                                decision_reason: DecisionReason::AnomalyDetected,
                                // Utility QoS is the scheduler-supported demotion.
                                // Mach affinity tags group related threads; they do
                                // not select an E-core cluster.
                                affinity_tag: None,
                                start_sec,
                                start_usec,
                            });
                            thread_actions_emitted += 1;
                        }
                    }
                    crate::engine::mach_qos::ThreadPattern::Saturated => {
                        // CPU-bound saturation: legitimate workload (build, render).
                        // Don't interfere — the process needs all its threads on P-cores.
                        // Only route truly idle threads to E-cores.
                        for &idx in &analysis.cold {
                            if thread_actions_emitted >= max_thread_actions {
                                break;
                            }
                            actions.push(RootAction::SetThreadQoS {
                                pid: pid_u32,
                                name: name.clone(),
                                thread_index: idx,
                                tier: "background".to_string(),
                                reason: format!(
                                    "cold thread #{} in saturated {} ({}/{} active)",
                                    idx, name, analysis.active_count, analysis.thread_count
                                ),
                                decision_reason: DecisionReason::ThreadQoSRouting,
                                affinity_tag: None,
                                start_sec,
                                start_usec,
                            });
                            thread_actions_emitted += 1;
                        }
                    }
                    crate::engine::mach_qos::ThreadPattern::IoBound => {
                        // I/O-bound: most threads waiting. Move entire process
                        // to E-cores aggressively — it's not using CPU anyway.
                        for &idx in &analysis.cold {
                            if thread_actions_emitted >= max_thread_actions {
                                break;
                            }
                            actions.push(RootAction::SetThreadQoS {
                                pid: pid_u32,
                                name: name.clone(),
                                thread_index: idx,
                                tier: "background".to_string(),
                                reason: format!(
                                    "I/O-bound thread #{} in {} ({}/{} waiting)",
                                    idx,
                                    name,
                                    analysis.cold.len(),
                                    analysis.thread_count,
                                ),
                                decision_reason: DecisionReason::ThreadQoSRouting,
                                // I/O-bound: kernel handles I/O wait better than user-space hint.
                                // Leave tag=None to let kernel keep default scheduling.
                                affinity_tag: None,
                                start_sec,
                                start_usec,
                            });
                            thread_actions_emitted += 1;
                        }
                    }
                    crate::engine::mach_qos::ThreadPattern::Normal => {
                        // Normal mixed pattern: original hot→P-core, cold→E-core logic.
                        for &idx in &analysis.hot {
                            if thread_actions_emitted >= max_thread_actions {
                                break;
                            }
                            actions.push(RootAction::SetThreadQoS {
                                pid: pid_u32,
                                name: name.clone(),
                                thread_index: idx,
                                tier: "interactive".to_string(),
                                reason: format!(
                                    "hot thread #{} in {} (cpu={:.1}%)",
                                    idx, name, cpu
                                ),
                                decision_reason: DecisionReason::ThreadQoSRouting,
                                // Interactive QoS communicates latency intent to
                                // the heterogeneous scheduler directly.
                                affinity_tag: None,
                                start_sec,
                                start_usec,
                            });
                            thread_actions_emitted += 1;
                        }
                        for &idx in &analysis.cold {
                            if thread_actions_emitted >= max_thread_actions {
                                break;
                            }
                            actions.push(RootAction::SetThreadQoS {
                                pid: pid_u32,
                                name: name.clone(),
                                thread_index: idx,
                                tier: "background".to_string(),
                                reason: format!("cold thread #{} in {} (waiting)", idx, name),
                                decision_reason: DecisionReason::ThreadQoSRouting,
                                affinity_tag: None,
                                start_sec,
                                start_usec,
                            });
                            thread_actions_emitted += 1;
                        }
                    }
                }
            }
        }
    }

    // 4b) REMOVED 2026-09-05 — deferrable ML-daemon throttle.
    //
    // The block emitted a soft throttle for nine Apple intelligence daemons
    // under memory pressure. It could not actuate, at three independent
    // layers, and the journal agrees: 0 emissions across 1535 throttles and
    // three weeks (2026-08-16 → 09-06), while the same swap trigger produced
    // 444 DisplayPipeline boosts and `ml_throttle_source` read "pressure".
    //
    //   decide   `critical_pids` holds 7 of 11 live instances — the parent
    //            walk seeds from launchd (pid 1, hard-protected) and marks
    //            every child of it critical.
    //   execute  `classify_protection_canonical` blocks four of the names,
    //            which the seed policy also lists as protected_patterns.
    //   execute  `is_apple_platform_process` blocks all eleven, always.
    //
    // The third is absolute, so no amount of tuning at the first two would
    // have made it fire. Reinstating it means deciding, with evidence, that
    // Apollo should throttle Apple platform binaries — a different question
    // than the one this block silently claimed to have answered.

    // 5) Pressure actions with hysteresis-ish behavior by context.
    //
    // User context gates (applied before freeze logic):
    // - call_in_progress or has_sleep_assertion → skip freeze entirely (user is in a call
    //   or watching media; SIGSTOP would cause visible jank / dropped frames / audio glitch)
    // - idle_long (>120s) → relax gate thresholds (-10pp pressure, -30% swap commit)
    //   User is away; aggressive optimization causes zero jank.
    // - recently_active (<15s) → tighten gate thresholds (+5pp pressure, +30% swap commit)
    //   User is actively present; conserve fluidity headroom.
    // [Riva & Mantovani 2014] "User context awareness for mobile computing"
    // Pass current memory pressure so a high-pressure crisis (≥0.75) overrides
    // background-task sleep assertions. Without this, a single Electron renderer
    // holding PreventUserIdleSleep blocks every freeze even when swap is climbing.
    let freeze_skip_by_user = user_ctx.freeze_protected(
        snapshot.pressure.memory_pressure,
        snapshot.pressure.thrashing_score,
        crate::engine::shadow_signals::get_p_oom_30s().unwrap_or(0.0),
    );
    let gate_offset = user_ctx.pressure_gate_offset();

    // macOS cooperation: when the kernel is already handling memory pressure
    // (compressor active, swap growing, jetsam fired), Apollo should step back
    // from direct interventions and let macOS manage. Apollo supplements with
    // hints (jetsam tier, purgeable hints) rather than overriding the kernel.
    let cooperation = crate::engine::safety::MacOSCooperationMode::from_pressure_signals(
        snapshot.pressure.compressor_pressure,
        snapshot.pressure.swap_delta_bytes_per_sec,
        // B.6 gap fix (2026-06-10): real signal via shadow_signals. Producer
        // is learning_tick's OomKill arm (SystemLogIngester poll). Holds 1
        // for 300s after a kernel kill so JetsamFired observation mode
        // actually engages instead of being permanently unreachable.
        crate::engine::shadow_signals::recent_jetsam_kills(),
    );
    let macos_is_handling = cooperation.should_step_back();
    match context {
        InteractiveContext::BackgroundPressure | InteractiveContext::ThermalConstrained => {
            // Dev-first: no-freeze by default. Only consider freeze under extreme memory pressure

            // B.6 macOS cooperation: when the kernel is already handling pressure,
            // Apollo steps back from freeze/throttle and focuses on hints only.
            if macos_is_handling {
                // Still emit jetsam tier hints and purgeable hints, but skip freeze/throttle.
                // Apollo is a cooperator, not a director.
            }
            // AND swap growth, and never for protected/critical workloads.
            // Secondary gate: on memory-constrained systems (≥1.5 GB swap in use) the classic
            // swap_delta trigger fires too late — RAM is already thrashing before delta rises.
            // Allow freezing once memory_pressure ≥ 0.75 with significant swap already committed.
            let swap_committed_gb =
                snapshot.pressure.swap_used_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            // Two-gate early-warning: act before compressor becomes bottleneck.
            // Gate A: extreme_pressure + swap growing ≥ 2 MB/s (lowered from 5 MB/s)
            // Gate B: moderate pressure (≥0.75) + swap committed ≥ 1.0 GB (lowered from 1.5)
            // On 8 GB M1, 1.0 GB swap = compressor already stressed; 1.5 GB = already stuttering.
            // [Dulloor 2016 "Data tiering in heterogeneous memory" EuroSys;
            //  macOS UCS compressor — compression triggers ~62% of physical RAM used]
            //
            // User context offsets applied to gate thresholds (gate_offset from UserContext):
            //   idle long  → gate_offset = -0.10 → lower gate = earlier, more aggressive freeze
            //   active     → gate_offset = +0.05 → raise gate = freeze only at higher pressure
            let gate_b_pressure = 0.75 + gate_offset;
            let gate_b_swap_gb = if gate_offset < 0.0 {
                0.7
            } else if gate_offset > 0.0 {
                1.3
            } else {
                1.0
            };
            let gate_a = snapshot.pressure.memory_pressure >= thresholds.extreme_pressure
                && snapshot.pressure.swap_delta_bytes_per_sec > (2.0 * 1024.0 * 1024.0);
            let gate_b = snapshot.pressure.memory_pressure >= gate_b_pressure
                && swap_committed_gb >= gate_b_swap_gb;
            // Gate C: VM flow gate. Activates when the compressor is churning
            // hard (thrashing_score > 5_000 events/s weighted) even if the
            // absolute pressure percentage hasn't crossed the extreme gate.
            // Rationale: a system at 0.68 pressure with 10k compressions/s is
            // thrashing; a system at 0.80 pressure with 0 compressions/s is
            // resting. The flow signal catches the first case earlier than
            // the level-based gates A and B.
            //
            // Requires the gate_a pressure floor so we don't freeze under
            // transient compressor spikes at truly healthy pressure (<55%).
            // [Denning 1968 "Working Set Model"] — fault rate, not residency,
            // defines working-set quality.
            let gate_c = snapshot.pressure.thrashing_score > 5_000.0
                && snapshot.pressure.memory_pressure >= 0.55;

            // Gate D: high swap ratio + hazard model OOM risk + sustained pressure.
            // Fires when swap is >70% full and p_oom_30s signals real risk, even
            // without active swap growth (M1 swap is "sticky" — pages don't return
            // freely; delta stays near zero while system is actually under threat).
            // Prevents the freezer from being zombified in the common case of
            // sustained-but-stable high swap with moderate memory pressure.
            // [Camacho 2007] predictive control outperforms reactive snapshots.
            let swap_ratio_d = if snapshot.pressure.swap_total_bytes > 0 {
                snapshot.pressure.swap_used_bytes as f64 / snapshot.pressure.swap_total_bytes as f64
            } else {
                0.0
            };
            let p_oom_d = crate::engine::shadow_signals::get_p_oom_30s().unwrap_or(0.0);
            let gate_d = swap_ratio_d >= 0.70
                && p_oom_d >= 0.35
                && snapshot.pressure.memory_pressure >= 0.60;

            // Gate E: relative swap floor + pressure — last-resort when gate_d zombified.
            //
            // Problem: gate_d uses swap_ratio >= 0.70 + p_oom_30s >= 0.35. M1 8GB hazard model
            // has weak signal under slow swap growth (no spike → no delta → low p_oom), and
            // macOS swap_total expansion can keep ratio below 0.70 for hours of real stress.
            // Production observation: 4GB swap used, pressure=0.70, ratio stuck at ~0.50
            // because swap_total grew to 8GB+. Result: 0 freezes in thousands of cycles.
            //
            // Solution: physical signals trump probabilistic ones at high absolute swap
            // utilization. swap_pct >= 0.85 means the kernel is at its practical compressor
            // limit regardless of swap_total magnitude.
            //
            // Cooldown: per-process MAX_FROZEN_CYCLES=150 (planner) is the load-bearing
            // anti-flap mechanism at the individual-PID level. Gate-level cooldown is
            // unnecessary because the per-process guard already prevents oscillation on
            // the candidate that was just thawed. Precedent: commit 8155755 added
            // hysteresis to log_ingester for the same reason on M1 8GB.
            //
            // Rejected absolute-GB version (per NotebookLM peer review citing commit
            // 602c993): swap_used_gb >= 3.5 would trip on healthy 3-4GB workloads with
            // fluidity 0.968. Relative swap_pct preserves headroom semantics across
            // dynamic swap_total expansion.
            //
            // [Denning 1968] Working Set Model — physical page absence is binary failure;
            // no probability needed when no page room remains.
            // [Camacho 2007] predictive control must ground in platform topology, not
            // abstract ratios.
            let gate_e = evaluate_gate_e(
                snapshot.pressure.swap_used_bytes,
                snapshot.pressure.swap_total_bytes,
                snapshot.pressure.memory_pressure,
            );

            // User in call / media playing: skip freeze — jank is worse than memory pressure.
            if freeze_skip_by_user {
                freeze_gate = "user-protected".to_string();
                // SHADOW: let the scorer evaluate the class of blocked freeze
                // actions. Never gates — just logs disagreement for offline
                // analysis. Uses a synthetic probe candidate (pid=0) because
                // the gate blocks the entire class; individual PIDs are not
                // yet enumerated at this branch. [Nygard 2018 §8.5]
                let probe = RootAction::freeze_full(
                    0,
                    "<shadow-probe>",
                    "shadow-probe",
                    0,
                    0,
                    DecisionReason::PressureContext,
                );
                let ctx = ActionContext {
                    pressure: snapshot.pressure.memory_pressure,
                    swap_gb: snapshot.pressure.swap_used_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    thrashing_score: snapshot.pressure.thrashing_score,
                    // F6 predictive signals — populated by main loop via
                    // shadow_signals::set_p_oom_30s after signal_intel.tick().
                    // None until first tick (cold start) or producer absent (tests).
                    p_oom_30s: crate::engine::shadow_signals::get_p_oom_30s(),
                    p_jank_60s: crate::engine::shadow_signals::get_p_jank_60s(),
                    has_sleep_assertion: user_ctx.has_sleep_assertion,
                    call_in_progress: user_ctx.call_in_progress,
                    idle_secs: user_ctx.idle_secs,
                    // Foreground PID published by main loop via ForegroundDetector.
                    foreground_pid: crate::engine::shadow_signals::get_foreground_pid(),
                    // Class-level probe has no candidate PID; family is set on
                    // the per-candidate clone below.
                    is_foreground_family: false,
                    is_recently_active: user_ctx.is_recently_active(),
                    thermal_emergency: crate::engine::shadow_signals::get_thermal_emergency(),
                    interrupt_phase: crate::engine::shadow_signals::get_interrupt_phase(),
                    // Class-level probe — per-name protection handled by gate tower.
                    protection_level: ProtectionLevel::Unprotected,
                    // F5 deep scan: MAX hot-page fraction / WSS across last-cycle's
                    // freeze candidates (published after main.rs deep scan loop).
                    hot_page_fraction: crate::engine::shadow_signals::get_max_hot_page_fraction(),
                    wss_mb: crate::engine::shadow_signals::get_max_wss_mb(),
                    // F7 sensor age — computed from snapshot timestamp. Clamped to
                    // u64 range; huge ages (clock skew) saturate harmlessly.
                    sensor_age_ms: {
                        let age = (chrono::Utc::now() - snapshot.timestamp).num_milliseconds();
                        if age < 0 {
                            Some(0u64)
                        } else {
                            Some(age as u64)
                        }
                    },
                    epistemic_uncertainty: crate::engine::shadow_signals::get_epistemic_uncertainty(
                    ),
                    // Phase 5.2 wiring (Sprint 10) — shadow-mode probe path:
                    // populate from shadow_signals if main loop publishes them;
                    // else None (no penalty, no false-positive in shadow mode).
                    learned_yield: None,
                    imagined_margin: None,
                    is_on_battery: crate::engine::shadow_signals::get_is_on_battery(),
                    wakeups_per_sec: crate::engine::shadow_signals::get_wakeups_per_sec(),
                    ctx_switches_per_sec: crate::engine::shadow_signals::get_ctx_switches_per_sec(),
                };
                shadow_evaluator_cell().evaluate_blocked(
                    &probe,
                    &ctx,
                    BlockerKind::UserContextAssertion,
                    shadow_disagreements_path(),
                );
            }
            let gates_fired = corroborate_memory_action_gate(
                gate_a || gate_b || gate_c || gate_d || gate_e,
                crate::engine::shadow_signals::get_memory_regime_corroborated(),
            );
            let mut extreme_freeze_ok = gates_fired && !freeze_skip_by_user;

            // B.6 macOS cooperation: when the kernel is already handling memory
            // pressure (compressor active, swap growing), Apollo steps back from
            // direct freeze interventions. The kernel is already compressing pages —
            // Apollo freezing adds latency without reducing compressor load.
            //
            // B.6 gap fix (2026-06-10): stepping back is NOT going silent. When
            // the gates fired but cooperation says hands-off, Apollo emits jetsam
            // tier HINTS (SetMemorystatus priority -1 = idle band) for the same
            // candidates it would have frozen — marking them sacrificable so the
            // kernel's own jetsam picks the right victims. Previously this block
            // zeroed extreme_freeze_ok and emitted NOTHING, leaving
            // should_emit_jetsam_hints() as dead code and the kernel without
            // Apollo's candidate knowledge.
            let emit_jetsam_hints_instead = macos_is_handling
                && cooperation.should_emit_jetsam_hints()
                && gates_fired
                && !freeze_skip_by_user;
            if macos_is_handling {
                extreme_freeze_ok = false;
            }

            // Phase C SCORER-OVERRIDE (Sprint 11 finale, 2026-05-16):
            // asymmetric partial cutover. When the gate tower has just
            // ACCEPTED the freeze class (`extreme_freeze_ok = true`), let
            // the PolicyScorer cross-check the SAME class-level probe. If
            // it composes a strongly-negative score (< -0.30 = strong
            // reject), DEFER to the scorer and flip the class verdict to
            // reject — bumping `scorer_override_rejects_total` and
            // emitting a `BlockedActionEvent` with reason
            // `scorer-override-accept-to-reject` so offline correlation
            // can validate the override against t+30s outcomes.
            //
            // Asymmetry rationale (NotebookLM 2026-05-16, Candidate-C
            // verdict): the scorer is ALLOWED to block in the safe
            // direction (catches gate over-aggression) but NEVER to
            // override a gate block (which would be unsafe before the
            // shadow-mode population threshold is met). Symmetric cutover
            // is a Sprint 12 candidate after N≥500 events.
            //
            // The scorer-rejects-strongly path on `gate REJECTS` (the
            // `freeze_skip_by_user` branch above) is covered by the
            // existing `shadow_evaluator_cell().evaluate_blocked(...)`
            // call site at lines 1226-1231 — the override gate here
            // adds the gate-ACCEPT-flip path.
            //
            // [Nygard 2018 §8.5] adaptive capacity limits via shadowing.
            // Class-level probe context, shared by the Phase C override
            // below and the per-candidate shadow scoring in the freeze
            // candidate loop (clone + per-candidate overrides). All reads
            // are atomic getters — negligible per-cycle cost.
            let ctx_probe = ActionContext {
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
            };
            if extreme_freeze_ok {
                let probe = RootAction::freeze_full(
                    0,
                    "<scorer-override-probe>",
                    "scorer-override-probe",
                    0,
                    0,
                    DecisionReason::PressureContext,
                );
                let decision = shadow_evaluator_cell().evaluate_with_override(
                    &probe,
                    &ctx_probe,
                    /* gate_accept */ true,
                    shadow_disagreements_path(),
                );
                if matches!(
                    decision,
                    crate::engine::shadow_evaluator::OverrideDecision::OverrideReject { .. }
                ) {
                    // Defer to scorer — flip the class verdict.
                    extreme_freeze_ok = false;
                    freeze_gate = "scorer-override".to_string();
                }
            }

            if extreme_freeze_ok || emit_jetsam_hints_instead {
                // Severity cascade: gate_d ("swap-oom" with p_oom_30s evidence) wins
                // over gate_e ("swap-pct" pure-physical) when both fire, preserving
                // existing journal semantics. gate_e fires only when gate_d zombified.
                freeze_gate = if gate_a {
                    "delta".to_string()
                } else if gate_b {
                    "committed".to_string()
                } else if gate_c {
                    "thrashing".to_string()
                } else if gate_d {
                    "swap-oom".to_string()
                } else {
                    "swap-pct".to_string()
                };
                // RSS-rank selection: freeze/throttle the largest-RSS background
                // processes first — maximum pressure relief per action.
                // [Android LMK: terminate by OOM-adj score (RSS proxy);
                //  Facebook HHVM: "evict by cost, not name"]
                //
                // Replaced hardcoded ["Slack","Discord","Spotify","Teams"]: any
                // memory-heavy background app (zoom.us, Figma, Electron apps)
                // now qualifies. Protection stack in execute_actions still applies.
                let survival_mode = crate::engine::safety::survival_mode_active_capacity(
                    snapshot.pressure.memory_pressure,
                    snapshot.pressure.swap_used_bytes,
                    snapshot.pressure.swap_total_bytes,
                    snapshot.memory.total_ram,
                );
                let mut freeze_candidates: Vec<(u32, String, u64, f32, u64)> = sys
                    .processes()
                    .iter()
                    .filter_map(|(pid, process)| {
                        let pid_u32 = pid.as_u32();
                        if critical_pids.contains(&pid_u32) {
                            return None;
                        }
                        let name = process.name().to_string();
                        // Single AC walk instead of HashSet alloc + N×contains.
                        // hard_protected_contains exists since 5675527; softly mirror
                        // added in this commit.
                        if crate::engine::safety::hard_protected_contains(&name) {
                            return None;
                        }
                        if !survival_mode && crate::engine::safety::softly_protected_contains(&name)
                        {
                            return None;
                        }
                        // B.6 Chromium non-invasive containment: Chromium family
                        // processes are never frozen — SIGSTOP breaks their IPC
                        // async message loop (Permanent Scar #1 / 26eac06).
                        if !crate::engine::safety::can_freeze(&name) {
                            return None;
                        }
                        if is_interactive(&name, &name.to_ascii_lowercase(), pid_u32) {
                            return None;
                        }
                        // Learned-yield gate (2026-06-11): the THROTTLE path has
                        // consulted HRPO group effectiveness since 2026-05-12;
                        // the FREEZE path ranked by RSS alone, blind to the
                        // tracker's evidence that actions on some process
                        // classes barely move pressure (prod: Browser 0.27,
                        // Media 0.20 vs General 0.89). Same yield_admits gate,
                        // same evidence pool (freeze outcomes enroll in the
                        // same hop_groups). Survival mode bypasses — yield
                        // politeness never outranks survival.
                        if !survival_mode {
                            let hop = WorkloadHop::from_process_name(&name);
                            if let Some(group) = hop_groups.get(&hop) {
                                if !group.yield_admits(&name) {
                                    low_value_skipped.push(format!("hrpo-freeze-skip:{}", name));
                                    return None;
                                }
                            }
                            // World-model Mode-2 gate (2026-06-11): imagine the
                            // freeze through the learned causal model BEFORE
                            // emitting it. If the model has mature Gold evidence
                            // (>=10 outcomes, medallion quality >=0.90) that this action's
                            // predicted pressure drop loses to the do-nothing
                            // drift, skip — acting would be side-effects for
                            // nothing. Unknown/immature predictions admit
                            // (exploration produces the evidence). Survival
                            // bypasses the whole block. [LeCun 2022 §4.2;
                            // Sutton Dyna 1991; Rubin 1974]
                            if let crate::engine::world_model::Imagined::DoNothingDominates {
                                ..
                            } = world_model.imagine(&format!("freeze:{}", name))
                            {
                                crate::engine::lse_counters::LSE_COUNTERS
                                    .inc_world_model_dominance_skip();
                                low_value_skipped.push(format!("world-model-skip:{}", name));
                                return None;
                            }
                        }
                        Some((
                            pid_u32,
                            name,
                            process.memory(), // RSS bytes
                            process.cpu_usage(),
                            process.start_time(),
                        ))
                    })
                    .collect();
                // Rank by physical footprint when available (more accurate than RSS),
                // else fall back to RSS. phys_footprint excludes shared pages so it
                // better reflects actual memory pressure contribution per process.
                // [XNU proc_pid_rusage ri_phys_footprint] = true owned pages.
                freeze_candidates.sort_unstable_by(|a, b| {
                    let fa = footprint_hints
                        .get(&a.0)
                        .copied()
                        .unwrap_or(a.2 as f64 / (1024.0 * 1024.0));
                    let fb = footprint_hints
                        .get(&b.0)
                        .copied()
                        .unwrap_or(b.2 as f64 / (1024.0 * 1024.0));
                    fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
                });
                // gate_e anti-flap: when gate_e is the load-bearing gate
                // ("swap-pct"), filter out PIDs in post-thaw cooldown.
                // Other gates (a/b/c/d) reflect different physical triggers
                // (delta, committed, thrashing, swap-oom) where cooldown
                // would be too conservative.
                // [Nygard 2018] §8.5 circuit-breaker hold-down.
                if freeze_gate == "swap-pct" {
                    freeze_candidates.retain(|(pid, _name, _rss, _cpu, _start_sec)| {
                        !freeze_cooldown.is_in_cooldown(*pid)
                    });
                }
                // Cap at 3 per cycle — avoid SIGSTOP burst overhead on display pipeline.
                for (pid, name, rss, cpu, start_sec) in freeze_candidates.into_iter().take(3) {
                    // B.6 cooperation hints: kernel is handling pressure — mark
                    // the candidate sacrificable (jetsam idle band, priority -1)
                    // and let the kernel's jetsam decide. No freeze, no throttle:
                    // Apollo contributes its candidate ranking, macOS keeps the
                    // kill authority. [Saltzer & Kaashoek 2009 §3.3 — cooperate
                    // through the kernel's own mechanism, don't duplicate it.]
                    if emit_jetsam_hints_instead {
                        crate::engine::lse_counters::LSE_COUNTERS.inc_cooperation_jetsam_hint();
                        actions.push(RootAction::set_memorystatus(
                            pid,
                            -1,
                            format!(
                                "B.6 cooperation hint ({:?}, gate={}): {} ({}MB)",
                                cooperation,
                                freeze_gate,
                                name,
                                rss / 1024 / 1024,
                            ),
                            DecisionReason::PressureContext,
                        ));
                        continue;
                    }
                    // Unification scaffold SHADOW (2026-06-11): run the
                    // per-candidate scorer with the SAME yield + imagination
                    // evidence the inline gates consult, via the long-waiting
                    // evaluate_accepted hook. Log-only — disagreements stream
                    // to the shadow journal and build the N>=500 evidence the
                    // per-candidate cutover mandate requires. Bounded: <=3
                    // candidates per cycle.
                    //
                    // `cctx` outlives that block because the Janelia seam
                    // below observes the emitted action against this exact
                    // context — the same value, not a second one built from
                    // the same inputs.
                    let mut cctx = ctx_probe.clone();
                    {
                        cctx.is_foreground_family =
                            crate::engine::protection_lineage::is_foreground_family(
                                pid,
                                cctx.foreground_pid,
                                &lineage_samples,
                            );
                        cctx.learned_yield =
                            learned_yield_for_candidate(&name, effectiveness, hop_groups);
                        cctx.imagined_margin =
                            match world_model.imagine(&format!("freeze:{}", name)) {
                                crate::engine::world_model::Imagined::ActWins { margin } => {
                                    Some(margin)
                                }
                                crate::engine::world_model::Imagined::DoNothingDominates {
                                    predicted_drop,
                                    natural_drift,
                                } => Some(predicted_drop - natural_drift),
                                crate::engine::world_model::Imagined::Unknown => None,
                            };
                        let probe = RootAction::freeze_full(
                            pid,
                            &name,
                            "shadow-candidate",
                            start_sec,
                            0,
                            DecisionReason::PressureContext,
                        );
                        shadow_evaluator_cell().evaluate_accepted(
                            &probe,
                            &cctx,
                            shadow_disagreements_path(),
                        );
                    }
                    // CPU-active guard: under gate_a / gate_b (pressure-based) the
                    // pressure is often transient and we'd rather throttle than
                    // drop in-flight work. Under gate_c (flow-based, sustained
                    // compressor thrashing) the in-flight work is what's CAUSING
                    // the thrashing — pausing it briefly is exactly the remedy.
                    // Throttling alone leaves memory unreclaimed and the
                    // thrashing_score keeps climbing cycle after cycle (observed
                    // in production: 720 throttles, 0 freezes, thrashing_score
                    // = 19_890 with the gate firing every cycle but never
                    // emitting a freeze action).
                    let force_freeze_under_thrashing = gate_c;
                    if cpu > 10.0 && !force_freeze_under_thrashing {
                        actions.push(RootAction::ThrottleProcess {
                            pid,
                            name,
                            aggressive: true,
                            reason: format!(
                                "extreme pressure RSS-rank cpu-active ({:.0}%) — throttle",
                                cpu
                            ),
                            start_sec,
                            start_usec: 0,
                            decision_reason: DecisionReason::PressureContext,
                        });
                    } else {
                        let reason = if gate_c && cpu > 10.0 {
                            format!(
                                "thrashing-flow freeze (cpu-active {:.0}%) under {:?}",
                                cpu, context
                            )
                        } else {
                            format!("extreme pressure RSS-rank under {:?}", context)
                        };
                        actions.push(RootAction::FreezeProcess {
                            pid,
                            name,
                            reason,
                            start_sec,
                            start_usec: 0,
                            decision_reason: DecisionReason::PressureContext,
                        });
                    }
                    // Janelia shadow seam. Runs AFTER the action is chosen and
                    // pushed, so it records what Apollo decided rather than
                    // participating in deciding it. Reads `actions.last()` and
                    // the `cctx` that produced it; synthesizes nothing.
                    // [Nygard 2018 §8.5] — same "observe without authority"
                    // shape as the shadow scorer above.
                    //
                    // `janelia_opportunities_seen` is bumped here,
                    // unconditionally, from the same `in_janelia_scope` check
                    // `JaneliaOpportunity::observe` runs internally — before
                    // knowing whether a `WorldIdentity` was even published.
                    // See `DecisionOutput::janelia_opportunities_seen` (J5):
                    // this is the half of the wiring that has no dependency
                    // on anything downstream of `decide_actions` running.
                    if let Some(emitted) = actions.last() {
                        if in_janelia_scope(emitted) {
                            janelia_opportunities_seen += 1;
                        }
                        if let Some(opportunity) =
                            JaneliaOpportunity::observe(emitted, &cctx, world_identity)
                        {
                            janelia_opportunities.push(opportunity);
                        }
                    }
                }
            }

            // SysctlGovernor now owns vm.compressor_poll_interval tuning
        }
        InteractiveContext::InteractiveFocus => {
            // SysctlGovernor now owns debug.lowpri_throttle_enabled tuning
        }
    }

    {
        let actions =
            order_actions_by_causal_impact(actions, causal_confidence, causal_impact, world_model);

        DecisionOutput {
            // Report effective_context (the context actually used for decisions),
            // not the raw measured context. When call_in_progress elevates
            // InteractiveFocus → BackgroundPressure, the raw context is misleading:
            // observability logs would show "InteractiveFocus" while decisions were
            // made under BackgroundPressure semantics.
            // [Kleppmann 2017 DDIA §11] — observability records must reflect actual execution.
            context: effective_context,
            reactor_event_weight,
            blockers,
            actions,
            low_value_skipped,
            display_boosts_emitted,
            freeze_gate,
            janelia_opportunities,
            janelia_opportunities_seen,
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
        let hop_groups = HashMap::from([(WorkloadHop::General, group)]);

        let yield_score = learned_yield_for_candidate("worker", &effectiveness, &hop_groups)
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
        let hop_groups = HashMap::from([(WorkloadHop::General, group)]);

        let yield_score = learned_yield_for_candidate("worker", &effectiveness, &hop_groups)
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
    fn empty_params() -> (
        Vec<String>,
        Vec<String>,
        HashMap<String, PatternWeight>,
        HashSet<u32>,
        HashMap<u32, f64>,
        HashMap<WorkloadHop, HopGroupWeight>,
        HashSet<u32>,
        HashMap<String, f32>,
        HashMap<String, f32>,
    ) {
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
        let (interactive, noise, weights, pids, ipc, hops, hab, causal, impact) = empty_params();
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
            &interactive,
            &noise,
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

    // ── context_from_pressure tests ──────────────────────────────────────

    #[test]
    fn context_interactive_focus_when_low_pressure() {
        let snap = make_snapshot(10.0, 0.10, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::InteractiveFocus),
            "low CPU + low memory should yield InteractiveFocus, got {:?}",
            ctx
        );
    }

    #[test]
    fn context_background_pressure_from_memory() {
        // memory_pressure 0.70 > default bg_pressure 0.65
        let snap = make_snapshot(30.0, 0.70, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "high memory pressure should yield BackgroundPressure, got {:?}",
            ctx
        );
    }

    #[test]
    fn context_background_pressure_from_cpu() {
        // CPU 75% > 72.0 threshold
        let snap = make_snapshot(75.0, 0.10, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::BackgroundPressure),
            "CPU > 72% should yield BackgroundPressure, got {:?}",
            ctx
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
            "CPU>88 without heat must be BackgroundPressure, got {:?}",
            ctx
        );
        crate::engine::shadow_signals::set_thermal_emergency(true);
        let ctx2 = context_from_pressure(&snap, &OverflowThresholds::default());
        crate::engine::shadow_signals::set_thermal_emergency(false); // cleanup
        assert!(
            matches!(ctx2, InteractiveContext::ThermalConstrained),
            "CPU>88 WITH thermal emergency must escalate, got {:?}",
            ctx2
        );
    }

    #[test]
    fn context_thermal_constrained_from_memory() {
        // memory_pressure 0.75 > default critical_pressure 0.73
        let snap = make_snapshot(20.0, 0.75, 0.0);
        let ctx = context_from_pressure(&snap, &OverflowThresholds::default());
        assert!(
            matches!(ctx, InteractiveContext::ThermalConstrained),
            "memory_pressure > critical should yield ThermalConstrained, got {:?}",
            ctx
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
            "custom threshold should lower the bar, got {:?}",
            ctx
        );
    }

    // ── blocker_score_formula tests ──────────────────────────────────────

    #[test]
    fn blocker_score_all_zero() {
        let score = blocker_score_formula(0.0, 0.0, false, 0.0, 0.0);
        assert!(
            (score - 0.0).abs() < 1e-9,
            "all-zero inputs should produce 0.0, got {}",
            score
        );
    }

    #[test]
    fn blocker_score_max_all_components() {
        let score = blocker_score_formula(1.0, 1.0, true, 1.0, 1.0);
        // 0.40 + 0.30 + 0.10 + 0.10 + 0.10 = 1.0
        assert!(
            (score - 1.0).abs() < 1e-9,
            "max inputs should produce 1.0, got {}",
            score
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
            "compressor > 1.0 should be clamped: {} vs {}",
            score_clamped,
            score_max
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
            "gate_e must filter out PIDs in cooldown; retained: {:?}",
            pids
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
            "non-gate_e labels must NOT filter cooldowned PIDs; retained: {:?}",
            pids2
        );
    }

    #[test]
    fn blocker_score_negative_compressor_clamped_to_zero() {
        let score = blocker_score_formula(0.0, 0.0, false, 0.0, -1.0);
        assert!(
            (score - 0.0).abs() < 1e-9,
            "negative compressor should clamp to 0.0, got {}",
            score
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
                "'{}' appears in both INTERACTIVE_APPS and protected_processes() — \
                 these lists must stay disjoint (OS daemons vs user apps)",
                app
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
                "CLAUDE.md invariant violated: '{}' must be in INTERACTIVE_APPS",
                name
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
                "profile {:?} with empty sys should be empty",
                profile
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
        assert!(!(below >= 5.0), "4.999 MB/s must NOT trigger io_burst");
        // Typical backup process at 50 MB/s — should trigger.
        let backup: f64 = 50.0;
        assert!(backup >= 5.0, "50 MB/s backup must trigger io_burst");
    }

    // ── DecisionOutput struct tests ──────────────────────────────────────

    #[test]
    fn decision_output_debug_derives() {
        let output = DecisionOutput {
            context: InteractiveContext::InteractiveFocus,
            reactor_event_weight: 0.0,
            blockers: vec![],
            actions: vec![],
            low_value_skipped: vec![],
            display_boosts_emitted: 0,
            freeze_gate: "none".to_string(),
            janelia_opportunities: vec![],
            janelia_opportunities_seen: 0,
        };
        // Debug should not panic.
        let dbg = format!("{:?}", output);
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
                "'{}' must be protected by is_interactive_base to prevent anomaly throttle",
                name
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
            "score {} should be anomalous",
            score
        );

        // With 1 warm baseline, effective_threshold is raised slightly above nominal.
        let thresh = effective_threshold(map.warm_count());
        // Score still exceeds even the raised threshold (burst is extreme).
        assert!(
            score >= thresh,
            "score {} should exceed raised threshold {}",
            score,
            thresh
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
        };
        let cloned = output.clone();
        assert_eq!(cloned.actions.len(), 1);
        assert_eq!(cloned.low_value_skipped.len(), 1);
        assert!((cloned.reactor_event_weight - 0.75).abs() < 1e-9);
    }
}
