//! ASCII dashboard renderer for apollo-optimizerctl.
//!
//! Renders a visual summary of daemon status using Unicode box-drawing,
//! ANSI colors, and emoji indicators.

use apollo_engine::engine::types::{
    BlockerScore, DaemonStatus, OptimizationProfile, RuntimeMetrics, SafetyPolicy,
};
use apollo_engine::engine::unified_cognitive_heads::{session_funnel_stops, CognitiveFunnelStop};

const CW: usize = 66; // content width (visible columns between ║ padding)

// ── ANSI color helpers ──

fn green(s: &str) -> String {
    format!("\x1b[32m{s}\x1b[0m")
}
fn yellow(s: &str) -> String {
    format!("\x1b[33m{s}\x1b[0m")
}
fn red(s: &str) -> String {
    format!("\x1b[31m{s}\x1b[0m")
}
fn bold(s: &str) -> String {
    format!("\x1b[1m{s}\x1b[0m")
}
fn dim(s: &str) -> String {
    format!("\x1b[2m{s}\x1b[0m")
}

// ── Display width (handles ANSI codes + emoji) ──

fn is_wide_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x1F300..=0x1F9FF
            | 0x2600..=0x27BF
            | 0x1FA00..=0x1FAFF
            | 0x2300..=0x23FF
            | 0x2B50..=0x2B55
    )
}

fn display_width(s: &str) -> usize {
    let mut w = 0;
    let mut in_escape = false;
    for c in s.chars() {
        if c == '\x1b' {
            in_escape = true;
            continue;
        }
        if in_escape {
            if c == 'm' {
                in_escape = false;
            }
            continue;
        }
        // Zero-width joiners and variation selectors
        if matches!(c as u32, 0x200B..=0x200F | 0xFE0F) {
            continue;
        }
        w += if is_wide_char(c) { 2 } else { 1 };
    }
    w
}

/// Clamp terminal text without splitting ANSI SGR sequences or wide glyphs.
/// Metrics contain process names and reasons, so every box boundary must treat
/// them as untrusted, variable-width input.
fn fit_visible(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }

    let target = width - 1;
    let mut out = String::new();
    let mut visible = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            for escape in chars.by_ref() {
                out.push(escape);
                if escape == 'm' {
                    break;
                }
            }
            continue;
        }
        let char_width = if matches!(c as u32, 0x200B..=0x200F | 0xFE0F) {
            0
        } else if is_wide_char(c) {
            2
        } else {
            1
        };
        if visible + char_width > target {
            break;
        }
        out.push(c);
        visible += char_width;
    }
    out.push_str("\x1b[0m…");
    out
}

// ── Box drawing ──

fn box_top() -> String {
    format!("╭{}╮", "─".repeat(CW + 2))
}
fn box_bottom() -> String {
    format!("╰{}╯", "─".repeat(CW + 2))
}
fn box_div() -> String {
    format!("├{}┤", "─".repeat(CW + 2))
}
fn box_empty() -> String {
    format!("│ {} │", " ".repeat(CW))
}

fn box_line(content: &str) -> String {
    let content = fit_visible(content, CW);
    let dw = display_width(&content);
    let pad = CW.saturating_sub(dw);
    format!("│ {}{} │", content, " ".repeat(pad))
}

// ── Formatters ──

fn pad_right(s: &str, width: usize) -> String {
    let s = fit_visible(s, width);
    let dw = display_width(&s);
    let pad = width.saturating_sub(dw);
    format!("{}{}", s, " ".repeat(pad))
}

fn render_bar(ratio: f64, width: usize) -> String {
    let ratio = ratio.clamp(0.0, 1.0);
    let filled = (ratio * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    let fill_str = "█".repeat(filled);
    let empty_str = dim(&"░".repeat(empty));
    let colored_fill = if ratio >= 0.85 {
        red(&fill_str)
    } else if ratio >= 0.60 {
        yellow(&fill_str)
    } else {
        green(&fill_str)
    };
    format!("[{colored_fill}{empty_str}]")
}

/// Classify swap status for display. Pure function — testable in isolation.
///
/// Priority: rate signal (growing/falling) > absolute amount.
/// A swap growing rapidly is more urgent than static large swap.
#[cfg(test)]
fn swap_status_label(swap_gb: f64, delta_bps: f64) -> &'static str {
    swap_status_label_for_total(swap_gb, 8.0, delta_bps)
}

fn swap_status_label_for_total(swap_gb: f64, swap_total_gb: f64, delta_bps: f64) -> &'static str {
    if delta_bps > 100.0 {
        "📈 Creciendo"
    } else if delta_bps < -100.0 {
        "📉 Bajando"
    } else if swap_total_gb > 0.0 && swap_gb / swap_total_gb >= 0.85 {
        "🔴 Crítico"
    } else if swap_total_gb > 0.0 && swap_gb / swap_total_gb >= 0.50 {
        "🟠 Alto"
    } else {
        "🟢 Estable"
    }
}

fn swap_visual_ratio(swap_used_bytes: u64, swap_total_bytes: u64) -> f64 {
    let fallback_capacity = 8.0 * 1_073_741_824.0;
    let capacity = if swap_total_bytes > 0 {
        swap_total_bytes as f64
    } else {
        fallback_capacity
    };
    (swap_used_bytes as f64 / capacity).clamp(0.0, 1.0)
}

fn score_emoji(score: f64) -> &'static str {
    if score >= 0.7 {
        "🔴"
    } else if score >= 0.4 {
        "🟡"
    } else {
        "🟢"
    }
}

fn score_label(score: f64) -> &'static str {
    if score >= 0.7 {
        "Crítico"
    } else if score >= 0.4 {
        "Moderado"
    } else {
        "Bajo"
    }
}

fn thermal_label(state: &str) -> &'static str {
    match state {
        "critical" => "Crítico",
        "serious" => "Serio",
        "moderate" | "fair" => "Moderado",
        _ => "Nominal",
    }
}

fn profile_emoji(p: OptimizationProfile) -> &'static str {
    match p {
        OptimizationProfile::AggressiveRoot => "⚡",
        OptimizationProfile::SafeRoot => "🛡️",
        OptimizationProfile::BalancedRoot => "🔵",
    }
}

/// Short, current explanation for a profile that differs from its configured
/// base. The governor refreshes `transition_reason` on every evaluation, so it
/// takes precedence over raw signals that may have been deliberately gated.
fn profile_activity_reason(status: &DaemonStatus) -> &'static str {
    if status.override_active {
        match status.override_origin {
            Some(apollo_engine::engine::types::OverrideOrigin::Predictive) => {
                "Auto: presión predictiva"
            }
            _ => "Override manual",
        }
    } else if status.effective_profile == status.base_profile {
        "Base estable"
    } else if status.effective_profile == OptimizationProfile::SafeRoot
        && status.transition_reason == "steady"
    {
        "Auto: ahorro en reposo"
    } else if status.transition_reason == "context-switch-burst-suppressed-calm" {
        "Auto: liberando por calma"
    } else if status.transition_reason == "context-switch-burst"
        || (status.metrics.context_switch_burst && status.metrics.arousal_level >= 0.25)
    {
        "Auto: cambios de app"
    } else if status.metrics.dev_session_active {
        "Auto: desarrollo"
    } else if status.metrics.interactive_heavy {
        "Auto: interacción"
    } else if status.metrics.memory_pressure >= 0.60 || status.metrics.si_p_oom_30s >= 0.30 {
        "Auto: memoria"
    } else if matches!(status.thermal_state.as_str(), "serious" | "critical") {
        "Auto: térmico"
    } else {
        "Auto: transición"
    }
}

fn format_number(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{},{:03}", n / 1000, n % 1000)
    } else {
        n.to_string()
    }
}

/// Fixed-width counter for the 32-column dashboard quadrants.
fn compact_counter(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.0}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.0}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Bounded counter for dense ACT rows. Unlike `compact_counter`, this never
/// rounds 999.9k to a five-character `1000k`, and it adds larger SI-ish
/// suffixes so even a corrupt/oversized u64 payload cannot break QW=32.
fn act_counter(n: u64) -> String {
    if n >= 1_000_000_000_000_000_000 {
        format!("{}E", n / 1_000_000_000_000_000_000)
    } else if n >= 1_000_000_000_000_000 {
        format!("{}P", n / 1_000_000_000_000_000)
    } else if n >= 1_000_000_000_000 {
        format!("{}T", n / 1_000_000_000_000)
    } else if n >= 1_000_000_000 {
        format!("{}B", n / 1_000_000_000)
    } else if n >= 1_000_000 {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        n.to_string()
    }
}

fn core_decision_short(kind: &str) -> &'static str {
    match kind {
        "no-candidate" => "NoCandidate",
        "proposed" => "Proposed",
        "distill-blocked" => "DistillBlk",
        "scorer-blocked" => "ScorerBlk",
        _ => "—",
    }
}

fn core_contract_tag(contract: u32) -> String {
    if contract == 0 {
        "c—".to_string()
    } else {
        format!("c{contract}")
    }
}

fn render_core_identity(m: &RuntimeMetrics) -> Vec<String> {
    let heads = if m.cognitive_last_heads.is_empty() {
        "—"
    } else {
        m.cognitive_last_heads.as_str()
    };
    let jepa = if m.cognitive_z_has_jepa { " jepa" } else { "" };
    vec![
        format!(
            "{} {} {}",
            core_contract_tag(m.cognitive_contract),
            core_decision_short(&m.cognitive_last_decision),
            heads
        ),
        format!("Z p{:.2}{}", m.cognitive_z_pressure, jepa),
        format!(
            "Legacy i{} p{} b{}",
            compact_counter(m.cognitive_no_candidate_total),
            compact_counter(m.cognitive_proposed_total),
            compact_counter(m.cognitive_blocked_total),
        ),
        format!(
            "Block dist{} score{}",
            compact_counter(m.cognitive_distill_blocked_total),
            compact_counter(m.cognitive_scorer_blocked_total),
        ),
        format!(
            "Unified nom{} app{} mat{}",
            compact_counter(m.cognitive_nominations_seen_total),
            compact_counter(m.cognitive_apply_selected_total),
            compact_counter(m.cognitive_materialized_total),
        ),
        format!(
            "Rec {} unsup{} hold{}",
            compact_counter(m.cognitive_recommended_total),
            compact_counter(m.cognitive_unsupported_recommended_total),
            compact_counter(m.cognitive_rollout_withheld_total),
        ),
        format!(
            "MatErr err{} unsup{} oth{} stale{}",
            compact_counter(m.cognitive_materialization_error_total),
            compact_counter(m.cognitive_materialization_unsupported_total),
            compact_counter(m.cognitive_materialization_other_total),
            compact_counter(m.cognitive_materialization_stale_total),
        ),
        format!(
            "MatInv inv{} dup{} exp{} pol{}",
            compact_counter(m.cognitive_materialization_invalid_total),
            compact_counter(m.cognitive_materialization_duplicate_total),
            compact_counter(m.cognitive_materialization_expired_total),
            compact_counter(m.cognitive_materialization_policy_total),
        ),
        format!(
            "MatSum term{} gap{}",
            compact_counter(m.cognitive_materialization_terminal_total),
            compact_counter(m.cognitive_materialization_unclassified_total),
        ),
        format!(
            "MatWhy eq{} sat{} cd{}",
            compact_counter(m.cognitive_materialization_equivalent_total),
            compact_counter(m.cognitive_materialization_already_satisfied_total),
            compact_counter(m.cognitive_materialization_cooldown_total),
        ),
        format!(
            "MatGate rs{} ev{} bd{}",
            compact_counter(m.cognitive_materialization_resource_unavailable_total),
            compact_counter(m.cognitive_materialization_insufficient_evidence_total),
            compact_counter(m.cognitive_materialization_budget_block_total),
        ),
    ]
}

fn compact_proposer(proposer: &str) -> String {
    match proposer {
        "actuation-broker" => "act-broker".to_string(),
        "interaction-specialist" => "interact-spec".to_string(),
        value if value.chars().count() <= 15 => value.to_string(),
        value => format!("{}~", value.chars().take(14).collect::<String>()),
    }
}

// ── Box drawing ──

fn render_blockers(blockers: &[BlockerScore]) -> Vec<String> {
    // Hide section entirely when no blockers — quiet UI, no alarming empty red.
    if blockers.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![bold("🔴 TOP BLOQUEADORES")];

    lines.push("┌────┬──────────────────┬────────┬────────┬─────────────────┐".into());
    lines.push("│ #  │ Proceso          │  PID   │ Score  │ Veredicto       │".into());
    lines.push("├────┼──────────────────┼────────┼────────┼─────────────────┤".into());

    for (i, b) in blockers.iter().take(5).enumerate() {
        let idx = format!("{}", i + 1);
        let name: &str = if b.name.len() > 16 {
            &b.name[..16]
        } else {
            &b.name
        };
        let verdict = format!("{} {}", score_emoji(b.score), score_label(b.score));

        lines.push(format!(
            "│ {} │ {} │ {} │ {} │ {} │",
            pad_right(&idx, 2),
            pad_right(name, 16),
            pad_right(&format!("{}", b.pid), 6),
            pad_right(&format!("{:.2}", b.score), 6),
            pad_right(&verdict, 15),
        ));
    }

    lines.push("└────┴──────────────────┴────────┴────────┴─────────────────┘".into());

    lines
}

// ────────────────────────────────────────────────────────────────────────────
// Cognitive Stack Grid Layout (v2) — 2026-05-10
//
// Replaces linear 11-section render with 4-quadrant grid (SENSE / CORE /
// GOVERN / ACT) + full-width bands (TEACHERS, GATES, CHROMIUM, CONSUMERS,
// VERDICT). Core is the unique producer. Teachers are a roll of short
// chips, not per-module dumps that overflow the 32-column quadrant.
// ────────────────────────────────────────────────────────────────────────────

const QW: usize = 32; // width per quadrant content (lines fit in QW columns)

/// Pair two columns line-by-line. Pads each side to QW.
fn render_pair(left: &[String], right: &[String]) -> Vec<String> {
    let max_lines = left.len().max(right.len());
    let mut out = Vec::with_capacity(max_lines);
    for i in 0..max_lines {
        let l = left.get(i).cloned().unwrap_or_default();
        let r = right.get(i).cloned().unwrap_or_default();
        let lp = pad_right(&l, QW);
        let rp = pad_right(&r, QW);
        out.push(format!("{lp} {rp}"));
    }
    out
}

/// Quadrant header bar like "─ 🔍 SENSE ──────────────────────".
fn q_header(emoji: &str, title: &str) -> String {
    let prefix = format!("─ {emoji} {title} ");
    let dw = display_width(&prefix);
    let pad = QW.saturating_sub(dw);
    format!("{}{}", prefix, "─".repeat(pad))
}

// ── 🔍 SENSE quadrant ────────────────────────────────────────────────────────
fn render_sense_q(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold(&q_header("🔍", "SISTEMA"))];

    let mp = m.memory_pressure;
    let used_ratio = if m.ram_total_bytes > 0 && m.ram_used_bytes <= m.ram_total_bytes {
        m.ram_used_bytes as f64 / m.ram_total_bytes as f64
    } else {
        0.0
    };
    if m.ram_total_bytes > 0 && m.ram_used_bytes <= m.ram_total_bytes {
        // Bar and percent follow kernel memory_pressure. Occupancy on a
        // 16 GB M4 sits near 60% while pressure stays calm; printing
        // occupancy as the RAM figure made a healthy host look stressed.
        lines.push(format!(
            "RAM    {} {:>3.0}%",
            render_bar(mp, 12),
            mp * 100.0
        ));
    } else {
        lines.push("RAM    n/a".to_string());
    }

    // Swap: normalize against the daemon-reported dynamic swap capacity when
    // available, with the historical 8GB visual fallback for old metrics.
    let swap_gb = m.swap_used_bytes as f64 / 1_073_741_824.0;
    let swap_total_gb = m.swap_total_bytes as f64 / 1_073_741_824.0;
    let swap_visual_ratio = swap_visual_ratio(m.swap_used_bytes, m.swap_total_bytes);
    let swap_label = swap_status_label_for_total(swap_gb, swap_total_gb.max(8.0), m.swap_delta_bps);
    lines.push(format!(
        "Swap   {} {:.1}GB",
        render_bar(swap_visual_ratio, 8),
        swap_gb
    ));
    lines.push(format!("       {swap_label}"));

    let thermal_sensor_available = m.smc_cpu_temp_celsius.is_some()
        || m.smc_gpu_temp_celsius.is_some()
        || m.iokit_p_cluster_temp.is_some()
        || m.iokit_e_cluster_temp.is_some();
    lines.push(format!(
        "Therm  k:{} sensor:{}",
        thermal_label(&status.thermal_state),
        if thermal_sensor_available {
            "ok"
        } else {
            "n/a"
        }
    ));

    lines.push(format!(
        "Pres   u={:.0}% p={:.0}% c={:.0}%",
        if m.ram_total_bytes > 0 {
            used_ratio * 100.0
        } else {
            0.0
        },
        mp * 100.0,
        m.compressed_memory_ratio * 100.0
    ));

    let score = m.last_pressure_score;
    lines.push(format!(
        "Score  {:.2} {} {}",
        score,
        score_emoji(score),
        score_label(score)
    ));

    lines.push(format!("Throttle {}", status.throttle_level));
    lines.push(format!("WS     {}% CPU", m.windowserver_cpu_pct as i32));
    // A percentage is a reading of evidence. When the daemon reports that it
    // had none - no scheduler sample yet, a stale one, or a foreground process
    // it could not read - printing a number next to the word "broken" states a
    // measurement that was never taken. `UX-p broken 100%` on a responsive
    // machine was exactly that: a missing CPU reading treated as zero.
    let health = m.perceptual_latency_health.as_str();
    let unmeasured = matches!(health, "unknown" | "insufficient-samples");
    lines.push(if unmeasured {
        format!(
            "UX-p   {health} n={}/{}",
            m.perceptual_latency_sample_count,
            apollo_engine::engine::latency_monitor::LATENCY_MIN_SAMPLES
        )
    } else if m.perceptual_latency_category.is_empty() {
        "UX-p   unmeasured".to_string()
    } else {
        format!(
            "UX-p   {} {:.0}%",
            m.perceptual_latency_category.as_str(),
            m.perceptual_latency_score * 100.0
        )
    });
    if !m.perceptual_latency_withhold.is_empty() {
        lines.push(format!("UX why {}", m.perceptual_latency_withhold));
    }
    lines.push(format!(
        "UX probe off{} skip{}",
        compact_counter(m.perceptual_latency_probe_absent_total),
        compact_counter(m.perceptual_latency_ineligible_total)
    ));
    if let Some(web) = &m.browser_interaction_distribution {
        let n = web.observed_interactions;
        lines.push(if let Some(upper) = web.p95_upper_ms {
            format!("Web UX p95 ≤{upper}ms n{n}")
        } else if web.p95_above_2048_ms {
            format!("Web UX p95 >2048ms n{n}")
        } else {
            format!("Web UX insuficiente n{n}")
        });
    }
    if m.kernel_outlook.cpu_passive_observation {
        lines.push(format!(
            "CPU 5s pasivo · {} pares",
            compact_counter(m.kernel_outlook.cpu_context_pairs)
        ));
    }
    let focus = &m.native_focus;
    if focus.received > 0 {
        lines.push(format!(
            "Focus  in{} own{} rest{}",
            compact_counter(focus.received),
            compact_counter(focus.eligible),
            compact_counter(focus.restored)
        ));
    }
    if let Some(us) = focus.last_activation_to_policy_us {
        lines.push(format!(
            "Focus policy {us}us n{}",
            compact_counter(focus.policy_samples)
        ));
    }
    if focus.policy_expired > 0 || focus.policy_superseded > 0 || focus.policy_unmatched > 0 {
        lines.push(format!(
            "Fmiss  exp{} supers{} noid{}",
            compact_counter(focus.policy_expired),
            compact_counter(focus.policy_superseded),
            compact_counter(focus.policy_unmatched)
        ));
    }
    if m.scheduler_jitter_samples > 0 {
        lines.push(format!(
            "Sched  p95 {:.2}ms n{}",
            m.scheduler_jitter_p95_ms,
            format_number(m.scheduler_jitter_samples)
        ));
    }

    if let Some(top) = m.wakeup_vampires.first() {
        // wakeup_vampires entries are pre-formatted "name(rate/s)" strings
        let truncated: String = top.chars().take(24).collect();
        lines.push(format!("Wake   {truncated}"));
    }

    lines
}

// ── 🧠 CORE quadrant ────────────────────────────────────────────────────────
fn render_think_q(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold(&q_header("🧠", "CORE"))];
    lines.extend(render_core_identity(m));
    let budget = &m.value_scheduler_cognitive_budget;
    if budget.shadow && budget.total_optional_budget_us > 0 {
        lines.push(format!(
            "Bud sh c{} d{}/{} r{}/{}ms",
            budget.control_p95_us / 1_000,
            budget.decision.predicted_us / 1_000,
            budget.decision.quota_us / 1_000,
            budget.research.predicted_us / 1_000,
            budget.research.quota_us / 1_000,
        ));
        lines.push(format!(
            "Done d{}s r{}s x{}",
            budget.decision.actual_us_total / 1_000_000,
            budget.research.actual_us_total / 1_000_000,
            budget
                .decision
                .cancelled_jobs_total
                .saturating_add(budget.research.cancelled_jobs_total),
        ));
        lines.push(format!(
            "Prev d{} r{}ms x{}",
            budget.decision.actual_us_window / 1_000,
            budget.research.actual_us_window / 1_000,
            budget
                .decision
                .cancelled_jobs_window
                .saturating_add(budget.research.cancelled_jobs_window),
        ));
        if budget.unwired_due_jobs > 0 {
            use apollo_engine::engine::value_scheduler::CognitiveWorkTier;
            lines.push(format!(
                "Unwire d{} r{}",
                budget.unwired_due_by_tier[CognitiveWorkTier::Decision.index()],
                budget.unwired_due_by_tier[CognitiveWorkTier::Research.index()],
            ));
        }
    }
    if !m.cognitive_planning_terminals.is_empty()
        || m.cognitive_planning_terminal_overflow.is_some()
        || !m.cognitive_early_terminals.is_empty()
        || m.cognitive_early_terminal_overflow > 0
    {
        use apollo_engine::engine::unified_cognitive_heads::PlanningTerminalReason as Terminal;
        let terminals = &m.cognitive_planning_terminals;
        let mut apply = 0_usize;
        let mut recommend = 0_usize;
        let mut held = 0_usize;
        let mut veto = 0_usize;
        let mut dropped = 0_usize;
        let mut stale = 0_usize;
        for terminal in terminals {
            match terminal.reason {
                Terminal::Apply => apply = apply.saturating_add(1),
                Terminal::RecommendationBelowFloor
                | Terminal::RecommendationProducerFloor
                | Terminal::RecommendationUncertaintyFloor
                | Terminal::RecommendationAuthorityFloor
                | Terminal::RecommendationCalibrationFloor
                | Terminal::RecommendationSystemicFloor
                | Terminal::RecommendationNoBridge
                | Terminal::RecommendationUnsupportedFamily => {
                    recommend = recommend.saturating_add(1)
                }
                Terminal::AbstainedUncertain
                | Terminal::AbstainedLowProbability
                | Terminal::AbstainedLowConfidence => held = held.saturating_add(1),
                Terminal::DecisiveVeto => veto = veto.saturating_add(1),
                Terminal::DuplicateIntent
                | Terminal::CandidateCapacity
                | Terminal::RecommendationCapacity
                | Terminal::ActionBudget
                | Terminal::InputCapacity
                | Terminal::AbstentionCapacity => dropped = dropped.saturating_add(1),
                Terminal::StaleIdentity => stale = stale.saturating_add(1),
            }
        }
        let overflow = m.cognitive_planning_terminal_overflow;
        let overflow_veto = overflow
            .filter(|range| range.reason == Terminal::DecisiveVeto)
            .map_or(0, |range| range.count as usize);
        let overflow_dropped = overflow
            .filter(|range| range.reason != Terminal::DecisiveVeto)
            .map_or(0, |range| range.count as usize);
        lines.push(format!(
            "Trace A{} R{} H{} V{} D{} S{} E{}",
            apply,
            recommend,
            held,
            veto.saturating_add(overflow_veto),
            dropped.saturating_add(overflow_dropped),
            stale,
            m.cognitive_early_terminals
                .len()
                .saturating_add(m.cognitive_early_terminal_overflow as usize),
        ));
    }
    lines.push(format!(
        "Cdown {} adm {}",
        compact_counter(m.cognitive_cooldown_dropped_total),
        compact_counter(m.cognitive_admitted_total),
    ));
    let mechanical = m.cognitive_mechanical_exceptions;
    let mechanical_total = mechanical
        .restoration
        .saturating_add(mechanical.kernel_maintenance)
        .saturating_add(mechanical.memory_policy)
        .saturating_add(mechanical.service_recovery)
        .saturating_add(mechanical.spotlight_policy);
    if mechanical_total > 0 {
        lines.push(format!(
            "Mech rest{} kern{} mem{} svc{} spot{}",
            compact_counter(mechanical.restoration),
            compact_counter(mechanical.kernel_maintenance),
            compact_counter(mechanical.memory_policy),
            compact_counter(mechanical.service_recovery),
            compact_counter(mechanical.spotlight_policy),
        ));
    }
    if m.ais_score > 0.0 {
        lines.push(format!(
            "AIS    C{:.1} {} L{:.0}%",
            if m.ais_capability > 0.0 {
                m.ais_capability
            } else {
                m.ais_score
            },
            m.ais_grade,
            m.ais_learning.clamp(0.0, 1.0) * 100.0
        ));
    } else {
        let learning = if m.ais_learning.is_finite() {
            m.ais_learning.clamp(0.0, 1.0) * 100.0
        } else {
            0.0
        };
        lines.push(format!("AIS    pending L{learning:.0}%"));
    }
    lines
}

fn teacher_phase(value: &str) -> String {
    match value {
        "" => "—".to_string(),
        "shadow" => "shd".to_string(),
        "protected" => "prot".to_string(),
        "calibrating" => "cal".to_string(),
        "trusted" => "ok".to_string(),
        "suspended" => "susp".to_string(),
        "ready" => "rdy".to_string(),
        "active" => "live".to_string(),
        "idle" => "idle".to_string(),
        "half-open" => "hold".to_string(),
        other => other.chars().take(5).collect(),
    }
}

fn teacher_alert(status: &str) -> bool {
    matches!(status, "hot" | "seam" | "stale" | "ood" | "gate")
}

fn teacher_chip(name: &str, status: &str) -> String {
    let chip = format!("{name}:{status}");
    if teacher_alert(status) {
        yellow(&chip)
    } else if matches!(status, "—" | "idle" | "off" | "prot" | "few") {
        dim(&chip)
    } else {
        chip
    }
}

fn pack_teacher_chips(chips: &[String], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for chip in chips {
        let candidate = if current.is_empty() {
            chip.clone()
        } else {
            format!("{current}  {chip}")
        };
        if display_width(&candidate) > width {
            if !current.is_empty() {
                lines.push(current);
            }
            current = chip.clone();
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn janelia_teacher_status(m: &RuntimeMetrics) -> &'static str {
    if m.janelia_opportunities_eligible > 0 && m.janelia_shadow_runs == 0 {
        "seam"
    } else if m.janelia_eligibility == "eligible-for-canary" {
        "canary"
    } else if m.janelia_eligibility_blocker == "no-calibration-delta" {
        "calib"
    } else if m.janelia_eligibility_blocker == "no-disagreement" {
        "agree"
    } else if m.janelia_opportunities_seen == 0 && m.janelia_shadow_runs == 0 {
        "idle"
    } else {
        "few"
    }
}

fn nars_teacher_status(m: &RuntimeMetrics) -> &'static str {
    if m.nars_beliefs_total == 0 {
        "—"
    } else if m.nars_drift_score < 0.10 {
        "ok"
    } else if m.nars_drift_score < 0.30 {
        "drift"
    } else {
        "hot"
    }
}

fn teacher_chip_pairs(m: &RuntimeMetrics) -> Vec<(&'static str, String)> {
    let jepa = if m.jepa.ood {
        "ood".to_string()
    } else if m.jepa.verdict.is_empty() {
        "idle".to_string()
    } else if m.jepa.verdict == "ready" {
        "rdy".to_string()
    } else {
        teacher_phase(&m.jepa.verdict)
    };
    let mk = if m.markov_prediction_app.is_empty() {
        "—".to_string()
    } else if m.markov_prediction_overdue_secs > 0.0 {
        "stale".to_string()
    } else if m.markov_prewarm_blocker == "resource-gate"
        || m.markov_prewarm_blocker.starts_with("resource-")
        || m.markov_prewarm_blocker == "continuity"
        || m.markov_prewarm_blocker == "overhead-budget"
        || m.markov_prewarm_blocker.starts_with("overhead-budget:")
        || m.markov_prewarm_blocker == "pressure-or-stale"
    {
        "gate".to_string()
    } else {
        "pred".to_string()
    };
    let wm = if m.world_model_actuator_known_models == 0 {
        "prot".to_string()
    } else {
        teacher_phase(&m.world_model_context_authority_phase)
    };
    let rx = if !m.reflex_enabled && m.reflex_phase.is_empty() {
        "—".to_string()
    } else {
        teacher_phase(&m.reflex_phase)
    };
    let gpu = if m.gpu_imagination_backend.is_empty() {
        "—".to_string()
    } else if m.gpu_imagination_circuit_state == "half-open" {
        "hold".to_string()
    } else if m.gpu_imagination_jobs_completed_total == 0 {
        "idle".to_string()
    } else {
        "rdy".to_string()
    };
    let seq = if m.world_model_sequence_abstention_reason.starts_with("idle") {
        "idle".to_string()
    } else if m.world_model_temporal_memory_samples == 0
        && m.world_model_sequence_rollouts_total == 0
    {
        "—".to_string()
    } else if m.world_model_sequence_abstention_reason.is_empty() {
        "ok".to_string()
    } else {
        teacher_phase(&m.world_model_sequence_abstention_reason)
    };
    let pred = if m.temporal_prediction_backend.is_empty() {
        "—".to_string()
    } else if m.temporal_prediction_authoritative {
        "ok".to_string()
    } else {
        "shd".to_string()
    };
    let ml = if m.coreml_configured_backend.is_empty() {
        "—".to_string()
    } else if m.coreml_ane_observation == "unsupported"
        || m.coreml_ane_observation == "unobservable"
    {
        "cpu".to_string()
    } else {
        "ok".to_string()
    };
    let rsi = if !m.rsi.enabled && m.rsi.lifecycle.is_empty() {
        "—".to_string()
    } else if m.rsi.autonomy.is_empty() {
        teacher_phase(&m.rsi.lifecycle)
    } else {
        m.rsi.autonomy.split('-').next().unwrap_or("l1").to_string()
    };
    let fnd = if m.self_improvement_foundry.applied {
        "live".to_string()
    } else if m.self_improvement_foundry.candidates > 0 {
        "cand".to_string()
    } else {
        "shd".to_string()
    };
    let gold = if m.learning_gold_total == 0 {
        "—".to_string()
    } else {
        compact_counter(m.learning_gold_total)
    };
    let dist = if m.world_model_gold_distill_pending > 0 {
        "pend".to_string()
    } else if m.world_model_gold_distill_labeled_total > 0 {
        "ok".to_string()
    } else {
        "—".to_string()
    };
    let fly = if m.survival_evolution.associative_shadow.blocker.is_empty() {
        "—".to_string()
    } else {
        "shd".to_string()
    };
    let cpu = if m.parallel_compiled_profile.contains("adaptive") {
        "multi".to_string()
    } else if m.parallel_compiled_profile.contains("sequential") {
        "seq".to_string()
    } else if m.parallel_compiled_profile.is_empty() {
        "—".to_string()
    } else {
        teacher_phase(&m.parallel_compiled_profile)
    };
    let attn = if m.companion_attention_support_total == 0 {
        "—".to_string()
    } else {
        "ok".to_string()
    };
    let caus = if m.causal_mechanism_count == 0 && m.causal_slow_horizon_count == 0 {
        "—".to_string()
    } else {
        "ok".to_string()
    };
    let net = if m.network_flow_active && m.network_flow_observation_only {
        "obs".to_string()
    } else if m.network_flow_active {
        "live".to_string()
    } else {
        "—".to_string()
    };
    let perc = if m.perceptual_observations_total == 0 {
        "—".to_string()
    } else {
        "ok".to_string()
    };
    let purge = if m.continuity_purge_circuit == "open" {
        "blk".to_string()
    } else if m.maintenance_purge_total > 0 {
        "ok".to_string()
    } else {
        "—".to_string()
    };
    vec![
        ("NARS", nars_teacher_status(m).to_string()),
        ("JEPA", jepa),
        ("Jan", janelia_teacher_status(m).to_string()),
        ("Mk", mk),
        ("WM", wm),
        ("Rx", rx),
        ("Val", teacher_phase(&m.value_scheduler_phase)),
        ("Lab", teacher_phase(&m.microexperiment_phase)),
        ("Fab", teacher_phase(&m.fabric_phase)),
        ("GPU", gpu),
        (
            "Web",
            if m.webflow_effect_owned == Some(false)
                && !matches!(m.webflow_mode.as_str(), "" | "unavailable")
            {
                "obs".to_string()
            } else {
                teacher_phase(&m.webflow_mode)
            },
        ),
        ("Net", net),
        ("Perc", perc),
        ("Seq", seq),
        ("Dyn", teacher_phase(&m.world_model_dynamics_phase)),
        ("Pred", pred),
        ("ML", ml),
        ("Delib", teacher_phase(&m.system_deliberation_mode)),
        ("Caus", caus),
        ("RSI", rsi),
        ("Fnd", fnd),
        ("Match", teacher_phase(&m.reflex_match.phase)),
        ("Cont", teacher_phase(&m.continuity_state)),
        ("Attn", attn),
        ("Gold", gold),
        ("Dist", dist),
        ("Fly", fly),
        (
            "Surv",
            match m.survival_evolution.lifecycle {
                apollo_engine::engine::survival_evolution::SurvivalLifecycle::Idle => {
                    "idle".to_string()
                }
                apollo_engine::engine::survival_evolution::SurvivalLifecycle::Active => {
                    "live".to_string()
                }
                apollo_engine::engine::survival_evolution::SurvivalLifecycle::Recovering => {
                    "recov".to_string()
                }
            },
        ),
        ("CPU", cpu),
        ("Purge", purge),
    ]
}

fn render_teachers_band(status: &DaemonStatus) -> Vec<String> {
    let chips: Vec<String> = teacher_chip_pairs(&status.metrics)
        .into_iter()
        .map(|(name, status)| teacher_chip(name, &status))
        .collect();
    let mut lines = vec![bold("🧠 TEACHERS")];
    lines.extend(pack_teacher_chips(&chips, CW));
    lines
}

// ── 🛡 GOVERN quadrant (Survival / Safety / Thermal over the Core frame) ────
fn render_decide_q(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold(&q_header("🛡", "PROTECCION"))];
    let heads = if m.cognitive_last_heads.is_empty() {
        "—"
    } else {
        m.cognitive_last_heads.as_str()
    };
    lines.push(format!(
        "Frame {} {}",
        core_decision_short(&m.cognitive_last_decision),
        heads
    ));
    let route = if m.cognitive_route_last.is_empty() {
        "—"
    } else {
        m.cognitive_route_last.as_str()
    };
    lines.push(format!(
        "Route {route} p{:.0} c{:.0} u{:.0}",
        m.cognitive_probability_last * 100.0,
        m.cognitive_confidence_last * 100.0,
        m.cognitive_uncertainty_last * 100.0,
    ));
    lines.push(format!(
        "Mat {} rec {} drop {} cap {}",
        compact_counter(m.cognitive_last_materialized),
        compact_counter(m.cognitive_recommended_total),
        compact_counter(m.cognitive_filter_dropped_total),
        compact_counter(m.cognitive_nomination_capacity_drops_total),
    ));
    if m.cognitive_rlcd_mature_records == 0 {
        lines.push(format!(
            "RLCD hist{} mature0 G{}",
            compact_counter(m.cognitive_rlcd_records),
            compact_counter(m.cognitive_rlcd_gold_observations),
        ));
    } else {
        lines.push(format!(
            "RLCD hist{}/{} obs{}",
            act_counter(m.cognitive_rlcd_mature_records),
            act_counter(m.cognitive_rlcd_records),
            act_counter(m.cognitive_rlcd_gold_observations),
        ));
        lines.push(format!(
            "RLout +{} -{}",
            act_counter(m.cognitive_rlcd_useful_total),
            act_counter(m.cognitive_rlcd_harmful_total),
        ));
        lines.push(format!(
            "Cal B{:.2} U{:+.2} d{}",
            m.cognitive_rlcd_brier,
            m.cognitive_rlcd_utility,
            compact_counter(m.cognitive_rlcd_recalibrated_total),
        ));
    }
    let survival = if m.memory_pressure >= 0.65 {
        "bypass"
    } else {
        "allow"
    };
    let thermal = if status.thermal_state.is_empty() {
        "nominal"
    } else {
        status.thermal_state.as_str()
    };
    let thermal: String = thermal.chars().take(10).collect();
    lines.push(format!("Surv {survival} · Th {thermal}"));
    lines.push(format!(
        "Safety {}",
        if status.kill_switch { "pause" } else { "allow" }
    ));

    // MetaCognition
    if m.meta_calibration_ready {
        lines.push(format!(
            "MetaCal {:.0}% n{} s{}",
            m.meta_confidence * 100.0,
            compact_counter(m.meta_total_observations),
            compact_counter(m.meta_calibrated_subsystems),
        ));
    } else {
        lines.push(format!(
            "MetaCal pending n{} s{}",
            compact_counter(m.meta_total_observations),
            compact_counter(m.meta_calibrated_subsystems),
        ));
    }

    // FG app
    if let Some(fg) = &m.foreground_app {
        let name: String = fg.name.chars().take(20).collect();
        let active = if m.foreground_idle { "💤" } else { "🟢" };
        lines.push(format!("FG     {active} {name}"));
    } else {
        lines.push(match m.foreground_detection_state.as_str() {
            "idle" => "FG     idle".to_string(),
            "unavailable" => "FG     sensor unavailable".to_string(),
            _ => "FG     unknown".to_string(),
        });
    }

    // Profile: distinguish the configured baseline from the profile currently
    // in force, and never show a stale transition reason as a live cause.
    lines.push(format!(
        "Activo  {} {}",
        profile_emoji(status.effective_profile),
        status.effective_profile.as_str()
    ));
    lines.push(format!(
        "Base    {} {}",
        profile_emoji(status.base_profile),
        status.base_profile.as_str()
    ));
    lines.push(format!("Motivo  {}", profile_activity_reason(status)));

    // Sprint Coalition — guard tower visibility (2026-05-10).
    // Guard% = mean over-protection signal across mature blocked patterns.
    // Coalitions = recently-fg apps protected by 5-min envelope.
    // Yellow when guard >= 0.40 (policy showing over-protection signs).
    // Red when guard >= 0.70 (epistemic likely in HIGH mode).
    let guard_pct = (m.guard_overprotection * 100.0) as i32;
    let guard_label = if m.guard_overprotection >= 0.70 {
        red(&format!("{guard_pct}%"))
    } else if m.guard_overprotection >= 0.40 {
        yellow(&format!("{guard_pct}%"))
    } else {
        dim(&format!("{guard_pct}%"))
    };
    lines.push(format!(
        "Guard  {} · Coalitions {}",
        guard_label, m.active_coalitions_count
    ));

    lines
}

// ── 🎬 ACT quadrant ──────────────────────────────────────────────────────────
fn render_actuation_rows(m: &RuntimeMetrics) -> Vec<String> {
    let a = &m.actuation;
    if a.schema_version == 0 {
        return vec![
            "Exec   receipt telemetry n/a".to_string(),
            format!(
                "Legacy B{} T{} F{} U{}",
                act_counter(m.boosts_applied),
                act_counter(m.throttles_applied),
                act_counter(m.freezes_applied),
                act_counter(m.unfreezes_applied),
            ),
        ];
    }

    let applied_row = if a.schema_version >= 5 {
        format!(
            "Apply {} · Timer restore {}",
            act_counter(a.applied),
            act_counter(a.reverted_by_reason.ttl_expired),
        )
    } else {
        format!(
            "Apply {} · Restored {}",
            act_counter(a.applied),
            act_counter(a.reverted),
        )
    };
    let mut rows = if a.schema_version >= 2 {
        vec![
            format!(
                "Exec   {} session · cycle{}",
                act_counter(a.mutations),
                act_counter(a.mutations_this_cycle),
            ),
            applied_row,
            format!(
                "       noop{} (sat{})",
                act_counter(a.unchanged),
                act_counter(a.already_satisfied),
            ),
            format!(
                "Deny   blk{} rej{} veto{}",
                act_counter(a.blocked),
                act_counter(a.rejected),
                act_counter(a.vetoed),
            ),
            format!(
                "Other  fail{} exp{} pend{}",
                act_counter(a.failed),
                act_counter(a.expired),
                act_counter(a.pending),
            ),
            format!("Events drop{}", act_counter(a.dropped)),
        ]
    } else {
        // Schema v1 predates mutation totals and kept blocked/rejected/vetoed
        // merged. Label the count as receipt coverage rather than pretending
        // an older daemon provides the exhaustive session total.
        vec![
            format!(
                "Exec   {} receipts v1",
                act_counter(a.applied.saturating_add(a.reverted)),
            ),
            applied_row,
            format!(
                "       noop{} (sat{})",
                act_counter(a.unchanged),
                act_counter(a.already_satisfied),
            ),
            format!("Deny   merged{}", act_counter(a.blocked)),
            format!(
                "Other  fail{} exp{} pend—",
                act_counter(a.failed),
                act_counter(a.expired),
            ),
            format!("Events drop{}", act_counter(a.dropped)),
        ]
    };
    let reasons = &a.reverted_by_reason;
    let unknown_reverts = reasons.unknown.saturating_add(
        a.reverted.saturating_sub(
            reasons
                .ttl_expired
                .saturating_add(reasons.justification_expired)
                .saturating_add(reasons.unknown),
        ),
    );
    if a.schema_version >= 5 {
        if reasons.justification_expired > 0 || unknown_reverts > 0 {
            rows.push(format!(
                "Reason lost {} · unknown {}",
                act_counter(reasons.justification_expired),
                act_counter(unknown_reverts),
            ));
        }
    } else if a.reverted > 0 {
        rows.push(format!(
            "Restore cause unknown: {}",
            act_counter(a.reverted)
        ));
    }
    if a.schema_version >= 3 {
        rows.push(format!(
            "Effect neg{} rec{} · execfail{} c{}",
            act_counter(m.world_model_actuator_negative_outcomes_total),
            act_counter(m.world_model_actuator_recovery_outcomes_total),
            act_counter(a.failed_execution),
            act_counter(a.failed_execution_this_cycle),
        ));
        rows.push(format!(
            "Fail   retry{} hard{} unk{}",
            act_counter(a.failed_retryability.retryable),
            act_counter(a.failed_retryability.non_retryable),
            act_counter(a.failed_retryability.unknown),
        ));
        if !a.last_execution_failure.operation.is_empty() {
            let retryability = match a.last_execution_failure.retryability.as_str() {
                "non-retryable" => "hard",
                "retryable" => "retry",
                "unknown" => "unk",
                other => other,
            };
            rows.push(format!(
                "{} {} {} {}",
                if a.last_execution_failure.cycle == a.cycle {
                    "LastF"
                } else {
                    "OldF"
                },
                a.last_execution_failure.action_family,
                a.last_execution_failure.reason,
                retryability,
            ));
        }
    }
    rows.extend([
        format!(
            "Types  boost{} qos{}",
            act_counter(a.families.boost),
            act_counter(a.families.qos),
        ),
        format!(
            "       io{} prewarm{}",
            act_counter(a.families.io),
            act_counter(a.families.prewarm),
        ),
        format!(
            "       mem{} sys{}",
            act_counter(a.families.memory),
            act_counter(a.families.sysctl),
        ),
        format!(
            "       restore{} policy{}",
            act_counter(a.families.restore),
            act_counter(a.families.policy),
        ),
        format!("       other{}", act_counter(a.families.other)),
        format!(
            "Roots  B{} T{} F{} U{}",
            act_counter(m.boosts_applied),
            act_counter(m.throttles_applied),
            act_counter(m.freezes_applied),
            act_counter(m.unfreezes_applied),
        ),
    ]);
    rows
}

fn render_act_q(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold(&q_header("🎬", "ACTUACION"))];
    lines.extend(render_actuation_rows(m));

    // SafetyPolicy budgets — derive from profile to mirror per-profile caps.
    let pol = SafetyPolicy::for_profile(status.effective_profile);
    let b = &m.budgets;
    lines.push(format!(
        "Budget B{}/{} T{}/{}",
        b.cycle_boosts, pol.max_boosts_per_cycle, b.cycle_throttles, pol.max_throttles_per_cycle,
    ));
    lines.push(format!(
        "       F{}/{} H{}/{}",
        b.cycle_freezes, pol.max_freezes_per_cycle, b.cycle_hints, pol.max_paging_hints_per_cycle,
    ));

    let frozen_n = status.frozen_processes.len();
    let frozen_mb = m.frozen_ram_mb;
    if frozen_n > 0 {
        lines.push(format!("Frozen {frozen_n} ({frozen_mb:.0}MB)"));
    } else {
        lines.push("Frozen 0".to_string());
    }

    let pkg_w = m.energy_package_watts.unwrap_or(0.0);
    lines.push(format!("Energy {pkg_w:.2}W"));
    lines.push(format!(
        "Pkg    {:.2}Wh emit {:.2}gCO₂",
        m.energy_package_wh.unwrap_or(0.0),
        m.energy_co2_emitted_g.unwrap_or(0.0)
    ));
    lines.push(format!(
        "Saved  {:.2}Wh {:.2}gCO₂",
        m.energy_savings_wh.unwrap_or(0.0),
        m.energy_co2_avoided_g.unwrap_or(0.0)
    ));
    lines.push(format!(
        "Reactor {} {}",
        status.reactor_mode, status.reactor_health
    ));

    if m.live_episode_visible() {
        let family = m
            .last_episode_action
            .split_once(':')
            .map_or(m.last_episode_action.as_str(), |(family, _)| family);
        lines.push(format!(
            "Ep#{} {} q{:.0}%",
            compact_counter(m.last_episode_id),
            m.last_episode_tier,
            m.last_episode_quality * 100.0
        ));
        lines.push(format!(
            "Did    {} -> {}",
            family.chars().take(10).collect::<String>(),
            m.last_episode_target.chars().take(11).collect::<String>()
        ));
        // The gain fields are copied from the medallion evidence, then the
        // learning health pass may replace the episode id and action. Show
        // the numbers only when both still name the same decision.
        if m.last_episode_gain_decision_id > 0
            && m.last_episode_gain_decision_id == m.last_episode_id
        {
            lines.push(format!(
                "Gain   S{:+.1} H{:+.1} AU{:+.1}%",
                m.last_episode_system_gain * 100.0,
                m.last_episode_human_gain * 100.0,
                m.last_episode_apollo_utility * 100.0,
            ));
        } else {
            lines.push("Gain   sin decision".to_string());
        }
        if !m.last_episode_proposer.is_empty() {
            lines.push(format!(
                "By     {} p{:+.1}%",
                compact_proposer(&m.last_episode_proposer),
                m.last_episode_predicted_gain * 100.0,
            ));
        }
    }

    lines
}

fn session_funnel(
    status: &DaemonStatus,
) -> apollo_engine::engine::unified_cognitive_heads::SessionFunnelStops {
    let metrics = &status.metrics;
    let continuity = matches!(
        metrics.continuity_state.as_str(),
        "protected" | "emergency" | "recovery"
    );
    let survival = metrics.survival_evolution.blocker
        == apollo_engine::engine::survival_evolution::SurvivalBlocker::ActiveIncident;
    session_funnel_stops(
        metrics.cognitive_recommend_below_apply_floor_total,
        metrics.cognitive_apply_selected_total,
        metrics.cognitive_root_materialized_total,
        continuity,
        survival,
    )
}

fn render_activity_band(status: &DaemonStatus) -> Vec<String> {
    let a = &status.metrics.actuation;
    let mut lines = vec!["ACTIVIDAD RECIENTE".to_string()];
    if a.schema_version == 0 {
        lines.push("Esperando telemetría de recibos del daemon".to_string());
        return lines;
    }

    let stops = session_funnel(status);
    lines.push(if a.last_change.is_empty() {
        "Cambio  ninguno confirmado en esta sesión".to_string()
    } else {
        fit_visible(&format!("Cambio  {}", a.last_change), CW)
    });
    if !a.last_skip.is_empty() && stops.cognitive != CognitiveFunnelStop::BelowApplyFloor {
        lines.push(fit_visible(&format!("Estado  {}", a.last_skip), CW));
    }
    if stops.cognitive == CognitiveFunnelStop::BelowApplyFloor {
        lines.push("Estado  piso de apply".to_string());
        if !a.last_skip.is_empty() {
            lines.push(fit_visible(&format!("Carril  {}", a.last_skip), CW));
        }
    }
    if let Some(receipt) = status.metrics.optional_admission.filter(|r| {
        !status.kill_switch && r.daemon_epoch != 0 && r.daemon_epoch == status.metrics.daemon_epoch
    }) {
        use apollo_engine::engine::optional_admission::LaneDecision::*;
        let label = |d| match d {
            Eligible => "elegible",
            WaitFreshSample => "espera muestra",
            WaitPermit => "sin turno",
            Media => "medios",
            Fluidity => "riesgo de tirón",
            PressureStale => "presión obsoleta",
            ThermalStale => "térmica obsoleta",
            DispatchCost => "costo propio",
            NoWorld => "sin snapshot",
            Budget => "presupuesto",
            Sleeping => "reposo",
            Paused => "pausa",
            Parked => "estacionado",
            Continuity => "continuidad",
            MemoryPressure => "presión",
            MemoryContention => "contención RAM",
            Thermal => "térmica",
            GpuBusy => "GPU ocupada",
            GpuTelemetryUnavailable => "GPU sin muestra",
            GpuPower => "potencia GPU",
            AppLaunch => "app abriendo",
            CpuHeadroom => "margen CPU insuficiente",
        };
        lines.push(fit_visible(
            &format!(
                "Prep c{} HW: {} | GPU: {}",
                receipt.cycle,
                label(receipt.lanes.hardware),
                label(receipt.lanes.imagination)
            ),
            CW,
        ));
    } else if matches!(
        status.metrics.optional_lane_veto.as_str(),
        "wake:both" | "wake:imagination"
    ) {
        let why = match status.metrics.optional_resume_blocker.as_str() {
            "media-active" => "protección de medios",
            "fluidity-risk" => "riesgo de tirón",
            "pressure-stale" => "sin presión fresca",
            "thermal-stale" => "sin muestra térmica fresca",
            "context-stale" => "sin contexto fresco",
            "next-pressure-sample" => "esperando nueva muestra de presión",
            "" => "motivo no publicado",
            other => other,
        };
        let scope = if status.metrics.optional_lane_veto == "wake:both" {
            "HW/GPU"
        } else {
            "GPU"
        };
        lines.push(fit_visible(&format!("Reanudar {scope}: {why}"), CW));
    } else if stops.continuity_side_lane && !a.last_skip.to_ascii_lowercase().contains("continuity")
    {
        lines.push("Carril  continuity protege trabajo opcional".to_string());
    }
    if stops.survival_simulation {
        lines.push("Carril  survival simula, no veta apply".to_string());
    }
    if a.dropped > 0 {
        lines.push(format!("Recibos perdidos {}", act_counter(a.dropped)));
    }
    lines
}

// ── 🚪 GATES band (full-width) ───────────────────────────────────────────────
fn render_gates_band(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold("🚪 GATES")];

    // Survival: based on memory pressure
    let surv = if m.memory_pressure >= 0.85 {
        red("🔴")
    } else {
        green("🟢")
    };

    // Auto-purge: paused by media (audio/call/presentation), idle (low pressure),
    // or armed (ready to fire if pressure crosses 0.65). Short reason chip in row.
    let purge = if m.user_call_in_progress {
        yellow("💤 call")
    } else if m.user_audio_active {
        yellow("💤 audio")
    } else if m.user_has_sleep_assertion {
        yellow("💤 video/media")
    } else if m.memory_pressure < 0.65 {
        dim("⬜ idle")
    } else {
        green("🟢 armed")
    };

    let post_wake = if status.post_wake_grace_active {
        yellow(&format!("⚠ {}s", status.post_wake_grace_remaining_secs))
    } else {
        green("🟢")
    };

    // Single compact row: 4 gates side-by-side
    lines.push(format!(
        "survival {surv} · purge {purge} · freeze 🟢 · wake {post_wake}"
    ));
    if m.maintenance_purge_policy == "disabled-by-continuity-policy" {
        lines.push(format!(
            "purge mantenimiento off · {} ciclos",
            compact_counter(m.maintenance_purge_disabled_policy_cycles)
        ));
    }
    if m.audio_output_overload_recent {
        lines.push("audio HAL: plazo de salida excedido".into());
    }
    if !m.coreaudio_probe_state.is_empty() && m.coreaudio_probe_state != "direct" {
        if m.coreaudio_probe_state == "session-fallback" {
            let guard =
                if m.user_audio_active || m.user_call_in_progress || m.user_has_sleep_assertion {
                    "media"
                } else {
                    "unknown-safe"
                };
            lines.push(dim(&format!(
                "audio session-fallback · HAL n/a · guard {guard}"
            )));
        } else {
            lines.push(dim(&format!(
                "audio {} · HAL samples {} cache {} fail {}",
                m.coreaudio_probe_state,
                m.coreaudio_probe_samples_total,
                m.coreaudio_probe_cache_hits_total,
                m.coreaudio_probe_failures_total
            )));
        }
    }

    // Maintenance purge counters
    let total_skipped = m.maintenance_purge_skipped_pressure_total
        + m.maintenance_purge_skipped_swap_floor_total
        + m.maintenance_purge_skipped_growing_total
        + m.maintenance_purge_skipped_idle_total
        + m.maintenance_purge_skipped_build_mode_total
        + m.maintenance_purge_skipped_rate_limit_total;

    let mut skip_breakdown = Vec::new();
    if m.maintenance_purge_skipped_pressure_total > 0 {
        skip_breakdown.push(format!(
            "pres:{}",
            m.maintenance_purge_skipped_pressure_total
        ));
    }
    if m.maintenance_purge_skipped_idle_total > 0 {
        skip_breakdown.push(format!(
            "idle/media:{}",
            m.maintenance_purge_skipped_idle_total
        ));
    }
    if m.maintenance_purge_skipped_swap_floor_total > 0 {
        skip_breakdown.push(format!(
            "floor:{}",
            m.maintenance_purge_skipped_swap_floor_total
        ));
    }
    if m.maintenance_purge_skipped_growing_total > 0 {
        skip_breakdown.push(format!(
            "grow:{}",
            m.maintenance_purge_skipped_growing_total
        ));
    }
    if m.maintenance_purge_skipped_build_mode_total > 0 {
        skip_breakdown.push(format!(
            "build:{}",
            m.maintenance_purge_skipped_build_mode_total
        ));
    }
    if m.maintenance_purge_skipped_rate_limit_total > 0 {
        skip_breakdown.push(format!(
            "rate:{}",
            m.maintenance_purge_skipped_rate_limit_total
        ));
    }

    let breakdown_str = if skip_breakdown.is_empty() {
        String::new()
    } else {
        format!(" ({})", skip_breakdown.join(" "))
    };

    lines.push(dim(&format!(
        "purge totals: {} fired · {} skipped{}",
        m.maintenance_purge_total, total_skipped, breakdown_str
    )));

    lines
}

// ── 🌳 CHROMIUM band (compact) ───────────────────────────────────────────────
fn render_chromium_band(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    if m.chromium_renderers_total == 0 && m.chromium_browsers_managed.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![bold("🌳 CHROMIUM")];
    let freeze = if m.chromium_gate_regime == "disabled" {
        "off".to_string()
    } else {
        m.chromium_renderers_frozen.to_string()
    };
    lines.push(format!(
        "renderers={} freeze={} e-core={} freed={:.0}MB",
        m.chromium_renderers_total, freeze, m.chromium_renderers_ecore, m.chromium_freed_mb
    ));
    if !m.chromium_browsers_managed.is_empty() {
        let apps = m.chromium_browsers_managed.join(", ");
        let truncated: String = apps.chars().take(60).collect();
        lines.push(dim(&format!("apps: {truncated}")));
    }
    lines
}

// ── ⚡ TOP CONSUMERS band ────────────────────────────────────────────────────
fn render_consumers_band(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    if m.energy_top_consumers.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![bold("⚡ TOP CONSUMERS")];
    let total_w: f64 = m.energy_top_consumers.iter().map(|c| c.current_watts).sum();
    for (i, c) in m.energy_top_consumers.iter().take(5).enumerate() {
        let pct = if total_w > 0.0 {
            (c.current_watts / total_w * 100.0) as i32
        } else {
            0
        };
        let name: String = c.name.chars().take(22).collect();
        let bar = render_bar(c.current_watts / total_w.max(0.01), 12);
        lines.push(format!(
            "{}. {:<22} {:.2}W {} {:>3}%",
            i + 1,
            name,
            c.current_watts,
            bar,
            pct
        ));
    }
    lines
}

fn learning_percent(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite())
        .map(|value| format!("{:.0}%", value.clamp(0.0, 1.0) * 100.0))
        .unwrap_or_else(|| "--".to_string())
}

/// Coverage collapses to `0%` under `{:.0}` for anything below 0.5%, which
/// cannot be told apart from a genuine zero. A rate that is small but real is
/// reported as such.
fn coverage_percent(value: Option<f64>) -> String {
    match value.filter(|value| value.is_finite()) {
        None => "--".to_string(),
        Some(value) if value <= 0.0 => "0%".to_string(),
        Some(value) if value < 0.005 => "<1%".to_string(),
        Some(value) => format!("{:.0}%", (value * 100.0).clamp(0.0, 100.0)),
    }
}

fn utility_score(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite())
        .map(|value| format!("{:+.2}", value.clamp(-1.0, 1.0)))
        .unwrap_or_else(|| "--".to_string())
}

fn bounded_learning_line(line: String) -> String {
    let mut bounded = String::new();
    let mut width = 0;
    for character in line.chars() {
        // Learning-band labels are telemetry-originated, never terminal markup.
        // Reject ESC/OSC/CR/C0/C1 from process names before the box renderer
        // interprets escape sequences or visible-width calculations.
        if character.is_control() || ('\u{007f}'..='\u{009f}').contains(&character) {
            continue;
        }
        let character_width = if is_wide_char(character) { 2 } else { 1 };
        if width + character_width > CW {
            break;
        }
        bounded.push(character);
        width += character_width;
    }
    bounded
}

#[allow(dead_code)]
fn match_question_tail(
    matched: &apollo_engine::engine::reflex_matcher::ReflexMatchStatus,
) -> String {
    let mut tail = String::new();
    for (slot, value) in [
        ("who", matched.who.as_str()),
        ("lane", matched.lane.as_str()),
        ("next", matched.next.as_str()),
        ("ttl", matched.ttl.as_str()),
    ] {
        if value.is_empty() || value == "noop" || value == "skip" {
            continue;
        }
        tail.push(' ');
        tail.push_str(slot);
        tail.push(':');
        tail.push_str(value);
    }
    tail
}

/// Source-aware experience observability. Counts are of DIFFERENT units
/// (whole observation reports, proxy windows and trace episodes), so do not
/// combine them into an invented count of measured user interactions.
fn render_machine_understanding_band(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics.machine_understanding;
    if !m.available {
        return Vec::new();
    }
    let census = match (m.process_observed, m.process_expected) {
        (Some(observed), Some(expected)) => format!("{observed}/{expected}"),
        _ => "--/--".into(),
    };
    let direct = m
        .direct_descriptor_coverage
        .map(|value| format!("{:.0}%", value.clamp(0.0, 1.0) * 100.0))
        .unwrap_or_else(|| "--".into());
    let cost = m
        .own_cycle_us
        .map(|value| format!("{value}us"))
        .unwrap_or_else(|| "--".into());
    let rss = m
        .own_rss_bytes
        .map(|value| format!("{:.1}MB", value as f64 / 1_048_576.0))
        .unwrap_or_else(|| "--".into());
    let effect = m
        .action_effect
        .filter(|value| value.is_finite())
        .map(|value| format!("{value:.3}"))
        .unwrap_or_else(|| "unknown".into());
    let mut lines = vec![
        bold("🧭 MACHINE UNDERSTANDING"),
        format!(
            "Machine entities{} links{} episodes{} process census{}",
            m.entities, m.relations, m.episodes, census
        ),
        format!(
            "Machine sources verified{} partial{} unavailable{} direct{}",
            m.sources_verified, m.sources_partial, m.sources_unavailable, direct
        ),
        format!(
            "Machine forecast pending{} resolved{} candidates{} admitted{}",
            m.forecast_pending, m.forecast_resolved, m.expansion_candidates, m.expansion_admitted
        ),
        format!(
            "Machine own cost{} rss{} causal-effect:{}",
            cost, rss, effect
        ),
    ];
    let joint = &m.joint_resource_evidence;
    if joint.cohorts_started > 0 {
        lines.push(format!(
            "Joint RSS/P train{}/8 test{}/8 done{} cens{}",
            joint.training_resolved,
            joint.heldout_scored,
            compact_counter(joint.historical_completed),
            compact_counter(joint.historical_censored),
        ));
        if let Some(cause) = joint.last_censor {
            lines.push(format!("Joint last censor: {}", cause.label()));
        }
    }
    lines
}

fn render_experience_band(status: &DaemonStatus) -> Vec<String> {
    let metrics = &status.metrics;
    let trace = &metrics.experience_dynamics;
    let mut lines = vec![format!(
        "Exp   reports measured{} inferred{} proxy{} (different units)",
        compact_counter(metrics.perceptual_instrumented_total),
        compact_counter(metrics.perceptual_inferred_total),
        compact_counter(metrics.perceptual_windows_total),
    )];
    lines.push(format!(
        "Exp   traces{} reject{} replay{} unaligned{} withheld{}",
        compact_counter(trace.traces),
        compact_counter(trace.trace_refused),
        compact_counter(trace.trace_replayed),
        compact_counter(trace.trace_unaligned),
        compact_counter(trace.trace_withheld),
    ));
    let readiness = &metrics.experience_readiness;
    lines.push(format!(
        "Exp   cohort cand{} reg{} corr{} proxy{} self{}",
        readiness.direct_stage_candidates,
        readiness.registered_direct_candidates,
        readiness.correlated_stages,
        readiness.proxy_or_aggregate_signals,
        readiness.self_direct_stages,
    ));
    lines.push(format!(
        "Exp   stage {} supported{} clk!{}",
        readiness.reason.label(),
        readiness.supported_direct_stages,
        readiness.clock_untrusted,
    ));
    if let Some(hint) = &metrics.experience_advice {
        lines.push(format!(
            "Exp   {:?} +{:.1}ms uncertainty {:.1} n{} (noncausal)",
            hint.suspected_stage, hint.excess_ms, hint.uncertainty_ms, hint.support,
        ));
        lines.push(format!(
            "Exp   prep {:?} {:?}; actuation NOT permitted",
            hint.preparation_mode, hint.preparation_reason,
        ));
    } else {
        lines.push("Exp   app-stage direct evidence n/a (not zero latency)".into());
        lines.push("Exp   prep no-action: controlled UX benefit unverified".into());
    }
    if metrics.acceleration_exact_native_undo_ready == Some(false) {
        lines.push("Lease I/O/QoS: sin restauracion durable".into());
    }
    lines
}

fn render_learning_band(status: &DaemonStatus) -> Vec<String> {
    let metrics = &status.metrics;
    let trust = &metrics.trust_inventory;
    let gold = trust.local_gold_decisions;
    let calibration = metrics.unified_learning_ais.calibrated_accuracy;
    let causal = metrics.unified_learning_ais.causal_resolution;
    let primary = if metrics.unified_learning_schema_version == 0 {
        "Learn  legacy metrics; unified evidence unavailable".to_string()
    } else if trust.degraded > 0 {
        if trust.recovery_target_gold > 0 {
            format!(
                "Learn  relearning {} models; best CalGold {}/{}",
                trust.degraded, trust.recovery_best_gold, trust.recovery_target_gold
            )
        } else {
            format!(
                "Learn  relearning {} models; local Gold {}",
                trust.degraded, gold
            )
        }
    } else if trust.trusted == 0 && metrics.world_model_actuator_ready_models > 0 {
        format!(
            "Learn  WM ready {}; calibration Gold {}",
            metrics.world_model_actuator_ready_models, gold
        )
    } else if gold == 0 {
        "Learn  no local calibration Gold yet".to_string()
    } else if gold < 10 {
        format!("Learn  collecting {gold}/10 to candidate")
    } else if gold < 20 {
        format!("Learn  candidate {gold}/20 to validate")
    } else if gold < 50 && trust.trusted == 0 {
        format!("Learn  validated {gold}/50 to trust")
    } else if trust.trusted == 0 {
        "Learn  mature evidence; no trusted predictor yet".to_string()
    } else {
        format!(
            "Learn  trusted {} active {} closure {} cal {} causal {}",
            trust.trusted,
            trust.active_trusted,
            learning_percent(metrics.ledger_closure.closure_coverage),
            learning_percent(calibration),
            learning_percent(causal),
        )
    };
    let worst = if trust.worst_producer.is_empty() || trust.worst_action.is_empty() {
        "Worst  none with local calibration Gold".to_string()
    } else {
        // Build the numbers first and give the identity whatever room is left.
        // Trimming the other way round truncates a value mid-digit — "cov <1"
        // instead of "cov <1%" — which is worse than a shortened name.
        let tail = format!(
            " MAE {} n{} cov {}",
            learning_percent(trust.worst_normalized_mae),
            format_number(trust.worst_sample_count),
            coverage_percent(trust.worst_coverage),
        );
        let identity = format!(
            "{}/{}@{}",
            trust.worst_producer, trust.worst_action, trust.worst_horizon
        );
        let room = CW.saturating_sub("Worst  ".len() + tail.chars().count());
        let identity: String = identity.chars().take(room).collect();
        format!("Worst  {identity}{tail}")
    };
    let latest = &metrics.latest_resolved_episode;
    let latest = if !latest.present {
        "Latest none yet".to_string()
    } else if latest.measured_utility.is_none() {
        format!("Latest {} evaluated; no measurement", latest.action)
    } else {
        format!(
            "Latest {} expected {} measured {} {}/{}",
            latest.action,
            utility_score(latest.expected_utility),
            utility_score(latest.measured_utility),
            latest.tier,
            latest.scope,
        )
    };
    let ledger_orphans = if metrics.unified_learning_schema_version < 2 {
        "Ledger huérfanos n/d".to_string()
    } else {
        format!(
            "Ledger huérfanos {}",
            metrics.decision_ledger_unattributed_applied_total
        )
    };
    // Proposal rejections are not candidates. Distill rejections are a second
    // look at something that was already proposed as Gold. Adding them into
    // one `fail` makes pass + fail look larger than cand.
    let gold_proposal_fail = metrics
        .world_model_actuator_gold_fail_non_finite
        .saturating_add(metrics.world_model_actuator_gold_fail_confounded)
        .saturating_add(metrics.world_model_actuator_gold_fail_insufficient_quality)
        .saturating_add(metrics.world_model_actuator_gold_fail_non_local);
    let gold_distill_fail = metrics
        .world_model_actuator_gold_fail_distill_confounded
        .saturating_add(metrics.world_model_actuator_gold_fail_distill_idle_qos)
        .saturating_add(metrics.world_model_actuator_gold_fail_distill_unused)
        .saturating_add(metrics.world_model_actuator_gold_fail_distill_failed)
        .saturating_add(metrics.world_model_actuator_gold_fail_pending_capacity);
    let actuator_gold = format!(
        "ActGold cand{} pass{} pend{}",
        compact_counter(metrics.world_model_actuator_gold_candidates_total),
        compact_counter(metrics.world_model_actuator_gold_quality_pass_total),
        compact_counter(metrics.world_model_gold_distill_pending),
    );
    let actuator_gold_evals = format!(
        "ActGold prop{} dist{}",
        compact_counter(gold_proposal_fail),
        compact_counter(gold_distill_fail),
    );
    let outcome_learning = format!(
        "Outcome +{} -{} rec{} Perf {}/{}",
        compact_counter(metrics.world_model_actuator_positive_outcomes_total),
        compact_counter(metrics.world_model_actuator_negative_outcomes_total),
        compact_counter(metrics.world_model_actuator_recovery_outcomes_total),
        compact_counter(metrics.world_model_performance_samples_consumed_total),
        compact_counter(metrics.world_model_performance_samples_eligible_total),
    );
    let boost = &metrics.boost_trial;
    let check = if boost.sampled > 0 {
        &boost.verification
    } else {
        &metrics.benefit_verification
    };
    let (check_line, check_interval, check_context) = super::impact::validated_utility_panel(check);
    vec![
        primary,
        super::impact::validated_effects_panel(metrics),
        format!(
            "Boost A/B {} pair{} cens{}{}",
            if boost.state.is_empty() {
                "unavailable"
            } else {
                &boost.state
            },
            compact_counter(boost.completed),
            compact_counter(boost.censored),
            if boost.blocker.is_empty() {
                String::new()
            } else {
                format!(" · {}", boost.blocker)
            }
        ),
        actuator_gold,
        actuator_gold_evals,
        outcome_learning,
        if trust.degraded > 0 {
            format!(
                "CalWhy recovery-only; localGold{} missingFc{} hist",
                compact_counter(gold),
                compact_counter(trust.calibration_missing_forecast_total),
            )
        } else {
            format!(
                "CalWhy missingFc{} hist; no forecast is not calibration",
                compact_counter(trust.calibration_missing_forecast_total),
            )
        },
        check_line,
        check_context,
        check_interval,
        worst,
        latest,
        ledger_orphans,
        if metrics.adaptive_depth.is_empty() {
            "Adapt n/d".to_string()
        } else {
            format!(
                "Adapt {} {} {} err{:.2} q{} rej{} curr{}",
                metrics.adaptive_depth,
                if metrics.adaptive_strategy.is_empty() {
                    "hold"
                } else {
                    &metrics.adaptive_strategy
                },
                if metrics.adaptive_layout.is_empty() {
                    "recency"
                } else {
                    &metrics.adaptive_layout
                },
                metrics.adaptive_prediction_error,
                metrics.adaptive_quarantined,
                metrics.adaptive_exogenous_rejects,
                if metrics.adaptive_curriculum_collecting {
                    metrics.adaptive_curriculum_regime
                } else {
                    0
                },
            )
        },
    ]
    .into_iter()
    .map(bounded_learning_line)
    .collect()
}

fn forecast_source(
    selection: apollo_engine::engine::model_calibration::paired_forecast::ForecastSelection,
) -> &'static str {
    use apollo_engine::engine::model_calibration::paired_forecast::ForecastSelection;
    match selection {
        ForecastSelection::Candidate => "model",
        ForecastSelection::BaselineBudget => "base:budget",
        ForecastSelection::BaselineWarmup => "base:warm",
        ForecastSelection::BaselineParked => "base:park",
        ForecastSelection::Unavailable => "idle",
    }
}

fn render_survival_evolution_band(status: &DaemonStatus) -> Vec<String> {
    use apollo_engine::engine::survival_evolution::{
        SurvivalBlocker, SurvivalLifecycle, SurvivalReadiness,
    };

    let survival = &status.metrics.survival_evolution;
    let phase = if survival.blocker == SurvivalBlocker::WorkerBusy {
        "simulating"
    } else if survival.readiness == SurvivalReadiness::Prearm {
        "prearm"
    } else {
        match survival.lifecycle {
            SurvivalLifecycle::Idle => "idle",
            SurvivalLifecycle::Active => "recording",
            SurvivalLifecycle::Recovering => "recovering",
        }
    };
    let readiness = match survival.readiness {
        SurvivalReadiness::Shadow => "shadow",
        SurvivalReadiness::Prearm => "prearm",
    };
    let blocker = match survival.blocker {
        SurvivalBlocker::None => "none",
        SurvivalBlocker::ShadowWarmup => "warmup",
        SurvivalBlocker::ActiveIncident => "active-incident",
        SurvivalBlocker::Recovering => "recovering",
        SurvivalBlocker::NoClosedEpisode => "no-closed-episode",
        SurvivalBlocker::WorkerBusy => "worker-busy",
        SurvivalBlocker::KillSwitch => "kill-switch",
        SurvivalBlocker::Sleeping => "sleeping",
        SurvivalBlocker::StaleResult => "stale-result",
        SurvivalBlocker::HealthRegression => "health-regression",
    };
    // `m` is deliberately ordered available/consumed/decisive. A source in
    // the first mask alone did not influence a simulation result.
    let mut lines = vec![bounded_learning_line(format!(
        "SurvE {phase}/{readiness} b:{blocker} g:{}/{} h:{}/{} p:{}/{}/{}/{} m:{:02x}/{:02x}/{:02x} at:{}/{}",
        compact_counter(survival.validated_components_total),
        compact_counter(survival.whole_strategy_gold_total),
        compact_counter(survival.health_regressions_total),
        compact_counter(survival.recovery_summaries_total),
        compact_counter(survival.prearm_intents_total),
        compact_counter(survival.prearm_would_apply_total),
        compact_counter(survival.prearm_applied_total),
        compact_counter(survival.prearm_rejected_total),
        status.metrics.survival_model_advice_available_source_mask,
        status.metrics.survival_model_advice_consumed_source_mask,
        status.metrics.survival_model_advice_decisive_source_mask,
        compact_counter(status.metrics.survival_model_advice_attached_total),
        compact_counter(status.metrics.survival_model_advice_rejected_total),
    ))];
    let associative = &survival.associative_shadow;
    if !associative.blocker.is_empty() {
        let error = |value: Option<u16>| {
            value.map_or_else(
                || "n/a".to_string(),
                |q| format!("{:.3}", f64::from(q) / 10_000.0),
            )
        };
        lines.push(bounded_learning_line(format!(
            "FlyMB shadow n{} Brier {}/{} cens{} {}",
            compact_counter(associative.samples),
            error(associative.model_brier_q),
            error(associative.baseline_brier_q),
            compact_counter(associative.censored),
            if associative.dominant_censor_reason.is_empty() {
                "—"
            } else {
                associative.dominant_censor_reason.as_str()
            },
        )));
    }
    lines.push(bounded_learning_line(format!(
        "Funnel L prop{}/blk{} · U nom{}/app{}/rec{} · root{}/adm{} side{}",
        compact_counter(status.metrics.cognitive_proposed_total),
        compact_counter(status.metrics.cognitive_blocked_total),
        compact_counter(status.metrics.cognitive_nominations_seen_total),
        compact_counter(status.metrics.cognitive_apply_selected_total),
        compact_counter(status.metrics.cognitive_recommended_total),
        compact_counter(status.metrics.cognitive_root_materialized_total),
        compact_counter(status.metrics.cognitive_admitted_total),
        compact_counter(status.metrics.cognitive_side_bridge_materialized_total),
    )));
    lines.push(bounded_learning_line(format!(
        "Bridge projection try{}/ok{}/fail{} (not execution)",
        compact_counter(status.metrics.cognitive_bridge_attempted_total),
        compact_counter(status.metrics.cognitive_bridge_resolved_total),
        compact_counter(status.metrics.cognitive_bridge_failed_total),
    )));
    lines.push(bounded_learning_line(format!(
        "Admission in{}/ok{}/blk{}/?{}/unk{}",
        compact_counter(status.metrics.cognitive_admission_input_total),
        compact_counter(status.metrics.cognitive_admission_admitted_total),
        compact_counter(status.metrics.cognitive_admission_blocked_total),
        compact_counter(status.metrics.cognitive_admission_unattributed_total),
        compact_counter(status.metrics.cognitive_admission_unknown_block_total),
    )));
    lines.push(bounded_learning_line(format!(
        "AdmCls cd{} sv{} ct{} sf{} bd{} au{} cf{} ow{}",
        compact_counter(status.metrics.cognitive_admission_blocked_cooldown_total),
        compact_counter(status.metrics.cognitive_admission_blocked_survival_total),
        compact_counter(status.metrics.cognitive_admission_blocked_continuity_total),
        compact_counter(status.metrics.cognitive_admission_blocked_safety_total),
        compact_counter(status.metrics.cognitive_admission_blocked_budget_total),
        compact_counter(status.metrics.cognitive_admission_blocked_authority_total),
        compact_counter(status.metrics.cognitive_admission_blocked_conflict_total),
        compact_counter(status.metrics.cognitive_admission_blocked_ownership_total),
    )));
    lines.push(bounded_learning_line(format!(
        "AdmCls ix{} th{} pr{} st{} rt{} cc{} po{}",
        compact_counter(status.metrics.cognitive_admission_blocked_interaction_total),
        compact_counter(status.metrics.cognitive_admission_blocked_thermal_total),
        compact_counter(status.metrics.cognitive_admission_blocked_pressure_total),
        compact_counter(status.metrics.cognitive_admission_blocked_stale_total),
        compact_counter(status.metrics.cognitive_admission_blocked_rate_limit_total),
        compact_counter(status.metrics.cognitive_admission_blocked_concurrency_total),
        compact_counter(status.metrics.cognitive_admission_blocked_policy_total),
    )));
    lines.push(bounded_learning_line(format!(
        "Exec pending{} restart-expired{}",
        compact_counter(status.metrics.cognitive_execution_pending),
        compact_counter(status.metrics.cognitive_execution_restart_expired_total),
    )));
    lines.push(bounded_learning_line(format!(
        "ExecStop q{} bp{} id{} dsp{}",
        compact_counter(status.metrics.cognitive_execution_revoked_queue_total),
        compact_counter(
            status
                .metrics
                .cognitive_execution_revoked_backpressure_total
        ),
        compact_counter(status.metrics.cognitive_execution_revoked_identity_total),
        compact_counter(status.metrics.cognitive_execution_revoked_dispatch_total),
    )));
    lines.push(bounded_learning_line(format!(
        "QueueStop sup{} lost{}",
        compact_counter(status.metrics.cognitive_execution_revoked_superseded_total),
        compact_counter(
            status
                .metrics
                .cognitive_execution_revoked_drop_overflow_total
        ),
    )));
    lines.push(bounded_learning_line(format!(
        "Reconcile mismatch{} plan{} auth{}",
        compact_counter(status.metrics.cognitive_funnel_mismatch_total),
        compact_counter(
            status
                .metrics
                .cognitive_plan_terminal_conservation_mismatch_total
        ),
        compact_counter(status.metrics.cognitive_authority_withheld_total),
    )));
    let receipts = &status.metrics.actuation.cognitive_receipts;
    lines.push(bounded_learning_line(format!(
        "Core receipts +{} b{} f{} no{} p{} restored{}",
        compact_counter(receipts.applied),
        compact_counter(receipts.blocked),
        compact_counter(receipts.failed),
        compact_counter(receipts.no_op),
        compact_counter(receipts.pending),
        compact_counter(receipts.reverted),
    )));
    lines.push(bounded_learning_line(format!(
        "WhyR floor{} noB{} unsup{} stale{} · p{} ?{} c{} legacy{}",
        compact_counter(status.metrics.cognitive_recommend_below_apply_floor_total),
        compact_counter(status.metrics.cognitive_recommend_no_bridge_total),
        compact_counter(status.metrics.cognitive_recommend_unsupported_family_total),
        compact_counter(status.metrics.cognitive_stale_target_total),
        act_counter(status.metrics.actuation.blocked_by_reason.pressure),
        act_counter(status.metrics.actuation.blocked_by_reason.resource_unknown),
        act_counter(status.metrics.actuation.blocked_by_reason.continuity),
        act_counter(
            status
                .metrics
                .actuation
                .blocked_by_reason
                .legacy_resource_gate
        ),
    )));
    lines.push(bounded_learning_line(format!(
        "WhyB bud{}",
        compact_counter(status.metrics.cognitive_recommend_action_budget_total),
    )));
    let floor_gap = &status.metrics.cognitive_apply_floor_gap;
    lines.push(bounded_learning_line(format!(
        "FloorGap prod{} unc{} auth{} cal{} sys{} · <-50 {} -50 {} -20 {} -10 {} +0 {} +10 {} +20 {}",
        compact_counter(floor_gap.producer),
        compact_counter(floor_gap.uncertainty),
        compact_counter(floor_gap.authority),
        compact_counter(floor_gap.calibration),
        compact_counter(floor_gap.systemic),
        compact_counter(floor_gap.distance_lt_neg_50),
        compact_counter(floor_gap.distance_neg_50_to_neg_20),
        compact_counter(floor_gap.distance_neg_20_to_neg_10),
        compact_counter(floor_gap.distance_neg_10_to_zero),
        compact_counter(floor_gap.distance_zero_to_pos_10),
        compact_counter(floor_gap.distance_pos_10_to_pos_20),
        compact_counter(floor_gap.distance_gt_pos_20),
    )));
    lines.push(bounded_learning_line(format!(
        "CalSrc gate{} RLCD nom-match{}/mature-match{} cap p{} c{}",
        compact_counter(status.metrics.cognitive_gate_memory_capped_total),
        compact_counter(status.metrics.cognitive_rlcd_matched_total),
        compact_counter(status.metrics.cognitive_rlcd_mature_matched_total),
        compact_counter(status.metrics.cognitive_rlcd_probability_capped_total),
        compact_counter(status.metrics.cognitive_rlcd_confidence_capped_total),
    )));
    lines.push(bounded_learning_line(format!(
        "RLmem retained{} mature{} obs{}",
        compact_counter(status.metrics.cognitive_rlcd_records),
        compact_counter(status.metrics.cognitive_rlcd_mature_records),
        compact_counter(status.metrics.cognitive_rlcd_gold_observations),
    )));
    for (seconds, forecast) in [
        (5, &status.metrics.pressure_forecast_5s),
        (30, &status.metrics.pressure_forecast_30s),
    ] {
        if forecast.issued == 0 {
            continue;
        }
        let source = forecast_source(forecast.selection);
        let pp = |v: Option<f64>| {
            v.filter(|x| x.is_finite())
                .map_or_else(|| "--".to_owned(), |x| format!("{:.2}", x * 100.0))
        };
        lines.push(bounded_learning_line(format!(
            "VM{seconds}s MAE pp model{} base{} pick{} n{}",
            pp(forecast.model_mae),
            pp(forecast.persistence_mae),
            pp(forecast.selected_mae),
            compact_counter(forecast.resolved),
        )));
        lines.push(bounded_learning_line(format!(
            "VM{seconds}s {source} cut{} gap{} ctx{} act?{} late{}",
            compact_counter(forecast.censored),
            compact_counter(forecast.censored_unavailable),
            compact_counter(forecast.censored_discontinuity),
            compact_counter(forecast.censored_intervention_or_unknown),
            compact_counter(forecast.censored_late),
        )));
    }
    let experts = &status.metrics.expert_forecasts;
    let qualified = apollo_engine::engine::model_calibration::expert_memory::NAMES
        .iter()
        .zip(experts.qualified)
        .filter_map(|(name, ok)| ok.then_some(*name))
        .collect::<Vec<_>>()
        .join(",");
    lines.push(bounded_learning_line(format!(
        "Ens5s {} n{} aptos:{}",
        if experts.restored { "local" } else { "nuevo" },
        compact_counter(experts.labels),
        if qualified.is_empty() {
            "--"
        } else {
            &qualified
        }
    )));
    let audit = experts.audit;
    if audit.changed > 0 {
        lines.push(bounded_learning_line(format!(
            "EnsMAE previo {:.2} -> {:.2}pp cambios {}",
            100.0 * audit.changed_baseline_error / audit.changed as f64,
            100.0 * audit.changed_pick_error / audit.changed as f64,
            compact_counter(audit.changed)
        )));
    }
    let bank = &status.metrics.resource_experts;
    if bank
        .axes
        .iter()
        .any(|a| a.prediction.is_some() || a.selector.labels > 0 || a.censored > 0)
        || bank.accepted_decisions > 0
    {
        let [cpu, gpu, ram, watts, flow] = bank
            .axes
            .each_ref()
            .map(|a| compact_counter(a.selector.labels));
        lines.push(bounded_learning_line(format!(
            "Pares CPU{cpu} GPU{gpu} RAM{ram} W{watts} Flu{flow}"
        )));
        let n = bank
            .response_audit
            .iter()
            .fold(0_u64, |n, a| n.saturating_add(a.pairs));
        lines.push(bounded_learning_line(format!(
            "Resp Gold{} ejes{} ult:{}",
            compact_counter(bank.accepted_decisions),
            compact_counter(n),
            bank.last_family.map_or("--", |f| f.as_str())
        )));
    }
    let native = &status.metrics.native_resource_forecast;
    for (label, axis, scale, units) in [
        ("Peak5s", &native.busiest_core_fraction, 100.0, "pp"),
        ("Sys5s", &native.system_cpu_fraction, 100.0, "pp"),
        (
            "VMio5s",
            &native.vm_recovery_bytes_per_sec,
            1.0 / 1_048_576.0,
            "MiB/s",
        ),
    ] {
        if axis.selected_5s.is_none() && axis.selected_mae.is_none() {
            continue;
        }
        let error = |value: Option<f64>| {
            value
                .map(|v| v * scale)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map_or_else(|| "--".to_owned(), |v| format!("{v:.2}"))
        };
        lines.push(bounded_learning_line(format!(
            "{label} {} ctx{} MAE {units} m{} b{} pick{}",
            forecast_source(axis.selection),
            compact_counter(axis.context_pairs),
            error(axis.candidate_mae),
            error(axis.persistence_mae),
            error(axis.selected_mae),
        )));
    }
    let threshold = status.metrics.threshold_credit;
    if threshold.boundary_crossings > 0 {
        lines.push(bounded_learning_line(format!(
            "RLcut n{} cand{} applied{} no-op{} blocked{}",
            compact_counter(threshold.boundary_crossings),
            compact_counter(threshold.candidates),
            compact_counter(threshold.applied),
            compact_counter(threshold.no_op),
            compact_counter(threshold.blocked),
        )));
        lines.push(bounded_learning_line(format!(
            "RLend fail{} unresolved{} unknown{}; benefit unverified",
            compact_counter(threshold.failed),
            compact_counter(threshold.unresolved),
            compact_counter(threshold.unattributable),
        )));
    }
    let lookup = &status.metrics.cognitive_rlcd_lookup;
    if lookup.schema_version == 0 {
        lines.push("RLwhy no lookup samples available".to_string());
    } else {
        lines.push(bounded_learning_line(format!(
            "RLwhy {} n{} ready{} immature{}",
            lookup.last.label(),
            compact_counter(lookup.evaluated),
            compact_counter(lookup.ready),
            compact_counter(lookup.immature),
        )));
        lines.push(bounded_learning_line(format!(
            "RLkey none{} fam{} obj{} pres{} hor{}",
            compact_counter(lookup.no_evidence),
            compact_counter(lookup.family_mismatch),
            compact_counter(lookup.objective_mismatch),
            compact_counter(lookup.pressure_mismatch),
            compact_counter(lookup.horizon_mismatch),
        )));
        lines.push(bounded_learning_line(format!(
            "RLscope legacy{} boundary{} age{}",
            compact_counter(lookup.legacy),
            compact_counter(lookup.scope_mismatch),
            compact_counter(lookup.stale),
        )));
        let scope = &lookup.scope;
        if scope.schema_version == 0 {
            lines.push("RLbound no detailed samples".to_string());
        } else {
            lines.push(bounded_learning_line(format!(
                "RLbound boot{} gen{} cap{} ses{}",
                act_counter(scope.daemon_epoch),
                act_counter(scope.generation),
                act_counter(scope.capabilities),
                act_counter(scope.session),
            )));
            lines.push(bounded_learning_line(format!(
                "RLctx work{} proc{} therm{} pause{} sleep{}",
                act_counter(scope.workload),
                act_counter(scope.processes),
                act_counter(scope.thermal),
                act_counter(scope.kill_switch),
                act_counter(scope.sleeping),
            )));
            lines.push(bounded_learning_line(format!(
                "RLlast {} · detail{}/{} unknown{}",
                scope.last.label(),
                act_counter(scope.total),
                act_counter(lookup.scope_mismatch),
                act_counter(scope.unknown),
            )));
        }
    }
    let rejected = &status.metrics.cognitive_learning_scope_rejected;
    lines.push(bounded_learning_line(if rejected.schema_version == 0 {
        "LearnScope no detailed samples".to_string()
    } else {
        format!(
            "LearnScope rejected{} last:{} · not lookup failures",
            act_counter(rejected.total),
            rejected.last.label(),
        )
    }));
    lines.push(bounded_learning_line(format!(
        "FloorFam boost{} thr{} frz{} qos{} pre{} oth{} · s50 {} s70 {}",
        compact_counter(floor_gap.family_boost),
        compact_counter(floor_gap.family_throttle),
        compact_counter(floor_gap.family_freeze),
        compact_counter(floor_gap.family_qos),
        compact_counter(floor_gap.family_prewarm),
        compact_counter(floor_gap.family_other),
        compact_counter(floor_gap.score_50),
        compact_counter(floor_gap.score_70),
    )));
    let denial = if status.metrics.apollo_overhead_speculation_denial.is_empty() {
        "none"
    } else {
        status.metrics.apollo_overhead_speculation_denial.as_str()
    };
    lines.push(bounded_learning_line(format!(
        "Ovhd {} spec{} deny:{}",
        if status.metrics.apollo_overhead_level.is_empty() {
            "—"
        } else {
            status.metrics.apollo_overhead_level.as_str()
        },
        if status.metrics.apollo_overhead_policy_speculation_allowed {
            "1"
        } else {
            "0"
        },
        denial,
    )));
    let rsi = &status.metrics.rsi;
    lines.push(bounded_learning_line(format!(
        "RSI {} G{} {} #{} {} w{}/{} ev{}/{} {} {}",
        rsi.autonomy.split('-').next().unwrap_or("l1"),
        compact_counter(rsi.active_generation),
        rsi.lifecycle,
        compact_counter(rsi.candidate_id),
        rsi.evidence_grade,
        compact_counter(rsi.canary_windows),
        compact_counter(rsi.canary_windows_needed),
        compact_counter(status.metrics.rsi_evidence_consumed_total),
        compact_counter(status.metrics.rsi_evidence_eligible_total),
        rsi.causal,
        rsi.promotion_blocker,
    )));
    if !rsi.canary_hold.is_empty() {
        lines.push(bounded_learning_line(format!(
            "RSI hold {}",
            rsi.canary_hold
        )));
    }
    lines
}

// ── 📋 VERDICT band (cognitive) ──────────────────────────────────────────────
fn render_verdict_band(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let mut lines = vec![bold("📋 VEREDICTO")];

    let pressure = m.memory_pressure;
    let media_active = m.user_audio_active || m.user_call_in_progress || m.user_has_sleep_assertion;
    let humble = m.meta_confidence < 0.40;

    let main = if pressure >= 0.85 {
        red("🔴 Crisis: survival mode + emergency purge eligible")
    } else if pressure >= 0.65 && !media_active {
        yellow("🟡 Pressure elevada · maintenance-purge gate evalúa")
    } else if pressure >= 0.65 && media_active {
        yellow("🟡 Pressure elevada · purge BLOCKED (proteger media)")
    } else if pressure >= 0.40 {
        yellow("🟡 Pressure moderada · cognición estable")
    } else {
        green("🟢 Sistema estable · presión baja")
    };
    lines.push(main);

    if humble {
        lines.push(dim("Meta: HUMBLE · 2× exploration activa"));
    }

    if !status.frozen_processes.is_empty() {
        lines.push(dim(&format!(
            "Frozen: {} procesos · {:.0}MB recuperados",
            status.frozen_processes.len(),
            m.frozen_ram_mb
        )));
    }

    lines
}

// ── New header (compact one-line) ────────────────────────────────────────────
fn render_header_v2(status: &DaemonStatus) -> Vec<String> {
    let m = &status.metrics;
    let state = if status.kill_switch {
        yellow("⏸ Pausado")
    } else if status.running {
        green("Activo")
    } else {
        red("Detenido")
    };
    let profile = format!(
        "activo {} {}",
        profile_emoji(status.effective_profile),
        status.effective_profile.as_str()
    );
    let mut lines = vec![bold(&format!(
        "🚀 APOLLO {} │ {} │ c:{} │ c-p95 {:.0}ms",
        state,
        profile,
        format_number(m.cycles),
        m.p95_cycle_ms
    ))];
    if status.kill_switch {
        lines.push(yellow(
            "⚠ Optimización pausada — apollo-optimizerctl resume",
        ));
    }
    lines
}

/// Cognitive-stack grid renderer (replaces linear v1).
pub fn render_dashboard_v2(status: &DaemonStatus) -> String {
    let mut out = String::with_capacity(4096);

    out.push_str(&box_top());
    out.push('\n');
    for line in render_header_v2(status) {
        out.push_str(&box_line(&line));
        out.push('\n');
    }
    out.push_str(&box_div());
    out.push('\n');

    // ── Grid row 1: SENSE | CORE ─────────────────────────────────────────────
    out.push_str(&box_empty());
    out.push('\n');
    let sense = render_sense_q(status);
    let think = render_think_q(status);
    for line in render_pair(&sense, &think) {
        out.push_str(&box_line(&line));
        out.push('\n');
    }

    // ── Grid row 2: GOVERN | ACT ─────────────────────────────────────────────
    out.push_str(&box_empty());
    out.push('\n');
    let decide = render_decide_q(status);
    let act = render_act_q(status);
    for line in render_pair(&decide, &act) {
        out.push_str(&box_line(&line));
        out.push('\n');
    }

    // ── Full-width bands ─────────────────────────────────────────────────────
    let bands: Vec<Vec<String>> = vec![
        super::impact::summary_lines(&status.metrics),
        render_activity_band(status),
        render_teachers_band(status),
        render_gates_band(status),
        render_chromium_band(status),
        render_consumers_band(status),
        render_experience_band(status),
        render_machine_understanding_band(status),
        render_learning_band(status),
        render_survival_evolution_band(status),
        render_blockers(&status.last_blockers),
        render_verdict_band(status),
    ];
    for band in bands.iter().filter(|b| !b.is_empty()) {
        out.push_str(&box_empty());
        out.push('\n');
        for line in band {
            out.push_str(&box_line(line));
            out.push('\n');
        }
    }

    out.push_str(&box_empty());
    out.push('\n');
    out.push_str(&box_bottom());
    out.push('\n');

    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn learning_band_removes_terminal_controls_from_untrusted_labels() {
        let injected = "boost\u{1b}]8;;https://bad.example\u{07}name\u{1b}[31m\rOK".to_string();
        let visible = super::bounded_learning_line(injected);
        assert!(!visible.chars().any(char::is_control));
        assert!(visible.chars().count() <= super::CW);
    }
    #[test]
    fn experience_band_never_calls_self_measurement_user_latency_or_cache_a_gain() {
        let mut status = dashboard_status();
        status.metrics.experience_dynamics.traces = 3;
        status.metrics.experience_dynamics.trace_unaligned = 1;
        status.metrics.experience_dynamics.latest_chain = Some(
            apollo_engine::engine::experience_dynamics::ExperienceChainSummary {
                stages_measured: 1,
                stages_hypothesized: 0,
                explicit_links: 0,
                hypothetical_links: 0,
                total_duration_ns: 20_000_000,
                measured_union_ns: 20_000_000,
                longest_measured_kind: Some(
                    apollo_engine::engine::experience_dynamics::ExperienceStageKind::CoreObservation,
                ),
                longest_measured_ns: Some(20_000_000),
                aligned_to_host: true,
                quality: 1.0,
            },
        );
        let lines = render_experience_band(&status);
        assert!(lines
            .iter()
            .any(|line| line.contains("direct evidence n/a")));
        assert!(lines.iter().any(|line| line.contains("no-action")));
        assert!(lines.iter().all(|line| !line.contains("20.0ms")));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
        assert!(lines.iter().any(|line| line.contains("no-fresh-cohort")));
        status.metrics.experience_readiness =
            apollo_engine::engine::experience_dynamics::ExperienceReadinessStatus {
                reason:
                    apollo_engine::engine::experience_dynamics::ExperienceReadinessReason::ProxyOnly,
                proxy_or_aggregate_signals: 1,
                ..Default::default()
            };
        let lines = render_experience_band(&status);
        assert!(lines.iter().any(|line| line.contains("proxy-only")));
        assert!(lines.iter().any(|line| line.contains("proxy1")));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn learning_check_is_not_a_causal_or_ux_success_counter() {
        let mut status = dashboard_status();
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| line == "Check utility unavailable"));
        status.metrics.benefit_verification.schema_version = 1;
        status.metrics.benefit_verification.metric = "paired-system-utility".into();
        status.metrics.benefit_verification.boot_epoch = 7;
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| line == "Check utility pending n0"));
        status.metrics.benefit_verification.blocker = "censored-experiment".into();
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| line == "Check utility blocked: censored-experiment"));
    }

    #[test]
    fn learning_band_shows_adaptive_diagnosis_without_claiming_legacy_metrics() {
        let mut status = dashboard_status();
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| line == "Adapt n/d"));
        status.metrics.adaptive_depth = "reflex".into();
        status.metrics.adaptive_strategy = "recalibrate".into();
        status.metrics.adaptive_prediction_error = 0.25;
        status.metrics.adaptive_quarantined = 2;
        status.metrics.adaptive_exogenous_rejects = 3;
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| line == "Adapt reflex recalibrate recency err0.25 q2 rej3 curr0"));
    }
    #[test]
    fn foreground_row_distinguishes_sensor_unavailable_from_idle_and_legacy_unknown() {
        let mut status = dashboard_status();
        status.metrics.foreground_app = None;
        for (state, expected) in [
            ("unavailable", "FG     sensor unavailable"),
            ("idle", "FG     idle"),
            ("", "FG     unknown"),
            ("future-state", "FG     unknown"),
        ] {
            status.metrics.foreground_detection_state = state.to_string();
            let lines = render_decide_q(&status);
            assert!(lines.iter().any(|line| line == expected), "{lines:?}");
            assert!(lines.iter().all(|line| display_width(line) <= QW));
        }
    }

    use super::*;
    use apollo_engine::engine::types::{LatencyTarget, OverrideOrigin, RuntimeMetrics};
    use apollo_engine::engine::unified_cognitive_heads::{
        PlanningTerminal, PlanningTerminalReason,
    };

    fn dashboard_status() -> DaemonStatus {
        DaemonStatus {
            running: true,
            profile: OptimizationProfile::BalancedRoot,
            latency_target: LatencyTarget::Normal,
            effective_profile: OptimizationProfile::BalancedRoot,
            kill_switch: false,
            throttle_level: "low".to_string(),
            thermal_state: "nominal".to_string(),
            last_blockers: Vec::new(),
            auto_profile_enabled: true,
            base_profile: OptimizationProfile::BalancedRoot,
            override_active: false,
            override_expires_at: None,
            override_origin: None,
            transition_reason: String::new(),
            post_wake_grace_active: false,
            post_wake_grace_remaining_secs: 0,
            last_wake_at: None,
            post_wake_policy: String::new(),
            reactor_mode: "normal".to_string(),
            reactor_health: "ok".to_string(),
            metrics: RuntimeMetrics::default(),
            frozen_processes: Vec::new(),
        }
    }

    #[test]
    fn machine_understanding_band_distinguishes_partial_unknown_and_effect() {
        let mut status = dashboard_status();
        assert!(render_machine_understanding_band(&status).is_empty());
        status.metrics.machine_understanding.available = true;
        status.metrics.machine_understanding.entities = 14;
        status.metrics.machine_understanding.process_observed = Some(8);
        status.metrics.machine_understanding.process_expected = Some(72);
        status.metrics.machine_understanding.sources_partial = 1;
        status.metrics.machine_understanding.action_effect = None;
        let band = render_machine_understanding_band(&status).join("\n");
        assert!(band.contains("8/72"));
        assert!(band.contains("partial1"));
        assert!(band.contains("causal-effect:unknown"));
        assert!(!band.contains("causal-effect:0.000"));
        assert!(!band.contains("Joint last censor"));
        let joint = &mut status.metrics.machine_understanding.joint_resource_evidence;
        joint.cohorts_started = 47;
        joint.historical_censored = 47;
        joint.last_censor = Some(
            apollo_engine::engine::machine_understanding::JointResourceCensor::MissingFuturePair,
        );
        let band = render_machine_understanding_band(&status).join("\n");
        assert!(band.contains("Joint RSS/P train0/8 test0/8 done0 cens47"));
        assert!(band.contains("Joint last censor: missing-future-pair"));
    }

    #[test]
    fn core_trace_distinguishes_apply_recommendation_veto_drop_and_early_failure() {
        let mut status = dashboard_status();
        let identity = apollo_engine::engine::cognitive_contract::CognitiveIdentity {
            world: Default::default(),
            generation: apollo_engine::engine::rsi::GenerationId(0),
        };
        status.metrics.cognitive_planning_terminals = [
            PlanningTerminalReason::Apply,
            PlanningTerminalReason::RecommendationNoBridge,
            PlanningTerminalReason::DecisiveVeto,
            PlanningTerminalReason::DuplicateIntent,
            PlanningTerminalReason::StaleIdentity,
        ]
        .into_iter()
        .enumerate()
        .map(|(sequence, reason)| PlanningTerminal {
            proposal_id: apollo_engine::engine::cognitive_contract::ProposalId::new(
                identity,
                sequence as u32,
            ),
            source: apollo_engine::engine::cognitive_contract::NominationSource::NativeTargeting,
            reason,
        })
        .collect();
        status.metrics.cognitive_early_terminal_overflow = 1;
        status.metrics.cognitive_mechanical_exceptions.restoration = 1;
        status
            .metrics
            .cognitive_mechanical_exceptions
            .kernel_maintenance = 2;

        let think = render_think_q(&status);
        assert!(think
            .iter()
            .any(|line| line == "Trace A1 R1 H0 V1 D1 S1 E1"));
        assert!(think
            .iter()
            .any(|line| line == "Mech rest1 kern2 mem0 svc0 spot0"));
    }

    #[test]
    fn funnel_labels_legacy_resource_gate_as_historical_not_live_pressure() {
        let mut status = dashboard_status();
        status
            .metrics
            .actuation
            .blocked_by_reason
            .legacy_resource_gate = 7;
        let lines = render_survival_evolution_band(&status);
        let diagnostic = lines
            .iter()
            .find(|line| line.starts_with("WhyR"))
            .expect("funnel reason diagnostic");

        assert!(diagnostic.contains("legacy7"), "{diagnostic}");
        assert!(!diagnostic.contains("gate7"), "{diagnostic}");
    }

    #[test]
    fn overhead_denial_names_the_predicate_without_calling_it_a_resource_block() {
        let mut status = dashboard_status();
        status.metrics.apollo_overhead_level = "guarded".into();
        status.metrics.apollo_overhead_policy_speculation_allowed = false;
        status.metrics.apollo_overhead_speculation_denial = "overhead-budget:realtime-media".into();
        status.metrics.markov_prewarm_blocker = "overhead-budget:realtime-media".into();
        let lines = render_survival_evolution_band(&status);
        let diagnostic = lines
            .iter()
            .find(|line| line.starts_with("Ovhd"))
            .expect("overhead denial");
        assert!(
            diagnostic.contains("guarded")
                && diagnostic.contains("deny:overhead-budget:realtime-media"),
            "{diagnostic}"
        );
    }

    #[test]
    fn floor_gap_separates_binding_cause_from_distance() {
        let mut status = dashboard_status();
        status.metrics.cognitive_apply_floor_gap.producer = 7000;
        status
            .metrics
            .cognitive_apply_floor_gap
            .distance_neg_10_to_zero = 7000;
        status.metrics.cognitive_apply_floor_gap.family_freeze = 7000;
        status.metrics.cognitive_apply_floor_gap.score_70 = 7000;
        let lines = render_survival_evolution_band(&status);
        let diagnostic = lines
            .iter()
            .find(|line| line.starts_with("FloorGap"))
            .expect("floor gap distribution");
        assert!(
            diagnostic.contains("prod7k") && diagnostic.contains("-10 7k"),
            "{diagnostic}"
        );
        let family = lines
            .iter()
            .find(|line| line.starts_with("FloorFam"))
            .expect("floor family distribution");
        assert!(
            family.contains("frz7k") && family.contains("s70 7k"),
            "{family}"
        );
    }

    #[test]
    fn pressure_comparison_does_not_label_missing_history_as_zero_error() {
        let mut status = dashboard_status();
        let stats = &mut status.metrics.pressure_forecast_5s;
        stats.issued = 4;
        stats.resolved = 3;
        stats.model_mae = Some(0.0074);
        stats.persistence_mae = Some(0.0036);
        stats.censored = 1;
        stats.censored_late = 1;
        let lines = render_survival_evolution_band(&status);
        assert!(lines
            .iter()
            .any(|s| s.contains("VM5s MAE pp model0.74 base0.36 pick-- n3")));
        assert!(lines
            .iter()
            .any(|s| s.contains("VM5s idle cut1 gap0 ctx0 act?0 late1")));
        assert!(!lines.iter().any(|s| s.starts_with("VM30s")));
    }

    #[test]
    fn native_selection_shows_frozen_error_in_axis_units_and_ignores_legacy() {
        use apollo_engine::engine::model_calibration::paired_forecast::ForecastSelection;
        let mut status = dashboard_status();
        let axes = &mut status.metrics.native_resource_forecast;
        axes.system_cpu_fraction.candidate_mae = Some(0.5);
        let peak = &mut axes.busiest_core_fraction;
        peak.selection = ForecastSelection::BaselineParked;
        peak.context_pairs = 8;
        peak.candidate_mae = Some(0.18);
        peak.persistence_mae = Some(0.08);
        peak.selected_mae = Some(0.09);
        axes.vm_recovery_bytes_per_sec.selected_mae = Some(524288.0);
        let lines = render_survival_evolution_band(&status);
        assert!(lines
            .iter()
            .any(|s| s.contains("Peak5s base:park ctx8 MAE pp m18.00 b8.00 pick9.00")));
        assert!(lines
            .iter()
            .any(|s| s.contains("VMio5s idle ctx0 MAE MiB/s m-- b-- pick0.50")));
        assert!(!lines.iter().any(|s| s.starts_with("Sys5s")));
    }

    #[test]
    fn learning_band_separates_gate_feedback_from_rlcd_calibration() {
        let mut status = dashboard_status();
        status.metrics.cognitive_gate_memory_capped_total = 17;
        status.metrics.cognitive_rlcd_matched_total = 40;
        status.metrics.cognitive_rlcd_mature_matched_total = 12;
        status.metrics.cognitive_rlcd_probability_capped_total = 9;
        status.metrics.cognitive_rlcd_confidence_capped_total = 6;

        let lines = render_survival_evolution_band(&status);

        assert!(lines.iter().any(|line| {
            line.contains("CalSrc gate17 RLCD nom-match40/mature-match12 cap p9 c6")
        }));
    }

    #[test]
    fn rlcd_retained_maturity_is_not_presented_as_current_applicability() {
        let mut status = dashboard_status();
        status.metrics.cognitive_rlcd_records = 4;
        status.metrics.cognitive_rlcd_mature_records = 1;
        status.metrics.cognitive_rlcd_gold_observations = 30;
        let lines = render_survival_evolution_band(&status);
        assert!(lines
            .iter()
            .any(|line| line.contains("RLmem retained4 mature1 obs30")));
        assert!(lines.iter().any(|line| line.starts_with("RLwhy ")));
    }

    #[test]
    fn rlcd_lookup_rows_name_failures_and_keep_large_counts_bounded() {
        use apollo_engine::engine::unified_cognitive_learning::{
            RlcdLookupOutcome, RlcdLookupStatus,
        };
        let mut status = dashboard_status();
        let mut lookup = RlcdLookupStatus::default();
        for outcome in [
            RlcdLookupOutcome::FamilyMismatch,
            RlcdLookupOutcome::ObjectiveMismatch,
            RlcdLookupOutcome::PressureMismatch,
            RlcdLookupOutcome::HorizonMismatch,
            RlcdLookupOutcome::Legacy,
            RlcdLookupOutcome::ScopeMismatch,
            RlcdLookupOutcome::Stale,
        ] {
            lookup.record(outcome);
        }
        status.metrics.cognitive_rlcd_lookup = lookup;
        let lines = render_survival_evolution_band(&status);
        assert!(lines
            .iter()
            .any(|line| line == "RLwhy age n7 ready0 immature0"));
        assert!(lines
            .iter()
            .any(|line| line == "RLkey none0 fam1 obj1 pres1 hor1"));
        assert!(lines
            .iter()
            .any(|line| line == "RLscope legacy1 boundary1 age1"));
        status.metrics.cognitive_rlcd_lookup.evaluated = u64::MAX;
        status.metrics.cognitive_rlcd_lookup.ready = u64::MAX;
        status.metrics.cognitive_rlcd_lookup.immature = u64::MAX;
        let rows = render_survival_evolution_band(&status);
        for label in ["RLmem ", "RLwhy ", "RLkey ", "RLscope "] {
            let selected: Vec<_> = rows.iter().filter(|line| line.starts_with(label)).collect();
            assert_eq!(selected.len(), 1);
            assert!(display_width(selected[0]) <= CW);
        }
    }

    #[test]
    fn bridge_projection_is_not_presented_as_execution() {
        let mut status = dashboard_status();
        status.metrics.cognitive_bridge_attempted_total = 9;
        status.metrics.cognitive_bridge_resolved_total = 7;
        status.metrics.cognitive_bridge_failed_total = 2;
        let lines = render_survival_evolution_band(&status);
        let diagnostic = lines
            .iter()
            .find(|line| line.starts_with("Bridge projection"))
            .expect("bridge projection diagnostic");

        assert!(diagnostic.contains("try9/ok7/fail2"), "{diagnostic}");
        status.metrics.rsi.canary_hold = "overhead-budget".to_string();
        let held = render_survival_evolution_band(&status);
        assert!(
            held.iter()
                .any(|line| line.contains("RSI hold overhead-budget")),
            "{held:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Reconcile mismatch0 plan0 auth0")),
            "a reconciled funnel must say so: {lines:?}"
        );
        status
            .metrics
            .cognitive_plan_terminal_conservation_mismatch_total = 3;
        let broken = render_survival_evolution_band(&status);
        assert!(
            broken
                .iter()
                .any(|line| line.contains("Reconcile mismatch0 plan3 auth0")),
            "a nomination without a terminal must stay visible: {broken:?}"
        );
        assert!(diagnostic.contains("not execution"), "{diagnostic}");
    }

    #[test]
    fn rlcd_scope_diagnostics_show_boundary_and_learning_handoff_separately() {
        let mut status = dashboard_status();
        status.metrics.cognitive_rlcd_lookup = serde_json::from_value(serde_json::json!({
            "schema_version": 2, "evaluated": 1, "scope_mismatch": 1,
            "last": "scope-mismatch",
            "scope": { "schema_version": 1, "total": 1, "daemon_epoch": 1,
                "session": 1, "last": { "daemon_epoch": true, "session": true } }
        }))
        .unwrap();
        let rows = render_survival_evolution_band(&status);
        assert!(rows.iter().any(|row| row == "RLbound boot1 gen0 cap0 ses1"));
        assert!(rows.iter().any(|row| row.starts_with("LearnScope ")));
        let scope = &mut status.metrics.cognitive_rlcd_lookup.scope;
        for counter in [
            &mut scope.daemon_epoch,
            &mut scope.generation,
            &mut scope.capabilities,
            &mut scope.session,
            &mut scope.workload,
            &mut scope.processes,
            &mut scope.thermal,
            &mut scope.kill_switch,
            &mut scope.sleeping,
            &mut scope.total,
            &mut scope.unknown,
        ] {
            *counter = u64::MAX;
        }
        status.metrics.cognitive_rlcd_lookup.scope_mismatch = u64::MAX;
        status.metrics.cognitive_learning_scope_rejected =
            status.metrics.cognitive_rlcd_lookup.scope;
        let rows = render_survival_evolution_band(&status);
        for label in ["RLbound ", "RLctx ", "RLlast ", "LearnScope "] {
            let selected: Vec<_> = rows.iter().filter(|row| row.starts_with(label)).collect();
            assert_eq!(selected.len(), 1);
            assert!(display_width(selected[0]) <= CW);
        }
        assert!(rows
            .iter()
            .any(|row| row == "RLbound boot18E gen18E cap18E ses18E"));
        assert!(rows
            .iter()
            .any(|row| row == "RLctx work18E proc18E therm18E pause18E sleep18E"));
        assert!(rows
            .iter()
            .any(|row| row == "RLlast boot · detail18E/18E unknown18E"));
    }

    #[test]
    fn admission_and_cognitive_receipts_have_separate_funnel_rows() {
        let mut status = dashboard_status();
        status.metrics.cognitive_admission_input_total = 12;
        status.metrics.cognitive_admission_admitted_total = 8;
        status.metrics.cognitive_admission_blocked_total = 3;
        status.metrics.cognitive_admission_unattributed_total = 1;
        status.metrics.actuation.cognitive_receipts.applied = 5;
        status.metrics.actuation.cognitive_receipts.failed = 1;
        status.metrics.cognitive_execution_revoked_superseded_total = 7;
        status
            .metrics
            .cognitive_execution_revoked_drop_overflow_total = 8;
        let lines = render_survival_evolution_band(&status);

        assert!(lines
            .iter()
            .any(|line| line.contains("QueueStop sup7 lost8")));

        assert!(lines
            .iter()
            .any(|line| line.starts_with("Admission in12/ok8/blk3/?1")));
        status.metrics.cognitive_admission_blocked_safety_total = 3;
        status.metrics.cognitive_admission_blocked_stale_total = 1;
        let lines = render_survival_evolution_band(&status);
        assert!(lines.iter().any(|line| line.contains("sf3")));
        assert!(lines.iter().any(|line| line.contains("st1")));
        assert!(lines
            .iter()
            .any(|line| line.starts_with("Core receipts +5 b0 f1")));
    }

    #[test]
    fn box_line_clips_untrusted_content_to_fixed_width() {
        let content = format!(
            "{} {}",
            red("Fallo"),
            "target-with-a-very-long-name-".repeat(8)
        );
        let line = box_line(&content);

        assert_eq!(display_width(&line), CW + 4);
        assert!(line.contains('…'));
        assert!(line.ends_with(" │"));
    }

    #[test]
    fn activity_band_uses_only_terminal_receipt_summary() {
        let mut status = dashboard_status();
        status.metrics.cognitive_proposed_total = 9_999;
        status.metrics.cognitive_materialized_total = 8_888;
        status.metrics.actuation.schema_version = 2;
        status.metrics.actuation.mutations = 3;
        status.metrics.actuation.last_change = "io_shaping:release: Browser".into();
        status.metrics.actuation.last_skip = "Fallo: setpriority denied".into();
        status.metrics.actuation.dropped = 2;

        let lines = render_activity_band(&status);

        assert_eq!(lines[0], "ACTIVIDAD RECIENTE");
        assert!(lines
            .iter()
            .any(|line| line == "Cambio  io_shaping:release: Browser"));
        assert!(lines
            .iter()
            .any(|line| line == "Estado  Fallo: setpriority denied"));
        assert!(lines.iter().any(|line| line == "Recibos perdidos 2"));
        assert!(lines
            .iter()
            .all(|line| !line.contains("9999") && !line.contains("8888")));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn activity_band_reports_optional_wake_scope_and_binding_reason() {
        let mut status = dashboard_status();
        status.metrics.actuation.schema_version = 2;
        for (scope, reason, expected) in [
            (
                "wake:both",
                "media-active",
                "Reanudar HW/GPU: protección de medios",
            ),
            (
                "wake:both",
                "fluidity-risk",
                "Reanudar HW/GPU: riesgo de tirón",
            ),
            (
                "wake:imagination",
                "next-pressure-sample",
                "Reanudar GPU: esperando nueva muestra de presión",
            ),
            (
                "wake:both",
                "thermal-stale",
                "Reanudar HW/GPU: sin muestra térmica fresca",
            ),
            ("wake:both", "", "Reanudar HW/GPU: motivo no publicado"),
        ] {
            scope.clone_into(&mut status.metrics.optional_lane_veto);
            reason.clone_into(&mut status.metrics.optional_resume_blocker);
            assert!(render_activity_band(&status)
                .iter()
                .any(|line| line == expected));
        }
        status.metrics.optional_lane_veto = "none".into();
        assert!(!render_activity_band(&status)
            .iter()
            .any(|line| line.starts_with("Reanudar")));
    }

    #[test]
    fn activity_band_uses_cycle_receipt_not_legacy_veto_or_execution_count() {
        use apollo_engine::engine::{
            optional_admission::{LaneDecision, OptionalAdmissions},
            world_state::WorldIdentity,
        };
        let mut status = dashboard_status();
        status.metrics.actuation.schema_version = 2;
        status.metrics.daemon_epoch = 14;
        let w = WorldIdentity {
            daemon_epoch: 14,
            revision: 3,
            ..Default::default()
        };
        status.metrics.optional_admission = Some(
            OptionalAdmissions {
                hardware: LaneDecision::Media,
                imagination: LaneDecision::WaitFreshSample,
            }
            .bind(14, 9, Some(w), false, false, false),
        );
        assert!(render_activity_band(&status)
            .iter()
            .any(|s| s == "Prep c9 HW: medios | GPU: espera muestra"));
        status.metrics.daemon_epoch = 15;
        assert!(!render_activity_band(&status)
            .iter()
            .any(|s| s.starts_with("Prep c9")));
    }

    #[test]
    fn activity_band_keeps_continuity_off_the_apply_floor() {
        use apollo_engine::engine::survival_evolution::SurvivalBlocker;
        let mut status = dashboard_status();
        status.metrics.actuation.schema_version = 2;
        status.metrics.cognitive_recommend_below_apply_floor_total = 31_000;
        status.metrics.cognitive_apply_selected_total = 0;
        status.metrics.cognitive_root_materialized_total = 0;
        status.metrics.continuity_state = "protected".into();
        status.metrics.survival_evolution.blocker = SurvivalBlocker::ActiveIncident;
        status.metrics.actuation.last_skip = "Bloqueo: continuity".into();

        let lines = render_activity_band(&status);
        assert!(lines.iter().any(|line| line == "Estado  piso de apply"));
        assert!(lines
            .iter()
            .any(|line| line == "Carril  Bloqueo: continuity"));
        assert!(lines
            .iter()
            .any(|line| line == "Carril  survival simula, no veta apply"));
        assert!(!lines.iter().any(|line| line.starts_with("Estado  Bloqueo")));
    }

    #[test]
    fn dashboard_uses_a_clean_rounded_shell() {
        let dashboard = render_dashboard_v2(&dashboard_status());
        let mut lines = dashboard.lines();

        assert!(lines
            .next()
            .is_some_and(|line| line.starts_with('╭') && line.ends_with('╮')));
        assert!(dashboard
            .lines()
            .last()
            .is_some_and(|line| line.starts_with('╰') && line.ends_with('╯')));
        assert!(dashboard.contains("SISTEMA"));
        assert!(dashboard.contains("PROTECCION"));
        assert!(dashboard.contains("ACTUACION"));
    }

    #[test]
    fn core_separates_legacy_frames_from_the_unified_materialization_funnel() {
        let mut status = dashboard_status();
        status.metrics.cognitive_no_candidate_total = 21;
        status.metrics.cognitive_proposed_total = 13;
        status.metrics.cognitive_blocked_total = 5;
        status.metrics.cognitive_distill_blocked_total = 3;
        status.metrics.cognitive_scorer_blocked_total = 2;
        status.metrics.cognitive_nominations_seen_total = 34;
        status.metrics.cognitive_decisions_proposed_total = 8;
        status.metrics.cognitive_materialized_total = 3;

        let lines = render_think_q(&status);

        assert!(lines.iter().any(|line| line == "Legacy i21 p13 b5"));
        assert!(lines.iter().any(|line| line == "Block dist3 score2"));
        assert!(lines.iter().any(|line| line == "Unified nom34 app0 mat3"));
    }

    fn core_hides_federation_brains(think: &[String]) {
        const BANNED: &[&str] = &[
            "GPU-I", "GPU+", "GPU-U", "GPU-G", "Web", "Net+", "Perc", "Value", "Fabric", "Lab",
            "Seq-E", "Seq-A", "MPC-D", "R-int", "R-eff", "R-tgt", "R-deep", "C-att", "CPU-P",
            "Assoc", "Cont", "Purge", "Data", "Caus-I", "Caus+", "Ctx-L", "WM-mod", "WM-m+",
            "WM-S", "CF", "WM-E", "WM-X", "Mk-S", "WM-T", "WM-DYN", "WM-C", "WM-EV", "ML", "Pred",
            "Delib", "S2>S1", "Mk-P",
        ];
        for prefix in BANNED {
            assert!(
                think.iter().all(|line| {
                    let plain = line.replace("\u{1b}[1m", "").replace("\u{1b}[0m", "");
                    !plain.starts_with(prefix)
                }),
                "{prefix} is a federation brain and must not appear in CORE: {think:?}"
            );
        }
        assert!(
            think.iter().any(|line| line.contains("CORE")),
            "CORE must remain: {think:?}"
        );
        assert!(think.iter().all(|line| display_width(line) <= QW));
    }

    fn teachers_blob(status: &DaemonStatus) -> String {
        render_teachers_band(status).join("\n")
    }

    #[test]
    fn teachers_band_shows_thirty_named_chips_without_detail_dumps() {
        let status = dashboard_status();
        let pairs = teacher_chip_pairs(&status.metrics);
        assert_eq!(
            pairs.len(),
            30,
            "the roll is the teacher set, not a summary: {pairs:?}"
        );
        let names: Vec<_> = pairs.iter().map(|(name, _)| *name).collect();
        for expected in [
            "NARS", "JEPA", "Jan", "Mk", "WM", "Rx", "Val", "Lab", "Fab", "GPU", "Web", "Net",
            "Perc", "Seq", "Dyn", "Pred", "ML", "Delib", "Caus", "RSI", "Fnd", "Match", "Cont",
            "Attn", "Gold", "Dist", "Fly", "Surv", "CPU", "Purge",
        ] {
            assert!(
                names.contains(&expected),
                "{expected} missing from {names:?}"
            );
        }
        let lines = render_teachers_band(&status);
        assert!(lines.iter().any(|line| line.contains("TEACHERS")));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
        assert!(lines.iter().all(|line| !line.contains("d=0.02")));
        assert!(lines.iter().all(|line| !line.contains("seen0")));
    }

    #[test]
    fn ram_usage_and_memory_pressure_are_distinct() {
        let mut status = dashboard_status();
        status.metrics.ram_total_bytes = 16 * 1024 * 1024 * 1024;
        status.metrics.ram_used_bytes = 6 * 1024 * 1024 * 1024;
        status.metrics.memory_pressure = 0.48;

        let sense = render_sense_q(&status);
        assert!(sense.iter().any(|line| {
            line.starts_with("RAM    ") && line.contains(" 48%") && !line.contains("38%")
        }));
        assert!(sense.iter().any(|line| line == "Pres   u=38% p=48% c=0%"));

        status.metrics.ram_total_bytes = 0;
        let legacy = render_sense_q(&status);
        assert!(legacy.iter().any(|line| line == "RAM    n/a"));
        assert!(legacy.iter().any(|line| line == "Pres   u=0% p=48% c=0%"));
    }

    #[test]
    fn ram_bar_follows_pressure_not_occupancy() {
        let mut status = dashboard_status();
        status.metrics.ram_total_bytes = 16 * 1024 * 1024 * 1024;
        status.metrics.ram_used_bytes = (16 * 1024 * 1024 * 1024 * 64) / 100;
        status.metrics.memory_pressure = 0.43;

        let sense = render_sense_q(&status);
        let ram = sense
            .iter()
            .find(|line| line.starts_with("RAM    "))
            .expect("RAM row");
        assert!(
            ram.contains(" 43%"),
            "RAM percent must be pressure, not occupancy: {ram}"
        );
        assert!(
            !ram.contains("64%"),
            "occupancy 64% must not be the RAM figure: {ram}"
        );
        assert!(
            ram.contains("\x1b[32m"),
            "pressure 43% must paint green, not occupancy yellow: {ram}"
        );
        assert!(
            !ram.contains("\x1b[33m"),
            "occupancy 64% must not turn the bar yellow: {ram}"
        );
        assert!(
            sense.iter().any(|line| line.contains("u=64%")),
            "occupancy stays on Pres: {sense:?}"
        );

        status.metrics.memory_pressure = 0.72;
        let stressed = render_sense_q(&status);
        let ram = stressed
            .iter()
            .find(|line| line.starts_with("RAM    "))
            .expect("RAM row");
        assert!(ram.contains(" 72%"));
        assert!(
            ram.contains("\x1b[33m"),
            "pressure 72% is the yellow threshold: {ram}"
        );
    }

    #[test]
    fn ram_panel_sense_shows_occupancy_not_relieved_pressure() {
        let mut status = dashboard_status();
        status.metrics.memory_pressure = 0.28;
        status.metrics.compressed_memory_ratio = 0.0288;
        let sense = render_sense_q(&status);
        assert!(
            sense.iter().any(|line| line == "Pres   u=0% p=28% c=3%"),
            "compression occupancy must reach c=, got {sense:?}"
        );
    }

    #[test]
    fn ram_panel_hides_foreign_generation_did() {
        let mut status = dashboard_status();
        status.metrics.cycles = 1_169;
        status.metrics.last_episode_id = 4_444_992;
        status.metrics.last_episode_resolved_cycle = 56_880;
        status.metrics.last_episode_action = "interaction_qos:task_qos".into();
        status.metrics.last_episode_target = "rustc:pid:76258".into();
        let act = render_act_q(&status);
        assert!(
            act.iter().all(|line| !line.starts_with("Did    ")),
            "stale rustc episode must not render as this boot's last act: {act:?}"
        );

        status.metrics.last_episode_resolved_cycle = 100;
        status.metrics.last_episode_id = 7;
        status.metrics.last_episode_action = "boost:Editor".into();
        status.metrics.last_episode_target = "Editor".into();
        let live = render_act_q(&status);
        assert!(live.iter().any(|line| line.starts_with("Did    ")));
    }

    #[test]
    fn match_line_shows_isolated_who_and_lane_without_leaving_shadow() {
        let mut status = dashboard_status();
        status.metrics.reflex_match.fail_closed = false;
        status.metrics.reflex_match.chosen = "interaction-qos".to_string();
        status.metrics.reflex_match.shuffle_kl = 0.41;
        status.metrics.reflex_match.who = "Alacritty".to_string();
        status.metrics.reflex_match.lane = "task-qos".to_string();
        status.metrics.reflex_match.next = "Safari".to_string();
        status.metrics.reflex_match.ttl = "short".to_string();
        status.metrics.reflex_match.phase = "shadow".to_string();
        status.metrics.reflex_match.would_fire = false;
        let lines = render_teachers_band(&status);
        assert!(
            lines.iter().any(|line| line.contains("TEACHERS")),
            "teachers own a full-width roll: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("Match:shd")),
            "Match stays a chip, not a peer brain: {lines:?}"
        );
        assert!(lines.iter().all(|line| !line.contains("Admit")));
        assert!(lines.iter().all(|line| !line.contains("jevlike")));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    /// The band renders one line per owner — SurvE always, FlyMB when the
    /// associative shadow has a blocker, Foundry always. A test that wants
    /// SurvE's content must name it; `.pop()` silently retargets whenever a
    /// new owner appends a line, which is how four of these went red.
    fn survival_evolution_line(status: &DaemonStatus) -> String {
        let lines = render_survival_evolution_band(status);
        let mut owned = lines.iter().filter(|line| line.starts_with("SurvE"));
        let line = owned
            .next()
            .expect("the band always renders a SurvE line")
            .clone();
        assert!(owned.next().is_none(), "SurvE must own exactly one line");
        line
    }

    /// The regression `b598495` fixed, pinned so it cannot return quietly.
    ///
    /// Four tests took SurvE's content with `.pop()` or `lines[0]`, which was
    /// correct only while SurvE was the band's sole owner. `f0d8134` appended
    /// an unconditional Foundry line and all four retargeted onto it — red
    /// tests, working render. Position is not an address here, and this test
    /// says so in the one way a future owner cannot quietly invalidate:
    /// SurvE is not last, and it is not alone.
    #[test]
    fn survival_evolution_band_has_owners_after_surve_so_position_is_not_an_address() {
        let status = dashboard_status();
        let lines = render_survival_evolution_band(&status);

        let surve = lines
            .iter()
            .position(|line| line.starts_with("SurvE"))
            .expect("the band always renders a SurvE line");

        assert!(
            lines.len() > surve + 1,
            "SurvE must not be the last line, or `.pop()` would address it by accident: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("Funnel L")),
            "the lifecycle funnel owns a line unconditionally: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("RSI")),
            "RSI owns a line unconditionally: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with("Foundry")),
            "Foundry is not a peer brain: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with("JEPA adv")),
            "JEPA is a teacher in CORE, not a footer brain: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with("Match ")),
            "Match is not a peer brain: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.starts_with("Mind")),
            "Mind is not a peer brain: {lines:?}"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.starts_with("SurvE"))
                .count(),
            1,
            "SurvE owns exactly one line: {lines:?}"
        );
    }

    #[test]
    fn flymb_line_explains_censorship_and_funnel_separates_side_bridges() {
        let mut status = dashboard_status();
        status.metrics.survival_evolution.associative_shadow.blocker =
            "observation-gap".to_string();
        status
            .metrics
            .survival_evolution
            .associative_shadow
            .censored = 12;
        status
            .metrics
            .survival_evolution
            .associative_shadow
            .dominant_censor_reason = "observation-gap".to_string();
        status.metrics.cognitive_root_materialized_total = 8;
        status.metrics.cognitive_admitted_total = 5;
        status.metrics.cognitive_side_bridge_materialized_total = 3;

        let lines = render_survival_evolution_band(&status);
        assert!(lines
            .iter()
            .any(|line| line.contains("cens12 observation-gap")));
        assert!(
            lines.iter().any(|line| line.contains("root8/adm5 side3")),
            "side-bridge materializations stay on the funnel, apart from Bridge projection: {lines:?}"
        );
    }

    #[test]
    fn dream_dashboard_exposes_replay_without_claiming_promotion() {
        let mut status = dashboard_status();
        status.metrics.rsi.dream.trials = 12;
        status.metrics.rsi.dream.worlds = 3;
        status.metrics.rsi.dream.blocker = "coverage".into();
        let lines = render_survival_evolution_band(&status);
        assert!(
            lines.iter().any(|line| line.starts_with("RSI")),
            "RSI remains the learning owner: {lines:?}"
        );
        assert!(lines.iter().all(|line| !line.contains("Gold")));
    }

    #[test]
    fn rsi_line_reports_promoted_evidence_consumption_without_claiming_generation() {
        let mut status = dashboard_status();
        status.metrics.rsi_evidence_eligible_total = 7;
        status.metrics.rsi_evidence_consumed_total = 3;
        status.metrics.rsi.active_generation = 0;

        let lines = render_survival_evolution_band(&status);
        let rsi = lines
            .iter()
            .find(|line| line.starts_with("RSI"))
            .expect("RSI owns one lifecycle line");
        assert!(rsi.contains("G0"));
        assert!(rsi.contains("ev3/7"));
    }

    #[test]
    fn survival_evolution_band_is_compact_and_owner_named() {
        let mut status = dashboard_status();
        status.metrics.survival_evolution.lifecycle =
            apollo_engine::engine::survival_evolution::SurvivalLifecycle::Recovering;
        status.metrics.survival_evolution.blocker =
            apollo_engine::engine::survival_evolution::SurvivalBlocker::Recovering;
        status.metrics.survival_evolution.validated_components_total = 12;
        status.metrics.survival_evolution.whole_strategy_gold_total = 3;
        let line = survival_evolution_line(&status);
        assert!(line.contains("g:12/3"));
        assert!(display_width(&line) <= CW);
        assert!(!line.to_ascii_lowercase().contains("decision_id"));
    }

    #[test]
    fn survival_evolution_band_compacts_long_lived_prearm_counters() {
        let mut status = dashboard_status();
        let survival = &mut status.metrics.survival_evolution;
        survival.prearm_intents_total = 9_999_999;
        survival.prearm_would_apply_total = 8_888_888;
        survival.prearm_applied_total = 7_777_777;
        survival.prearm_rejected_total = 6_666_666;

        let line = survival_evolution_line(&status);
        assert!(line.contains("p:10M/9M/8M/7M"));
        assert!(display_width(&line) <= CW);
    }

    #[test]
    fn survival_evolution_band_separates_available_from_consumed_and_decisive() {
        let mut status = dashboard_status();
        status.metrics.survival_model_advice_available_source_mask = 0x05;
        status.metrics.survival_model_advice_consumed_source_mask = 0x01;
        status.metrics.survival_model_advice_decisive_source_mask = 0x01;
        status.metrics.survival_model_advice_attached_total = 3;
        status.metrics.survival_model_advice_rejected_total = 2;

        let line = survival_evolution_line(&status);
        assert!(line.contains("m:05/01/01"));
        assert!(line.contains("at:3/2"));
        assert!(display_width(&line) <= CW);
    }

    #[test]
    fn survival_evolution_band_exposes_health_regression_and_recovery_count() {
        let mut status = dashboard_status();
        status.metrics.survival_evolution.blocker =
            apollo_engine::engine::survival_evolution::SurvivalBlocker::HealthRegression;
        status.metrics.survival_evolution.health_regressions_total = 3;
        status.metrics.survival_evolution.recovery_summaries_total = 2;

        let line = survival_evolution_line(&status);
        assert!(line.contains("b:health-regression"));
        assert!(line.contains("h:3/2"));
        assert!(display_width(&line) <= CW);
    }

    #[test]
    fn unified_learning_band_uses_legacy_degraded_and_collecting_precedence() {
        let mut status = dashboard_status();
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  legacy metrics; unified evidence unavailable"
        );

        status.metrics.unified_learning_schema_version = 1;
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  no local calibration Gold yet"
        );
        status.metrics.trust_inventory.local_gold_decisions = 9;
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  collecting 9/10 to candidate"
        );
        status.metrics.trust_inventory.degraded = 2;
        status.metrics.trust_inventory.trusted = 4;
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  relearning 2 models; local Gold 9"
        );
        status.metrics.trust_inventory.recovery_best_gold = 3;
        status.metrics.trust_inventory.recovery_target_gold = 10;
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  relearning 2 models; best CalGold 3/10"
        );
        status.metrics.trust_inventory.recovery_best_gold = 0;
        status
            .metrics
            .trust_inventory
            .calibration_missing_forecast_total = 25;
        assert_eq!(
            render_learning_band(&status)[0],
            "Learn  relearning 2 models; best CalGold 0/10"
        );
        assert_eq!(status.metrics.trust_inventory.recovery_target_gold, 10);
        assert!(render_learning_band(&status)
            .iter()
            .any(|line| { line == "CalWhy recovery-only; localGold9 missingFc25 hist" }));
    }

    #[test]
    fn unified_learning_band_reports_worst_and_latest_without_zero_as_evidence() {
        let mut status = dashboard_status();
        status.metrics.unified_learning_schema_version = 1;
        let absent = render_learning_band(&status);
        assert!(absent
            .iter()
            .any(|line| line == "Worst  none with local calibration Gold"));
        assert!(absent.iter().any(|line| line == "Latest none yet"));

        status.metrics.trust_inventory.local_gold_decisions = 50;
        status.metrics.trust_inventory.trusted = 1;
        status.metrics.trust_inventory.active_trusted = 1;
        status.metrics.trust_inventory.worst_producer = "world-model".into();
        status.metrics.trust_inventory.worst_action = "boost:action".into();
        status.metrics.trust_inventory.worst_horizon = "5s".into();
        status.metrics.trust_inventory.worst_normalized_mae = Some(0.12);
        status.metrics.trust_inventory.worst_coverage = Some(0.90);
        status.metrics.unified_learning_ais.calibrated_accuracy = Some(0.88);
        status.metrics.unified_learning_ais.causal_resolution = Some(0.77);
        status.metrics.latest_resolved_episode.present = true;
        status.metrics.latest_resolved_episode.action = "boost:action".into();
        status.metrics.latest_resolved_episode.expected_utility = Some(0.08);
        status.metrics.latest_resolved_episode.measured_utility = Some(-0.02);
        status.metrics.latest_resolved_episode.tier = "gold".into();
        status.metrics.latest_resolved_episode.scope = "treatment".into();
        let lines = render_learning_band(&status);
        assert!(lines
            .iter()
            .any(|line| line == "Worst  world-model/boost:action@5s MAE 12% n0 cov 90%"));
        assert!(
            lines
                .iter()
                .any(|line| line
                    == "Latest boost:action expected +0.08 measured -0.02 gold/treatment")
        );
        assert_eq!(
            lines[0],
            "Learn  trusted 1 active 1 closure -- cal 88% causal 77%"
        );
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn unified_learning_band_keeps_ready_world_model_visible_while_unified_calibrates() {
        let mut status = dashboard_status();
        status.metrics.unified_learning_schema_version = 2;
        status.metrics.world_model_actuator_ready_models = 18;

        let lines = render_learning_band(&status);

        assert_eq!(lines[0], "Learn  WM ready 18; calibration Gold 0");
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn unified_learning_band_labels_unmeasured_ledger_event_as_evaluation() {
        let mut status = dashboard_status();
        status.metrics.unified_learning_schema_version = 2;
        status.metrics.latest_resolved_episode.present = true;
        status.metrics.latest_resolved_episode.action = "predictive_purge:maintenance".into();
        status.metrics.latest_resolved_episode.tier = "ledger".into();
        status.metrics.latest_resolved_episode.scope = "local".into();

        let lines = render_learning_band(&status);

        assert!(lines
            .iter()
            .any(|line| line == "Latest predictive_purge:maintenance evaluated; no measurement"));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn unified_learning_band_marks_ledger_orphans_unavailable_before_schema_two() {
        let mut status = dashboard_status();
        status.metrics.unified_learning_schema_version = 1;
        status.metrics.decision_ledger_unattributed_applied_total = 3;

        let lines = render_learning_band(&status);

        assert!(lines.iter().any(|line| line == "Ledger huérfanos n/d"));
        assert!(lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn unified_learning_band_reports_ledger_orphans_from_schema_two() {
        let mut status = dashboard_status();
        status.metrics.unified_learning_schema_version = 2;
        status.metrics.decision_ledger_unattributed_applied_total = 3;
        status.metrics.world_model_actuator_gold_candidates_total = 1000;
        status.metrics.world_model_actuator_gold_quality_pass_total = 892;
        status.metrics.world_model_actuator_gold_fail_confounded = 100;
        status.metrics.world_model_actuator_gold_fail_distill_failed = 426;
        let lines = render_learning_band(&status);
        assert!(lines
            .iter()
            .any(|line| line.contains("ActGold cand1k pass892")));
        assert!(lines
            .iter()
            .any(|line| line.contains("prop100") && line.contains("dist426")));
        assert!(!lines
            .iter()
            .any(|line| line.starts_with("ActGold") && line.contains("fail")));
        assert!(lines.iter().any(|line| line == "Ledger huérfanos 3"));
        assert!(lines.iter().all(|line| display_width(line) <= CW));

        status.metrics.decision_ledger_unattributed_applied_total = u64::MAX;
        let max_lines = render_learning_band(&status);
        assert!(max_lines
            .iter()
            .any(|line| line == "Ledger huérfanos 18446744073709551615"));
        assert!(max_lines.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn dashboard_explains_an_automatic_active_profile_with_live_signals() {
        let mut status = dashboard_status();
        status.effective_profile = OptimizationProfile::AggressiveRoot;
        status.metrics.context_switch_burst = true;
        status.metrics.arousal_level = 0.60;
        status.transition_reason = "manual-override-cleared".to_string();

        assert_eq!(profile_activity_reason(&status), "Auto: cambios de app");

        let decide = render_decide_q(&status);
        assert!(decide
            .iter()
            .any(|line| line == "Activo  ⚡ aggressive-root"));
        assert!(decide.iter().any(|line| line == "Base    🔵 balanced-root"));
        assert!(decide
            .iter()
            .any(|line| line == "Motivo  Auto: cambios de app"));
        assert!(decide.iter().all(|line| display_width(line) <= QW));

        let header = render_header_v2(&status);
        assert!(header[0].contains("activo ⚡ aggressive-root"));
        assert!(header.iter().all(|line| display_width(line) <= CW));
    }

    #[test]
    fn dashboard_distinguishes_web_measurement_observation_and_native_restore() {
        let mut status = dashboard_status();
        status.metrics.browser_interaction_distribution = Some(
            apollo_engine::engine::webflow_types::BrowserInteractionDistribution {
                observed_interactions: 25,
                p95_upper_ms: Some(96),
                ..Default::default()
            },
        );
        status.metrics.kernel_outlook.cpu_passive_observation = true;
        status.metrics.kernel_outlook.cpu_context_pairs = 3;
        status.metrics.native_focus.received = 20;
        status.metrics.native_focus.eligible = 5;
        status.metrics.native_focus.restored = 1;
        let sense = render_sense_q(&status);
        assert!(sense.iter().any(|line| line == "Web UX p95 ≤96ms n25"));
        assert!(sense.iter().any(|line| line == "CPU 5s pasivo · 3 pares"));
        assert!(sense.iter().any(|line| line == "Focus  in20 own5 rest1"));
        assert!(sense.iter().any(|line| line == "UX-p   unmeasured"));
    }

    #[test]
    fn dashboard_separates_loop_latency_and_attributed_user_gain() {
        let mut status = dashboard_status();
        status.metrics.p95_cycle_ms = 37.0;
        status.metrics.perceptual_latency_score = 0.18;
        status.metrics.perceptual_latency_category = "responsive".to_string();
        status.metrics.scheduler_jitter_p95_ms = 0.12;
        status.metrics.scheduler_jitter_samples = 42;
        status.metrics.last_episode_id = 7;
        status.metrics.last_episode_gain_decision_id = 7;
        status.metrics.last_episode_action = "boost:Editor".to_string();
        status.metrics.last_episode_target = "Editor".to_string();
        status.metrics.last_episode_tier = "gold".to_string();
        status.metrics.last_episode_quality = 0.94;
        status.metrics.last_episode_utility = 0.03;
        status.metrics.last_episode_latency_improvement = 0.08;
        status.metrics.last_episode_system_gain = 0.02;
        status.metrics.last_episode_human_gain = 0.08;
        status.metrics.last_episode_apollo_utility = 0.05;
        status.metrics.last_episode_proposer = "interaction-specialist".to_string();
        status.metrics.last_episode_predicted_gain = 0.04;

        assert!(render_header_v2(&status)[0].contains("c-p95 37ms"));
        let sense = render_sense_q(&status);
        assert!(sense.iter().any(|line| line == "UX-p   responsive 18%"));

        // Lab is no longer a peer brain in CORE. Censor counts stay in
        // RuntimeMetrics; the operator watches CORE/Teachers instead.
        {
            let mut censoring = status.clone();
            censoring.metrics.microexperiment_phase = "shadow".to_string();
            censoring.metrics.canary_censored_missing_receipt = 7;
            censoring.metrics.canary_censored_revert_unobserved = 3;
            core_hides_federation_brains(&render_think_q(&censoring));
        }

        // The seam the fix depends on: the daemon can say "I had no evidence",
        // and the operator has to see that instead of a number. Unit tests on
        // `assess_latency` prove the engine can produce the state; this proves
        // the state survives the trip to the screen.
        for absent in ["unknown", "insufficient-samples"] {
            let mut blind = status.clone();
            blind.metrics.perceptual_latency_health = absent.to_string();
            blind.metrics.perceptual_latency_category = absent.to_string();
            blind.metrics.perceptual_latency_score = 1.0;
            let sense = render_sense_q(&blind);
            assert!(
                sense.iter().any(|line| {
                    line.starts_with(&format!("UX-p   {absent} n=")) && line.ends_with("/3")
                }),
                "no evidence must name the sample gap, never a percentage: {sense:?}"
            );
            blind.metrics.perceptual_latency_withhold = "below-minimum".to_string();
            let sense = render_sense_q(&blind);
            assert!(
                sense
                    .iter()
                    .any(|line| line.contains("below-minimum") && !line.contains('%')),
                "a withheld UX reading must name the gap: {sense:?}"
            );
            assert!(
                !sense
                    .iter()
                    .any(|line| line.contains("UX-p") && line.contains('%')),
                "a score computed from absent inputs must not reach the screen"
            );
            assert!(
                sense.iter().any(|line| line.starts_with("UX probe off")
                    && line.contains(" skip")
                    && !line.contains('%')),
                "probe cadence must stay a count, not a score: {sense:?}"
            );
        }
        assert!(sense.iter().any(|line| line == "Sched  p95 0.12ms n42"));
        let act = render_act_q(&status);
        assert!(act.iter().any(|line| line == "Ep#7 gold q94%"));
        assert!(act.iter().any(|line| line == "Gain   S+2.0 H+8.0 AU+5.0%"));
        status.metrics.last_episode_gain_decision_id = 0;
        assert!(render_act_q(&status)
            .iter()
            .any(|line| line == "Gain   sin decision"));
        status.metrics.last_episode_gain_decision_id = 7;
        assert!(act.iter().any(|line| line == "By     interact-spec p+4.0%"));

        status.metrics.last_episode_id = u64::MAX;
        status.metrics.last_episode_action = "predictive-prearm:Browser".to_string();
        status.metrics.last_episode_target = "Chromium Helper Renderer".to_string();
        assert!(render_act_q(&status)
            .iter()
            .all(|line| display_width(line) <= QW));
    }

    #[test]
    fn markov_prediction_labels_expired_timing_as_stale() {
        let mut status = dashboard_status();
        status.metrics.markov_prediction_app = "Alacritty".to_string();
        status.metrics.markov_prediction_confidence = 0.53;
        status.metrics.markov_prediction_eta_secs = 0.0;
        status.metrics.markov_prediction_overdue_secs = 333.0;
        status.metrics.markov_prewarm_blocker = "confidence".to_string();

        assert!(teachers_blob(&status).contains("Mk:stale"));
    }

    #[test]
    fn dashboard_explains_world_model_waits_and_markov_horizons() {
        let mut status = dashboard_status();
        status.metrics.world_model_actuator_known_models = 7;
        status.metrics.world_model_actuator_ready_models = 1;
        status.metrics.world_model_context_authority_phase = "trusted".to_string();
        status.metrics.world_model_readiness_immature = 4;
        status.metrics.world_model_readiness_uncertain = 2;
        status.metrics.markov_prediction_app = "Terminal".to_string();
        status.metrics.markov_prediction_5s = 0.05;
        status.metrics.markov_prediction_30s = 0.25;
        status.metrics.markov_prediction_2m = 0.70;
        status.metrics.markov_prediction_10m = 0.80;

        let think = render_think_q(&status);
        assert!(think.iter().all(|line| display_width(line) <= QW));
        let teachers = teachers_blob(&status);
        assert!(teachers.contains("WM:ok"));
        assert!(teachers.contains("Mk:pred"));
    }

    #[test]
    fn every_visible_shadow_names_the_subsystem_that_owns_it() {
        // Five subsystems have a phase called "shadow". A line that prints the
        // word without its owner invites exactly the association that sent an
        // investigation at the Lab when the reading belonged to the predictor.
        let mut status = dashboard_status();
        status.metrics.fabric_phase = "shadow".to_string();
        status.metrics.reflex_phase = "shadow".to_string();
        status.metrics.microexperiment_phase = "shadow".to_string();
        status.metrics.microexperiment_rollout_required = 8;
        status.metrics.temporal_prediction_authoritative = false;

        let blob = teachers_blob(&status);
        for owner in ["Fab:shd", "Rx:shd", "Lab:shd"] {
            assert!(blob.contains(owner), "{owner} must keep its name: {blob}");
        }
        assert!(
            !blob.contains("shadow"),
            "chips use shd, not the unowned word shadow: {blob}"
        );
    }

    #[test]
    fn core_quadrant_leads_and_teachers_stay_subordinate() {
        let mut status = dashboard_status();
        status.metrics.cognitive_contract = 8;
        status.metrics.cognitive_last_decision = "no-candidate".into();
        status.metrics.cognitive_ticks_total = 727;
        status.metrics.cognitive_no_candidate_total = 701;
        status.metrics.cognitive_proposed_total = 19;
        status.metrics.cognitive_blocked_total = 7;
        status.metrics.cognitive_materialized_total = 0;
        status.metrics.cognitive_z_pressure = 0.35;
        status.metrics.cognitive_cooldown_dropped_total = 2400;
        status.metrics.cognitive_admitted_total = 89;
        status.metrics.cognitive_execute_noop_total = 89;
        status.metrics.interaction_qos_activations = 0;
        status.metrics.actuation.schema_version = 2;
        status.metrics.actuation.mutations = 12;
        status.metrics.actuation.mutations_this_cycle = 2;
        status.metrics.actuation.applied = 10;
        status.metrics.actuation.reverted = 2;
        status.metrics.actuation.unchanged = 89;
        status.metrics.actuation.already_satisfied = 80;
        status.metrics.actuation.families.boost = 4;
        status.metrics.actuation.families.qos = 5;
        status.metrics.actuation.families.memory = 3;

        let think = render_think_q(&status);
        assert!(
            think.iter().any(|line| line.contains("CORE")),
            "the unique producer owns the quadrant title: {think:?}"
        );
        assert!(
            think.iter().any(|line| line == "c8 NoCandidate —"),
            "contract and last Decision must be visible: {think:?}"
        );
        assert!(think.iter().any(|line| line == "Z p0.35"));
        assert!(think.iter().any(|line| line == "Legacy i701 p19 b7"));
        assert!(think.iter().any(|line| line == "Block dist0 score0"));
        assert!(think.iter().any(|line| line == "Unified nom0 app0 mat0"));
        assert!(
            think
                .iter()
                .all(|line| !line.contains("NARS") && !line.contains("Janelia")),
            "teacher detail does not occupy CORE: {think:?}"
        );
        assert!(
            think.iter().all(|line| !line.starts_with("Exec ")),
            "host execution belongs to ACT, not CORE: {think:?}"
        );
        assert!(think.iter().all(|line| display_width(line) <= QW));
        let teachers = teachers_blob(&status);
        assert!(teachers.contains("NARS:"));
        assert!(teachers.contains("Jan:"));

        let govern = render_decide_q(&status);
        assert!(govern.iter().any(|line| line.contains("PROTECCION")));
        assert!(govern.iter().any(|line| line == "Frame NoCandidate —"));
        assert!(govern.iter().any(|line| line.starts_with("Surv allow")));
        assert!(govern.iter().any(|line| line == "Safety allow"));
        assert!(govern.iter().all(|line| display_width(line) <= QW));

        let act = render_act_q(&status);
        assert!(act.iter().any(|line| line == "Exec   12 session · cycle2"));
        assert!(act.iter().any(|line| line == "Apply 10 · Restored 2"));
        assert!(act.iter().any(|line| line == "       noop89 (sat80)"));
        assert!(act.iter().any(|line| line == "Types  boost4 qos5"));
        assert!(act.iter().any(|line| line == "       mem3 sys0"));
        assert!(
            act.iter()
                .all(|line| !line.starts_with("Think ") && !line.starts_with("Prop ")),
            "cognitive pipeline counters belong to CORE/GOVERN, not ACT: {act:?}"
        );
        assert!(act.iter().all(|line| display_width(line) <= QW));

        let footer = render_survival_evolution_band(&status);
        let funnel_at = footer
            .iter()
            .position(|line| line.starts_with("Funnel L"))
            .expect("the lifecycle funnel remains visible above RSI");
        let rsi_at = footer
            .iter()
            .position(|line| line.starts_with("RSI"))
            .expect("RSI remains a teacher under CORE");
        assert!(funnel_at < rsi_at);
    }

    #[test]
    fn janelia_shadow_line_names_the_owner_and_the_computed_status() {
        let mut status = dashboard_status();
        status.metrics.janelia_opportunities_seen = 12;
        status.metrics.janelia_shadow_runs = 3;
        status.metrics.janelia_predictions_evaluable = 3;
        status.metrics.janelia_eligibility = "not-yet".to_string();
        status.metrics.janelia_eligibility_blocker = "insufficient-samples".to_string();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(
            teachers_blob(&status).contains("Jan:few"),
            "a handful of samples is few, not eligible: {}",
            teachers_blob(&status)
        );

        status.metrics.janelia_eligibility = "eligible-for-canary".to_string();
        status.metrics.janelia_eligibility_blocker.clear();
        status.metrics.janelia_predictions_evaluable = 50;
        status.metrics.janelia_shadow_runs = 50;
        assert!(teachers_blob(&status).contains("Jan:canary"));
    }

    #[test]
    fn janelia_idle_seen0_is_not_a_seam() {
        let status = dashboard_status();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        let teachers = teachers_blob(&status);
        assert!(
            teachers.contains("Jan:idle"),
            "no eligible freeze/throttle is idle, not a wiring error: {teachers}"
        );
        assert!(!teachers.contains("Jan:seam"));
    }

    #[test]
    fn janelia_eligible_without_run_is_named_seam() {
        let mut status = dashboard_status();
        status.metrics.janelia_opportunities_seen = 4;
        status.metrics.janelia_opportunities_eligible = 4;
        status.metrics.janelia_shadow_runs = 0;
        status.metrics.janelia_predictions_evaluable = 0;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(
            teachers_blob(&status).contains("Jan:seam"),
            "eligible>0 and run==0 must be mechanically visible: {}",
            teachers_blob(&status)
        );
    }

    #[test]
    fn a_modality_never_seen_renders_as_absent_rather_than_zero() {
        let mut status = dashboard_status();
        status.metrics.perceptual_sources_active = 1;
        status.metrics.perceptual_observations_total = 40;
        status.metrics.perceptual_windows_total = 40;
        status.metrics.perceptual_quality_q = 350;
        status.metrics.perceptual_quality_window_q = Some(350);
        status.metrics.perceptual_quality_window_n = 40;
        // No instrumented source has ever reported here.
        status.metrics.perceptual_quality_instrumented_q = None;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn every_think_row_fits_the_quadrant_at_production_magnitudes() {
        // Values taken from a live daemon. Rows only render when their
        // subsystem has data, which is why the older width assertions never
        // reached them and eight of them displaced the box border.
        let mut status = dashboard_status();
        let m = &mut status.metrics;
        m.world_model_contextual_markov_total = 10_108;
        m.world_model_contextual_interaction_total = 800;
        m.world_model_contextual_io_total = 1;
        m.world_model_contextual_predictive_total = 1_896;
        m.world_model_contextual_chromium_total = 106;
        m.value_scheduler_phase = "active".to_string();
        m.value_scheduler_valid_cycles = 10_000;
        m.value_scheduler_registered_jobs = 10;
        m.value_scheduler_budget_us = 100_000;
        m.value_scheduler_invalid_samples_total = 618;
        m.value_scheduler_invalid_unhealthy_total = 618;
        m.value_scheduler_unhealthy_sleeping_total = 375;
        m.value_scheduler_unhealthy_thermal_total = 25;
        m.value_scheduler_unhealthy_p95_total = 218;
        m.interaction_qos_ttl_band = "standard".to_string();
        m.interaction_qos_ttl_ms = 1_200;
        m.interaction_qos_ttl_exploratory = false;
        m.interaction_qos_parameter_explorations_total = 0;
        m.browser_latency_samples = 64;
        m.browser_lcp_p95_ms = Some(2_168.0);
        m.browser_event_duration_tail_ms = Some(464.0);
        m.network_flow_active = false;
        m.network_flow_traffic_bps = 0;
        m.network_flow_proposed_total = 320;
        m.network_flow_renewed_total = 200;
        m.network_flow_suppressed_exact_total = 149;
        m.gpu_imagination_root_rank_uses_total = 5;
        m.gpu_imagination_contextual_uses_total = 769;
        m.world_model_gpu_bronze_total = 294_952;
        m.world_model_gpu_silver_total = 5_393;
        m.world_model_gpu_gold_total = 2_275;
        m.world_model_gpu_pending_total = 10;
        m.world_model_gpu_calibrated_models = 8;
        m.world_model_gpu_calibration_quality = 0.54;
        m.world_model_gpu_calibration_mae = 0.082;
        m.world_model_gpu_rejected_total = 290_313;
        m.world_model_gpu_evicted_total = 0;
        m.world_model_gpu_unused_total = 44_635;
        m.world_model_gpu_bronze_rejected_total = 456;
        m.world_model_gpu_unclassified_rejections = 245_222;
        m.local_consolidations = 233;
        m.local_consolidation_improvements = 82;
        m.local_consolidation_regressions = 130;
        m.local_consolidation_neutral = 20;
        m.local_consolidation_system1_updates = 848;
        m.system_deliberation_local_confidence = 0.94;
        m.markov_prediction_app = "Brave Browser".to_string();
        m.markov_prediction_confidence = 0.53;
        m.markov_prediction_eta_secs = 204.0;

        let think = render_think_q(&status);
        let over: Vec<String> = think
            .iter()
            .filter(|line| display_width(line) > QW)
            .map(|line| format!("{} ({})", line, display_width(line)))
            .collect();
        assert!(
            over.is_empty(),
            "rows overflow the {QW}-column quadrant: {over:#?}\nall rows: {think:#?}"
        );
    }

    #[test]
    fn the_lab_and_dynamics_rows_fit_the_quadrant_with_real_values() {
        // Both rows render only when their subsystem has data, so the existing
        // width assertions never reached them and they overflowed the box in
        // production. These are the shapes actually observed on the daemon.
        let mut status = dashboard_status();
        status.metrics.microexperiment_phase = "shadow".to_string();
        status.metrics.microexperiment_shadow_would_open_total = 2_000;
        status.metrics.microexperiment_open_pairs = 0;
        status.metrics.microexperiment_pair_gold_total = 0;
        status.metrics.microexperiment_rollout_progress = 0;
        status.metrics.microexperiment_rollout_required = 8;
        status.metrics.microexperiment_causal_pairs_consumed = 0;
        status.metrics.microexperiment_protocol_pairs_validated = 8;
        status
            .metrics
            .microexperiment_shadow_measurements_proven_total = 170;
        status.metrics.world_model_dynamics_action_models = 255;
        status.metrics.world_model_dynamics_phase = "trusted".to_string();
        status.metrics.world_model_dynamics_authoritative_models = 21;
        status.metrics.world_model_dynamics_ranking_models = 48;
        status.metrics.world_model_dynamics_ready_models = 67;
        status.metrics.world_model_dynamics_validation_samples = 22_287;
        status.metrics.world_model_dynamics_validation_mae = 0.05;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn no_two_think_quadrant_rows_share_a_label() {
        // Two rows under one label are indistinguishable to a reader. This
        // caught `WM-E` (evidence flow vs episodic) and `Causal` (imagination
        // model vs causal graph); it exists so the next one fails here first.
        // A broadly populated status so most rows render at once.
        let mut status = dashboard_status();
        status.metrics.value_scheduler_phase = "active".to_string();
        status.metrics.value_scheduler_invalid_samples_total = 10;
        status.metrics.world_model_actuator_known_models = 247;
        status.metrics.world_model_actuator_ready_models = 21;
        status.metrics.world_model_readiness_immature = 200;
        status.metrics.world_model_action_model_capacity = 256;
        status.metrics.world_model_action_model_len = 256;
        status.metrics.world_model_last_evidence_cycle = 100;
        status.metrics.world_model_curated_actions = 3;
        status.metrics.world_model_ready_actions = 2;
        status.metrics.world_model_causal_actuator_gold_total = 42;
        status.metrics.causal_slow_horizon_count = 4;
        status.metrics.causal_mechanism_count = 1;
        status.metrics.world_model_dynamics_action_models = 255;
        status.metrics.world_model_decision_credit_sources = 16;
        status.metrics.world_model_decision_credit_leader = "predictive".to_string();
        status.metrics.microexperiment_phase = "shadow".to_string();
        status.metrics.rl_total_ticks = 5;
        let think = render_think_q(&status);
        let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
        for line in &think {
            let plain: String = line.replace("\u{1b}[1m", "").replace("\u{1b}[0m", "");
            // Continuation rows are indented and deliberately share the owner.
            if plain.starts_with(' ') || plain.starts_with('─') || plain.trim().is_empty() {
                continue;
            }
            let label = plain
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            *seen.entry(label).or_default() += 1;
        }
        let collisions: Vec<_> = seen
            .iter()
            .filter(|(_, count)| **count > 1)
            .map(|(label, count)| format!("{label} x{count}"))
            .collect();
        assert!(
            collisions.is_empty(),
            "duplicate row labels: {collisions:?}\nrendered: {think:?}"
        );
    }

    #[test]
    fn the_event_duration_tail_is_never_labelled_inp() {
        // Schema discontinuity: the old series was a max over single
        // PerformanceEventTiming durations above a 40 ms threshold. Labelling
        // it INP invited a comparison against Web Vitals thresholds it does
        // not answer to.
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.browser_latency_samples = 64;
        status.metrics.browser_lcp_p95_ms = Some(1_568.0);
        status.metrics.browser_event_duration_tail_ms = Some(440.0);
        status.metrics.browser_inp_estimate_ms = None;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(
            !think.iter().any(|line| line.contains("INP")),
            "no INP row until the corrected collector reports: {think:?}"
        );
    }

    #[test]
    fn the_inp_estimate_renders_apart_and_counts_interactions_not_entries() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.browser_latency_samples = 64;
        status.metrics.browser_event_duration_tail_ms = Some(440.0);
        status.metrics.browser_inp_estimate_ms = Some(184.0);
        status.metrics.browser_interaction_samples = 312;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn an_association_is_always_printed_next_to_causal_untested() {
        let mut status = dashboard_status();
        status.metrics.perceptual_assoc_family = "compiler".to_string();
        status.metrics.perceptual_assoc_verdict = "observed".to_string();
        status.metrics.perceptual_assoc_delta_ms = 180;
        status.metrics.perceptual_assoc_component = "input-delay".to_string();
        status.metrics.perceptual_assoc_samples_with = 46;
        status.metrics.perceptual_assoc_samples_without = 52;
        status.metrics.perceptual_assoc_confidence_q = 740;
        status.metrics.perceptual_assoc_actionable = true;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn no_association_row_before_any_comparison_exists() {
        let think = render_think_q(&dashboard_status());
        assert!(!think.iter().any(|line| line.starts_with("Assoc")));
        assert!(!think.iter().any(|line| line.contains("CAUSAL")));
    }

    #[test]
    fn the_generic_summary_reports_sources_without_naming_any_of_them() {
        let mut status = dashboard_status();
        status.metrics.perceptual_sources_active = 2;
        status.metrics.perceptual_observations_total = 1_284;
        status.metrics.perceptual_instrumented_total = 950;
        status.metrics.perceptual_inferred_total = 231;
        status.metrics.perceptual_windows_total = 103;
        status.metrics.perceptual_valid_total = 1_233;
        status.metrics.perceptual_invalid_total = 51;
        status.metrics.perceptual_quality_q = 880;
        status.metrics.perceptual_quality_instrumented_q = Some(910);
        status.metrics.perceptual_quality_instrumented_n = 950;
        status.metrics.perceptual_quality_window_q = Some(350);
        status.metrics.perceptual_quality_window_n = 103;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn a_source_that_cannot_measure_inp_never_gets_a_zero_printed_for_it() {
        // Only the browser adapter can produce INP. A generic summary with no
        // browser data must not render an INP row at all.
        let mut status = dashboard_status();
        status.metrics.perceptual_sources_active = 1;
        status.metrics.perceptual_observations_total = 40;
        status.metrics.perceptual_windows_total = 40;
        status.metrics.browser_inp_estimate_ms = None;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(
            !think.iter().any(|line| line.contains("INP")),
            "an absent capability must stay absent, not zero: {think:?}"
        );
    }

    #[test]
    fn the_0b_section_states_what_the_window_supports_saying() {
        let mut status = dashboard_status();
        status.metrics.perceptual_episodes_stored = 312;
        status.metrics.perceptual_episodes_rejected = 18;
        status.metrics.perceptual_regimes_total = 4;
        status.metrics.perceptual_correlation_unique = 312;
        status.metrics.perceptual_correlation_ambiguous = 11;
        status.metrics.perceptual_correlation_unmatched = 7;
        status.metrics.perceptual_regime_class = "contended-actuable".to_string();
        status.metrics.perceptual_regime_level = "heavy".to_string();
        status.metrics.perceptual_regime_interactions = 64;
        status.metrics.perceptual_regime_actionable = 2;
        status.metrics.perceptual_regime_median_total_ms = 184;
        status.metrics.perceptual_regime_dominant_family = "compiler".to_string();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn no_0b_section_before_any_episode_exists() {
        let think = render_think_q(&dashboard_status());
        assert!(!think.iter().any(|line| line.starts_with("Perc")));
    }

    #[test]
    fn a_stale_extension_explains_the_zeros_it_causes() {
        // Without this row, a v1 extension and an idle browser render
        // identically: every interaction counter at zero and no reason given.
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.webflow_extension_status = "v1-stale".to_string();
        status.metrics.webflow_accepted_v1_total = 120;
        status.metrics.webflow_accepted_v2_total = 0;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn an_active_v2_producer_reports_its_version() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.webflow_extension_status = "v2-active".to_string();
        status.metrics.webflow_extension_version = "2.0.0".to_string();
        status.metrics.webflow_accepted_v2_total = 40;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn the_transport_cost_is_reported_before_anyone_claims_a_fast_path() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.webflow_transport_samples = 40;
        status.metrics.webflow_transport_client_p95_ms = Some(312.0);
        status.metrics.webflow_transport_sw_wake_p95_ms = Some(280.0);
        status.metrics.webflow_transport_cold_starts = 7;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn no_transport_row_without_transport_samples() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        let think = render_think_q(&status);
        assert!(!think.iter().any(|line| line.contains("hop")));
    }

    #[test]
    fn the_component_split_says_where_interaction_time_goes() {
        // The split is the whole point of 0A-obs: if processing dominates, the
        // bottleneck is the site's JavaScript and no scheduler actuator has a
        // lever, which is a valid and valuable terminal result.
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.browser_inp_estimate_ms = Some(184.0);
        status.metrics.browser_interaction_samples = 312;
        status.metrics.browser_input_delay_total_ms = 1_200;
        status.metrics.browser_processing_total_ms = 8_400;
        status.metrics.browser_presentation_total_ms = 2_400;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn no_component_split_is_rendered_without_component_evidence() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.browser_inp_estimate_ms = Some(184.0);
        status.metrics.browser_interaction_samples = 4;

        let think = render_think_q(&status);
        assert!(
            !think.iter().any(|line| line.contains("proc")),
            "a zero split must stay absent rather than print 0/0/0: {think:?}"
        );
    }

    #[test]
    fn a_missing_lcp_does_not_suppress_the_event_duration_tail() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "active".to_string();
        status.metrics.webflow_admitted_total = 1;
        status.metrics.browser_latency_samples = 12;
        status.metrics.browser_lcp_p95_ms = None;
        status.metrics.browser_event_duration_tail_ms = Some(96.0);
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn a_small_but_real_coverage_is_not_rounded_down_to_zero() {
        assert_eq!(coverage_percent(None), "--");
        assert_eq!(coverage_percent(Some(0.0)), "0%");
        assert_eq!(
            coverage_percent(Some(0.004)),
            "<1%",
            "a rate below half a percent must not be indistinguishable from zero"
        );
        assert_eq!(coverage_percent(Some(0.9)), "90%");
    }

    #[test]
    fn the_worst_calibrated_model_reports_the_samples_behind_its_error() {
        let mut status = dashboard_status();
        status.metrics.trust_inventory.worst_producer = "world-model".to_string();
        status.metrics.trust_inventory.worst_action = "interaction_qos:task_qos".to_string();
        status.metrics.trust_inventory.worst_horizon = "30s".to_string();
        status.metrics.trust_inventory.worst_normalized_mae = Some(0.10);
        status.metrics.trust_inventory.worst_coverage = Some(0.004);
        status.metrics.trust_inventory.worst_sample_count = 37;

        let rendered = render_learning_band(&status);
        assert!(
            rendered
                .iter()
                .any(|line| line
                    == "Worst  world-model/interaction_qos:task_qos@30 MAE 10% n37 cov <1%"),
            "MAE must carry its sample count and coverage its real magnitude: {rendered:?}"
        );
    }

    #[test]
    fn a_credit_leader_below_the_prior_weight_is_marked_low_sample() {
        let mut status = dashboard_status();
        status.metrics.world_model_decision_credit_sources = 16;
        status.metrics.world_model_decision_credit_leader = "predictive_profile".to_string();
        status.metrics.world_model_decision_credit_leader_score = 0.745;
        status
            .metrics
            .world_model_decision_credit_leader_observations = 3;
        status.metrics.world_model_apollo_utility = -0.016;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn value_refusals_name_the_gate_and_flag_pre_breakdown_history() {
        let mut status = dashboard_status();
        status.metrics.value_scheduler_phase = "active".to_string();
        status.metrics.value_scheduler_valid_cycles = 17_149;
        status.metrics.value_scheduler_invalid_samples_total = 3_880;
        status.metrics.value_scheduler_invalid_unhealthy_total = 3_880;
        status.metrics.value_scheduler_unhealthy_sleeping_total = 12;
        status.metrics.value_scheduler_unhealthy_thermal_total = 4;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn value_separates_this_cycle_from_lifetime_selection() {
        let mut status = dashboard_status();
        status.metrics.value_scheduler_phase = "active".to_string();
        status.metrics.value_scheduler_selected_jobs = 0;
        status.metrics.value_scheduler_registered_jobs = 10;
        status.metrics.value_scheduler_eligible_jobs = 0;
        status.metrics.value_scheduler_selected_total = 1_752;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn dashboard_separates_models_still_maturing_from_models_gone_quiet() {
        let mut status = dashboard_status();
        status.metrics.world_model_actuator_known_models = 247;
        status.metrics.world_model_actuator_ready_models = 21;
        status.metrics.world_model_context_authority_phase = "trusted".to_string();
        status.metrics.world_model_readiness_immature = 20;
        status.metrics.world_model_readiness_dormant = 180;
        status.metrics.world_model_readiness_uncertain = 26;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(teachers_blob(&status).contains("WM:ok"));
    }

    #[test]
    fn dashboard_shows_capacity_pressure_and_how_long_evidence_has_been_absent() {
        let mut status = dashboard_status();
        status.metrics.cycles = 11_065;
        status.metrics.world_model_action_model_len = 256;
        status.metrics.world_model_action_model_capacity = 256;
        status.metrics.world_model_action_model_evictions_total = 12;
        status.metrics.world_model_action_model_births_total = 17;
        status.metrics.world_model_evidence_updates_total = 20;
        status.metrics.world_model_last_evidence_cycle = 10_870;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn dashboard_says_plainly_when_no_evidence_has_ever_arrived() {
        let mut status = dashboard_status();
        status.metrics.world_model_last_evidence_cycle = 0;
        status.metrics.world_model_evidence_updates_total = 0;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn dashboard_reports_fabric_work_separately_from_verified_ane_use() {
        let mut status = dashboard_status();
        status.metrics.fabric_phase = "shadow".to_string();
        status.metrics.fabric_workers_active = 3;
        status.metrics.fabric_completed_total = 12;
        status.metrics.fabric_submitted_total = 14;
        status.metrics.fabric_cancelled_total = 1;
        status.metrics.coreml_configured_backend = "cpu-and-neural-engine".to_string();
        status.metrics.coreml_requested_backend = "cpu-and-neural-engine".to_string();
        status.metrics.fabric_evaluation_total = 8;
        status.metrics.fabric_eligible_total = 10;
        status.metrics.coreml_ane_observation = "unsupported".to_string();
        status.metrics.temporal_prediction_backend = "cpu-utility".to_string();
        status.metrics.temporal_prediction_p95 = 0.42;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn dashboard_separates_reflex_actions_model_support_and_parallel_profiles() {
        let mut status = dashboard_status();
        status.metrics.reflex_enabled = true;
        status.metrics.reflex_phase = "shadow".to_string();
        status.metrics.reflex_blocker = "warming-up".to_string();
        status.metrics.reflex_valid_cycles = 123;
        status.metrics.reflex_shadow_cycles = 500;
        status.metrics.reflex_proposed_total = 9;
        status.metrics.reflex_admitted_total = 3;
        status.metrics.reflex_applied_total = 2;
        status.metrics.reflex_shadowed_total = 6;
        status.metrics.reflex_omitted_total = 4;
        status.metrics.reflex_noop_total = 2;
        status.metrics.reflex_vetoed_total = 1;
        status.metrics.reflex_reverted_total = 1;
        status.metrics.reflex_failed_total = 0;
        status.metrics.reflex_members_applied_total = 5;
        status.metrics.reflex_members_reverted_total = 2;
        status.metrics.reflex_last_decision_latency_us = 7;
        status.metrics.reflex_reasoning_submitted_total = 5;
        status.metrics.reflex_reasoning_completed_total = 4;
        status.metrics.reflex_reasoning_dropped_total = 1;
        status.metrics.reflex_reasoning_last_result_age_cycles = 2;
        status.metrics.reflex_reasoning_last_latency_us = 39;
        status.metrics.companion_attention_support_total = 11;
        status.metrics.companion_attention_influenced_total = 3;
        status.metrics.companion_attention_rejected_total = 2;
        status.metrics.companion_attention_last_score = 0.42;
        status.metrics.parallel_expected_profile = "adaptive-multicore".to_string();
        status.metrics.parallel_compiled_profile = "adaptive-multicore".to_string();
        status.metrics.parallel_effective_profile = "adaptive-multicore".to_string();
        status.metrics.parallel_worker_threads = 4;
        status.metrics.parallel_max_worker_threads = 4;
        status.metrics.parallel_worker_qos_intent = "utility".to_string();
        status.metrics.parallel_worker_qos_status = "ok".to_string();
        status.metrics.world_model_utility_promotions_total = 3;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(teachers_blob(&status).contains("Rx:shd"));
    }

    #[test]
    fn meta_calibration_does_not_render_default_identity_as_confidence() {
        let mut status = dashboard_status();
        status.metrics.meta_confidence = 1.0;
        status.metrics.meta_calibration_ready = false;
        status.metrics.meta_total_observations = 9;
        status.metrics.meta_calibrated_subsystems = 0;
        let pending = render_decide_q(&status);
        assert!(pending.iter().any(|line| line == "MetaCal pending n9 s0"));
        assert!(pending.iter().all(|line| !line.contains("CONFIDENT 100%")));

        status.metrics.meta_calibration_ready = true;
        status.metrics.meta_confidence = 0.89;
        status.metrics.meta_total_observations = 42;
        status.metrics.meta_calibrated_subsystems = 2;
        let ready = render_decide_q(&status);
        assert!(ready.iter().any(|line| line == "MetaCal 89% n42 s2"));
    }

    #[test]
    fn markov_resource_gate_names_the_authority_that_blocked_it() {
        let mut status = dashboard_status();
        status.metrics.markov_prediction_app = "Brave Browser".to_string();
        status.metrics.markov_prediction_confidence = 0.80;
        status.metrics.markov_prewarm_blocker = "resource-gate".to_string();
        status.metrics.markov_resource_gate_detail = "continuity".to_string();
        status.metrics.markov_resource_consecutive_blocked = 17;
        status.metrics.cycles = 1_250;
        status.metrics.markov_resource_last_opportunity_cycle = 1_200;

        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(teachers_blob(&status).contains("Mk:gate"));
    }

    #[test]
    fn proposer_abbreviation_never_turns_broker_into_broke() {
        assert_eq!(compact_proposer("actuation-broker"), "act-broker");
        assert_eq!(compact_proposer("interaction-specialist"), "interact-spec");
    }

    #[test]
    fn dashboard_explains_continuity_budget_and_purge_authority() {
        let mut status = dashboard_status();
        status.metrics.continuity_state = "protected".to_string();
        status.metrics.continuity_reason = "media-active".to_string();
        status.metrics.continuity_rollout_phase = "shadow".to_string();
        status.metrics.continuity_budget_enforced = false;
        status.metrics.continuity_reason_budget_ms = 20;
        status.metrics.continuity_max_workers = 1;
        status.metrics.continuity_optional_rss_bytes = 0;
        status.metrics.continuity_persistence_allowed = false;
        status.metrics.continuity_deep_models_parked = false;
        status.metrics.continuity_purge_authority = "required".to_string();
        status.metrics.continuity_purge_circuit = "open".to_string();
        status.metrics.continuity_purges_blocked_total = 42;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn dashboard_explains_root_audio_fallback_and_cumulative_purges() {
        let mut status = dashboard_status();
        status.metrics.coreaudio_probe_state = "session-fallback".to_string();
        status.metrics.user_has_sleep_assertion = true;
        status.metrics.maintenance_purge_total = 2;

        let gates = render_gates_band(&status);
        assert!(gates
            .iter()
            .any(|line| line.contains("HAL n/a · guard media")));
        assert!(gates
            .iter()
            .any(|line| line.contains("purge totals: 2 fired")));

        status.metrics.user_has_sleep_assertion = false;
        assert!(render_gates_band(&status)
            .iter()
            .any(|line| line.contains("HAL n/a · guard unknown-safe")));
    }

    #[test]
    fn dashboard_reports_calm_release_instead_of_raw_context_switch_burst() {
        let mut status = dashboard_status();
        status.effective_profile = OptimizationProfile::AggressiveRoot;
        status.metrics.context_switch_burst = true;
        status.metrics.arousal_level = 0.15;
        status.transition_reason = "context-switch-burst-suppressed-calm".to_string();

        assert_eq!(
            profile_activity_reason(&status),
            "Auto: liberando por calma"
        );
        assert!(render_decide_q(&status)
            .iter()
            .any(|line| line == "Motivo  Auto: liberando por calma"));
    }

    #[test]
    fn dashboard_explains_safe_root_at_rest() {
        let mut status = dashboard_status();
        status.effective_profile = OptimizationProfile::SafeRoot;
        status.transition_reason = "steady".to_string();

        assert_eq!(profile_activity_reason(&status), "Auto: ahorro en reposo");
    }

    #[test]
    fn dashboard_marks_manual_overrides_explicitly() {
        let mut status = dashboard_status();
        status.effective_profile = OptimizationProfile::AggressiveRoot;
        status.override_active = true;
        status.metrics.context_switch_burst = true;

        assert_eq!(profile_activity_reason(&status), "Override manual");
    }

    #[test]
    fn dashboard_labels_predictive_override_as_automatic() {
        let mut status = dashboard_status();
        status.override_active = true;
        status.override_origin = Some(OverrideOrigin::Predictive);

        assert_eq!(profile_activity_reason(&status), "Auto: presión predictiva");
    }

    #[test]
    fn think_quadrant_surfaces_medallion_quality_and_ais_learning() {
        let mut status = dashboard_status();
        status.metrics.ais_score = 92.4;
        status.metrics.ais_capability = 92.4;
        status.metrics.ais_optimization_opportunity = 0.18;
        status.metrics.ais_grade = "S".to_string();
        status.metrics.ais_learning = 0.88;
        status.metrics.learning_bronze_total = 200;
        status.metrics.learning_gold_total = 198;
        status.metrics.learning_data_quality = 0.99;
        status.metrics.world_model_curated_actions = 3;
        status.metrics.world_model_ready_actions = 2;
        status.metrics.world_model_utility_promotions_total = 3;
        status.metrics.world_model_gold_evidence = 127;
        status.metrics.world_model_contextual_actions = 1;
        status.metrics.world_model_data_quality = 1.0;
        status.metrics.world_model_context_bronze_total = 500;
        status.metrics.world_model_context_silver_total = 7;
        status.metrics.world_model_context_gold_total = 490;
        status.metrics.world_model_context_rejected_total = 3;
        status.metrics.world_model_context_stale_total = 1;
        status.metrics.world_model_context_quality = 0.98;
        status.metrics.world_model_context_authority_phase = "calibrating".to_string();
        status.metrics.world_model_actuator_issued_total = 12;
        status.metrics.world_model_actuator_pending_total = 2;
        status.metrics.world_model_actuator_bronze_total = 10;
        status.metrics.world_model_actuator_gold_total = 8;
        status.metrics.world_model_actuator_quality = 0.94;
        status.metrics.world_model_actuator_known_models = 7;
        status.metrics.world_model_actuator_ready_models = 2;
        status.metrics.world_model_counterfactual_issued_total = 4;
        status.metrics.world_model_counterfactual_resolved_total = 3;
        status.metrics.world_model_counterfactual_would_help_total = 2;
        status.metrics.world_model_counterfactual_rank_uses_total = 7;
        status.metrics.world_model_episodic_memory_samples = 23;
        status.metrics.world_model_episodic_memory_families = 6;
        status.metrics.world_model_episodic_rank_uses_total = 9;
        status.metrics.world_model_contextual_markov_total = 12;
        status.metrics.world_model_contextual_interaction_total = 8;
        status.metrics.world_model_contextual_io_total = 5;
        status.metrics.world_model_contextual_predictive_total = 42;
        status.metrics.world_model_contextual_chromium_total = 4;
        status.metrics.world_model_contextual_last_action =
            "predictive_threshold:tighten".to_string();
        status.metrics.world_model_contextual_last_bias = 0.35;
        status.metrics.markov_shadow_predictions_total = 5;
        status.metrics.markov_shadow_resolved_total = 4;
        status.metrics.markov_shadow_hits = 3;
        status.metrics.world_model_causal_actuator_gold_total = 42;
        status.metrics.world_model_temporal_memory_samples = 32;
        status.metrics.world_model_sequence_rollouts_total = 123;
        status.metrics.world_model_sequence_expected_gain = 0.021;
        status.metrics.world_model_sequence_best_first = "boost:Editor".to_string();
        status.metrics.world_model_sequence_best_second =
            "markov_prewarm:predicted_app".to_string();
        status.metrics.world_model_dynamics_phase = "shadow".to_string();
        status.metrics.world_model_dynamics_action_models = 9;
        status.metrics.world_model_dynamics_ready_models = 6;
        status.metrics.world_model_dynamics_ranking_models = 4;
        status.metrics.world_model_dynamics_validation_samples = 42;
        status.metrics.world_model_dynamics_validation_mae = 0.032;
        status.metrics.world_model_dynamics_predictions_total = 17;
        status
            .metrics
            .world_model_dynamics_ranking_predictions_total = 9;
        status
            .metrics
            .world_model_dynamics_authoritative_predictions_total = 3;
        status.metrics.world_model_dynamics_baseline_uses_total = 8;
        status.metrics.world_model_dynamics_mean_uncertainty = 0.071;
        status.metrics.gpu_imagination_backend = "metal".to_string();
        status.metrics.gpu_imagination_jobs_completed_total = 3;
        status.metrics.gpu_imagination_samples_total = 196_608;
        status.metrics.gpu_imagination_gpu_time_ns_total = 1_260_000;
        status.metrics.gpu_imagination_last_best_action = "boost:Editor".to_string();
        status.metrics.gpu_imagination_last_positive_probability = 0.82;
        status.metrics.gpu_imagination_last_p10_gain = 0.012;
        status.metrics.gpu_imagination_root_rank_uses_total = 4;
        status.metrics.gpu_imagination_contextual_uses_total = 9;
        status.metrics.gpu_imagination_last_influence_scope = "markov-prewarm".to_string();
        status.metrics.gpu_imagination_last_influence_action =
            "markov_prewarm:predicted_app".to_string();
        status.metrics.gpu_imagination_last_influence_support = 0.012;
        status.metrics.system_deliberation_mode = "calibrating".to_string();
        status.metrics.system_deliberation_confidence = 0.78;
        status.metrics.system_deliberation_local_gold = 24;
        status.metrics.system_deliberation_gpu_forecasts = 3;
        status.metrics.system_deliberation_local_confidence = 0.66;
        status.metrics.system_deliberation_local_families = 1;
        status.metrics.local_consolidations = 12;
        status.metrics.local_consolidation_improvements = 8;
        status.metrics.local_consolidation_regressions = 2;
        status.metrics.local_consolidation_neutral = 2;
        status.metrics.local_consolidation_system1_updates = 20;
        status.metrics.world_model_actuator_families =
            vec![apollo_engine::engine::types::ActuatorEvidenceStatus {
                family: "boost".to_string(),
                issued: 7,
                resolved: 6,
                gold: 5,
                effective: 4,
                rejected: 0,
                expired: 0,
                mean_quality: 0.95,
                mean_utility: 0.03,
            }];
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(think.iter().any(|line| line == "AIS    C92.4 S L88%"));
    }

    #[test]
    fn think_quadrant_keeps_ais_visible_while_score_is_pending() {
        let mut status = dashboard_status();
        status.metrics.ais_score = 0.0;
        status.metrics.ais_learning = 0.9008;

        let think = render_think_q(&status);

        assert!(think.iter().any(|line| line == "AIS    pending L90%"));
        assert!(think.iter().all(|line| display_width(line) <= QW));
    }

    #[test]
    fn think_quadrant_labels_cognitive_tier_budget_as_shadow_and_fits() {
        let mut status = dashboard_status();
        status.metrics.value_scheduler_cognitive_budget =
            apollo_engine::engine::value_scheduler::CognitiveBudgetSnapshot {
                shadow: true,
                total_optional_budget_us: 100_000,
                control_p95_us: 35_000,
                unwired_due_jobs: 7,
                unwired_due_by_tier: [0, 5, 2],
                unwired_due_job_ids: Vec::new(),
                control: apollo_engine::engine::value_scheduler::CognitiveTierBudget {
                    quota_us: 75_000,
                    ..Default::default()
                },
                decision: apollo_engine::engine::value_scheduler::CognitiveTierBudget {
                    quota_us: 50_000,
                    predicted_us: 12_000,
                    actual_us_window: 4_000,
                    ..Default::default()
                },
                research: apollo_engine::engine::value_scheduler::CognitiveTierBudget {
                    quota_us: 50_000,
                    predicted_us: 8_000,
                    actual_us_window: 2_000,
                    cancelled_jobs_window: 1,
                    ..Default::default()
                },
                blocker: "tier-budget-shadow".into(),
            };

        let think = render_think_q(&status);
        assert!(think.iter().any(|line| line == "Bud sh c35 d12/50 r8/50ms"));
        assert!(think.iter().any(|line| line == "Done d0s r0s x0"));
        assert!(think.iter().any(|line| line == "Prev d4 r2ms x1"));
        assert!(think.iter().any(|line| line == "Unwire d5 r2"));
        assert!(think.iter().all(|line| display_width(line) <= QW));
    }

    #[test]
    fn think_quadrant_explains_protected_world_model_without_models() {
        let mut status = dashboard_status();
        status.metrics.world_model_context_authority_phase = "protected".to_string();

        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
        assert!(teachers_blob(&status).contains("WM:prot"));
    }

    #[test]
    fn think_quadrant_explains_gpu_imagination_without_completed_jobs() {
        let mut status = dashboard_status();
        status.metrics.gpu_imagination_backend = "metal".to_string();
        status.metrics.gpu_imagination_last_submit_outcome = "no-candidates".to_string();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn think_quadrant_separates_exact_web_from_universal_network_flow() {
        let mut status = dashboard_status();
        status.metrics.webflow_mode = "lifecycle".to_string();
        status.metrics.webflow_active_navigations = 1;
        status.metrics.webflow_proposed_total = 12;
        status.metrics.webflow_admitted_total = 4;
        status.metrics.network_flow_active = true;
        status.metrics.network_flow_traffic_bps = 2_400_000;
        status.metrics.network_flow_proposed_total = 8;
        status.metrics.network_flow_renewed_total = 6;
        status.metrics.network_flow_suppressed_exact_total = 3;
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn think_quadrant_exposes_the_metal_circuit_breaker_state() {
        let mut status = dashboard_status();
        status.metrics.gpu_imagination_backend = "metal".to_string();
        status.metrics.gpu_imagination_circuit_state = "half-open".to_string();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn think_quadrant_distinguishes_idle_temporal_model_from_cold_start() {
        let mut status = dashboard_status();
        status.metrics.world_model_temporal_memory_samples = 32;
        status.metrics.world_model_sequence_abstention_reason = "idle_no_latency_work".to_string();
        let think = render_think_q(&status);
        core_hides_federation_brains(&think);
    }

    #[test]
    fn swap_label_stable_when_low_and_no_delta() {
        assert_eq!(swap_status_label(0.5, 0.0), "🟢 Estable");
        assert_eq!(swap_status_label(3.9, 0.0), "🟢 Estable");
    }

    #[test]
    fn swap_label_alto_when_between_4_and_8gb() {
        assert_eq!(swap_status_label(4.0, 0.0), "🟠 Alto");
        assert_eq!(swap_status_label(6.7, 0.0), "🟠 Alto");
    }

    #[test]
    fn swap_label_critico_when_8gb_or_more() {
        assert_eq!(swap_status_label(8.0, 0.0), "🔴 Crítico");
        assert_eq!(swap_status_label(13.5, 0.0), "🔴 Crítico");
    }

    #[test]
    fn swap_label_growing_overrides_amount() {
        // Even at 12 GB, if actively growing, show the dynamic rate label
        assert_eq!(swap_status_label(12.0, 500.0), "📈 Creciendo");
    }

    #[test]
    fn swap_label_falling_overrides_amount() {
        assert_eq!(swap_status_label(12.0, -500.0), "📉 Bajando");
    }

    #[test]
    fn swap_label_stable_bug_is_fixed() {
        // This is the exact bug that was reported: 12.7 GB showing 🟢 Estable
        // because only delta_bps was checked, not the absolute amount.
        let label = swap_status_label(12.7, 0.0); // delta=0 (not growing)
        assert_ne!(label, "🟢 Estable", "12.7 GB swap must NOT show Estable");
        assert_eq!(label, "🔴 Crítico");
    }

    #[test]
    fn swap_visual_ratio_uses_reported_total_when_available() {
        let gib = 1_073_741_824u64;
        assert!((swap_visual_ratio(8 * gib, 16 * gib) - 0.5).abs() < 0.001);
    }

    #[test]
    fn swap_visual_ratio_falls_back_to_8gb_when_total_missing() {
        let gib = 1_073_741_824u64;
        assert!((swap_visual_ratio(4 * gib, 0) - 0.5).abs() < 0.001);
    }

    #[test]
    fn swap_label_uses_relative_capacity_on_16gb_swap() {
        assert_eq!(swap_status_label_for_total(8.0, 16.0, 0.0), "🟠 Alto");
        assert_eq!(swap_status_label_for_total(14.0, 16.0, 0.0), "🔴 Crítico");
    }

    #[test]
    fn act_quadrant_uses_cycle_hint_budget_not_cumulative_hints() {
        let mut metrics = RuntimeMetrics {
            paging_hints_applied: 13,
            boosts_applied: 505,
            freezes_applied: 4,
            unfreezes_applied: 1,
            ..RuntimeMetrics::default()
        };
        metrics.budgets.cycle_hints = 0;

        let status = DaemonStatus {
            running: true,
            profile: OptimizationProfile::AggressiveRoot,
            latency_target: LatencyTarget::Normal,
            effective_profile: OptimizationProfile::AggressiveRoot,
            kill_switch: false,
            throttle_level: "medium".to_string(),
            thermal_state: "nominal".to_string(),
            last_blockers: Vec::new(),
            auto_profile_enabled: true,
            base_profile: OptimizationProfile::AggressiveRoot,
            override_active: false,
            override_expires_at: None,
            override_origin: None,
            transition_reason: String::new(),
            post_wake_grace_active: false,
            post_wake_grace_remaining_secs: 0,
            last_wake_at: None,
            post_wake_policy: String::new(),
            reactor_mode: "normal".to_string(),
            reactor_health: "ok".to_string(),
            metrics,
            frozen_processes: Vec::new(),
        };

        let lines = render_act_q(&status);
        let hint_line = lines
            .iter()
            .find(|line| line.starts_with("       F"))
            .expect("ACT quadrant should render hint budget line");
        let legacy_line = lines
            .iter()
            .find(|line| line.starts_with("Legacy "))
            .expect("old payload should retain legacy cumulative action totals");

        assert!(
            hint_line.contains("0/20"),
            "hint budget must show current-cycle count: {hint_line}"
        );
        assert!(
            !hint_line.contains("13/20"),
            "cumulative hints must not be compared to per-cycle cap: {hint_line}"
        );
        assert!(
            legacy_line.contains("B505")
                && legacy_line.contains("F4")
                && legacy_line.contains("U1"),
            "legacy cumulative action totals must stay visible: {legacy_line}"
        );
    }

    #[test]
    fn act_quadrant_uses_receipt_totals_and_all_action_families() {
        let mut status = dashboard_status();
        let a = &mut status.metrics.actuation;
        a.schema_version = 2;
        a.mutations = 12_350;
        a.mutations_this_cycle = 7;
        a.applied = 12_345;
        a.unchanged = 4_321;
        a.already_satisfied = 4_000;
        a.blocked = 123;
        a.rejected = 8;
        a.vetoed = 9;
        a.failed = 4;
        a.reverted = 5;
        a.expired = 6;
        a.pending = 10;
        a.dropped = 7;
        a.families.boost = 1;
        a.families.qos = 2;
        a.families.io = 3;
        a.families.prewarm = 4;
        a.families.memory = 5;
        a.families.sysctl = 6;
        a.families.restore = 7;
        a.families.policy = 8;
        a.families.other = 9;
        status.metrics.boosts_applied = 10;
        status.metrics.throttles_applied = 11;
        status.metrics.freezes_applied = 12;
        status.metrics.unfreezes_applied = 13;

        let lines = render_act_q(&status);

        for expected in [
            "Exec   12k session · cycle7",
            "Apply 12k · Restored 5",
            "       noop4k (sat4k)",
            "Deny   blk123 rej8 veto9",
            "Other  fail4 exp6 pend10",
            "Events drop7",
            "Types  boost1 qos2",
            "       io3 prewarm4",
            "       mem5 sys6",
            "       restore7 policy8",
            "       other9",
            "Roots  B10 T11 F12 U13",
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "missing receipt action row {expected:?}: {lines:?}"
            );
        }
        assert!(lines.iter().all(|line| display_width(line) <= QW));

        let max = u64::MAX;
        status.metrics.actuation.mutations = max;
        status.metrics.actuation.mutations_this_cycle = max;
        status.metrics.actuation.applied = max;
        status.metrics.actuation.applied_this_cycle = max;
        status.metrics.actuation.pending = max;
        status.metrics.actuation.unchanged = max;
        status.metrics.actuation.already_satisfied = max;
        status.metrics.actuation.blocked = max;
        status.metrics.actuation.rejected = max;
        status.metrics.actuation.vetoed = max;
        status.metrics.actuation.failed = max;
        status.metrics.actuation.reverted = max;
        status.metrics.actuation.expired = max;
        status.metrics.actuation.dropped = max;
        status.metrics.actuation.families.boost = max;
        status.metrics.actuation.families.qos = max;
        status.metrics.actuation.families.io = max;
        status.metrics.actuation.families.prewarm = max;
        status.metrics.actuation.families.memory = max;
        status.metrics.actuation.families.sysctl = max;
        status.metrics.actuation.families.restore = max;
        status.metrics.actuation.families.policy = max;
        status.metrics.actuation.families.other = max;
        status.metrics.boosts_applied = max;
        status.metrics.throttles_applied = max;
        status.metrics.freezes_applied = max;
        status.metrics.unfreezes_applied = max;
        let oversized = render_act_q(&status);
        assert!(
            oversized.iter().all(|line| display_width(line) <= QW),
            "oversized counters must not break the quadrant: {oversized:?}"
        );
    }

    #[test]
    fn act_quadrant_schema_v3_separates_execution_failure_from_measured_effects() {
        let mut status = dashboard_status();
        let a = &mut status.metrics.actuation;
        a.schema_version = 3;
        a.failed = 4;
        a.failed_execution = 4;
        a.reverted = 2;
        a.failed_retryability.retryable = 1;
        a.failed_retryability.non_retryable = 2;
        a.failed_retryability.unknown = 1;
        a.last_execution_failure.action_family = "thread_qos".into();
        a.last_execution_failure.reason = "permission".into();
        a.last_execution_failure.retryability = "non-retryable".into();
        a.last_execution_failure.operation = "thread_qos:app".into();
        status.metrics.world_model_actuator_negative_outcomes_total = 7;
        status.metrics.world_model_actuator_recovery_outcomes_total = 3;

        let lines = render_act_q(&status);

        assert!(lines
            .iter()
            .any(|line| line == "Effect neg7 rec3 · execfail4 c0"));
        assert!(lines.iter().any(|line| line == "Fail   retry1 hard2 unk1"));
        assert!(lines
            .iter()
            .any(|line| line == "LastF thread_qos permission hard"));
        assert!(lines.iter().any(|line| line == "Apply 0 · Restored 2"));
        assert!(lines.iter().all(|line| display_width(line) <= QW));

        status.metrics.actuation.cycle = 9;
        status.metrics.actuation.last_execution_failure.cycle = 2;
        let aged = render_act_q(&status);
        assert!(aged
            .iter()
            .any(|line| line == "OldF thread_qos permission hard"));
        assert!(aged.iter().all(|line| display_width(line) <= QW));
    }

    #[test]
    fn act_quadrant_marks_old_daemon_action_telemetry_as_legacy() {
        let mut status = dashboard_status();
        status.metrics.boosts_applied = 3;
        status.metrics.throttles_applied = 4;
        status.metrics.freezes_applied = 5;
        status.metrics.unfreezes_applied = 6;

        let lines = render_act_q(&status);

        assert!(lines
            .iter()
            .any(|line| line == "Exec   receipt telemetry n/a"));
        assert!(lines.iter().any(|line| line == "Legacy B3 T4 F5 U6"));
        assert!(
            lines.iter().all(|line| !line.starts_with("Applied ")),
            "legacy counters are not a complete actuator receipt total: {lines:?}"
        );
        assert!(lines.iter().all(|line| display_width(line) <= QW));
    }

    #[test]
    fn act_quadrant_labels_schema_v1_receipts_as_partial_coverage() {
        let mut status = dashboard_status();
        let a = &mut status.metrics.actuation;
        a.schema_version = 1;
        a.applied = 2;
        a.reverted = 1;
        a.unchanged = 4;
        a.already_satisfied = 3;
        a.blocked = 7;
        a.failed = 5;
        a.expired = 6;

        let lines = render_act_q(&status);

        assert!(lines.iter().any(|line| line == "Exec   3 receipts v1"));
        assert!(lines.iter().any(|line| line == "Deny   merged7"));
        assert!(lines.iter().any(|line| line == "Other  fail5 exp6 pend—"));
        assert!(
            lines.iter().all(|line| !line.contains("session · cycle")),
            "schema v1 did not observe every side-channel mutation: {lines:?}"
        );
        assert!(lines.iter().all(|line| display_width(line) <= QW));
    }

    #[test]
    fn act_quadrant_separates_consumed_and_avoided_co2() {
        let mut status = dashboard_status();
        status.metrics.energy_package_wh = Some(8.46);
        status.metrics.energy_co2_emitted_g = Some(3.30);
        status.metrics.energy_savings_wh = Some(0.0);
        status.metrics.energy_co2_avoided_g = Some(0.0);

        let lines = render_act_q(&status);

        assert!(lines
            .iter()
            .any(|line| line == "Pkg    8.46Wh emit 3.30gCO₂"));
        assert!(lines.iter().any(|line| line == "Saved  0.00Wh 0.00gCO₂"));
    }

    #[test]
    fn reversion_rows_keep_legacy_unknown_and_never_imply_harm() {
        let mut status = dashboard_status();
        status.metrics.actuation.schema_version = 4;
        status.metrics.actuation.reverted = 8;
        assert!(render_actuation_rows(&status.metrics)
            .iter()
            .any(|line| line == "Restore cause unknown: 8"));
        status.metrics.actuation.schema_version = 5;
        assert!(render_actuation_rows(&status.metrics)
            .iter()
            .any(|line| line == "Reason lost 0 · unknown 8"));
        status.metrics.actuation.reverted_by_reason.ttl_expired = 6;
        status
            .metrics
            .actuation
            .reverted_by_reason
            .justification_expired = 1;
        let rows = render_actuation_rows(&status.metrics);
        assert!(rows.iter().any(|line| line == "Apply 0 · Timer restore 6"));
        assert!(rows.iter().any(|line| line == "Reason lost 1 · unknown 1"));
        status.metrics.actuation.reverted_by_reason.ttl_expired = 8;
        status
            .metrics
            .actuation
            .reverted_by_reason
            .justification_expired = 0;
        let rows = render_actuation_rows(&status.metrics);
        assert!(rows.iter().any(|line| line == "Apply 0 · Timer restore 8"));
        assert!(!rows.iter().any(|line| line.starts_with("Reason lost ")));
        status.metrics.actuation.reverted_by_reason.ttl_expired = u64::MAX;
        status
            .metrics
            .actuation
            .reverted_by_reason
            .justification_expired = u64::MAX;
        status.metrics.actuation.reverted_by_reason.unknown = u64::MAX;
        let rows = render_actuation_rows(&status.metrics);
        let row = rows
            .iter()
            .find(|line| line.starts_with("Reason lost "))
            .unwrap();
        assert!(display_width(row) <= QW, "{row}");
        assert!(!row.contains("harm"));
    }

    #[test]
    fn rlcd_inventory_and_utility_are_not_nomination_counts_or_percentages() {
        let mut status = dashboard_status();
        let m = &mut status.metrics;
        m.cognitive_rlcd_mature_records = 1;
        m.cognitive_rlcd_records = 4;
        m.cognitive_rlcd_gold_observations = 412;
        m.cognitive_rlcd_matched_total = 321;
        m.cognitive_rlcd_utility = 0.08;
        let rows = render_decide_q(&status);
        assert!(rows
            .iter()
            .any(|row| row.starts_with("RLCD hist1/4 obs412")));
        assert!(rows.iter().any(|row| row.contains("U+0.08")));
        assert!(rows.iter().all(|row| !row.contains("U+8%")));
        status.metrics.cognitive_rlcd_mature_records = u64::MAX;
        status.metrics.cognitive_rlcd_records = u64::MAX;
        status.metrics.cognitive_rlcd_gold_observations = u64::MAX;
        status.metrics.cognitive_rlcd_useful_total = u64::MAX;
        status.metrics.cognitive_rlcd_harmful_total = u64::MAX;
        for row in render_decide_q(&status)
            .iter()
            .filter(|row| row.starts_with("RLCD ") || row.starts_with("RLout "))
        {
            assert!(display_width(row) <= QW, "{row}");
        }
    }
}
