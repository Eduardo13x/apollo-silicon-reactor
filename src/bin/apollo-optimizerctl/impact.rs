//! Read-only evidence display. No metric in this module grants actuation or
//! converts observational utility into user-experience or energy savings.

use apollo_engine::engine::lab_pair_proof::LabPairProofStatus;
use apollo_engine::engine::sequential_benefit::{
    BenefitEstimate, BenefitVerdict, SequentialBenefitStatus,
};
use apollo_engine::engine::types::RuntimeMetrics;
use std::collections::BTreeMap;

fn safe_label(source: &str, max_chars: usize) -> String {
    source
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// Keep a bounded dashboard width; the detailed report retains exact counts.
fn compact_count(value: u64) -> String {
    match value {
        0..=9_999 => value.to_string(),
        10_000..=999_999 => format!("{}k", value / 1_000),
        1_000_000..=999_999_999 => format!("{}M", value / 1_000_000),
        1_000_000_000..=999_999_999_999 => format!("{}G", value / 1_000_000_000),
        1_000_000_000_000..=9_999_999_999_999 => {
            format!("{}T", value / 1_000_000_000_000)
        }
        _ => ">=10T".into(),
    }
}

fn lab_proof_consistent(m: &RuntimeMetrics) -> bool {
    let p: &LabPairProofStatus = &m.lab_pair_provenance;
    p.schema_version == 1
        && p.daemon_epoch != 0
        && p.daemon_epoch == m.daemon_epoch
        && !p.randomization_verified
        && !p.lab_gold_unlocked
        && p.retained_arms <= 48
        && p.joined_decisions <= p.retained_arms
        && p.measured_arms <= p.joined_decisions
        && p.comparable_pairs_internal <= p.measured_arms / 2
        && p.negative_pairs_internal <= p.comparable_pairs_internal
        && p.censored_retained <= p.retained_arms
        && p.censored_total >= p.censored_retained
        && p.train_arms.checked_add(p.planned_holdout_arms) == Some(p.retained_arms)
        && p.baseline_records <= p.joined_decisions
        && p.baseline_comparable_pairs <= p.comparable_pairs_internal
        && p.prospective_arms_audited <= p.retained_arms
        && p.legacy_unrandomized_arms <= p.retained_arms
        && (p.prospective_arms_audited == 0 && p.legacy_unrandomized_arms == 0
            || p.prospective_arms_audited
                .checked_add(p.legacy_unrandomized_arms)
                == Some(p.retained_arms))
        && p.examples.len() <= 8
        && p.censor_reasons.len() <= 16
        && p.censor_reasons
            .values()
            .copied()
            .try_fold(0_u64, u64::checked_add)
            == Some(p.censored_retained)
        && !p.blocker.is_empty()
}

fn valid_estimate(status: &SequentialBenefitStatus, e: &BenefitEstimate) -> bool {
    compatible_utility_status(status)
        && status.blocker.is_empty()
        && e.samples > 0
        && e.samples <= 1_000_000
        && e.samples <= status.accepted_pairs
        && status.groups > 0
        && !e.key.action_key.is_empty()
        && e.key.stratum_hash != 0
        && e.key.horizon_cycles > 0
        && e.key.deadline_cycles >= e.key.horizon_cycles
        && e.mean.is_finite()
        && e.lower.is_finite()
        && e.upper.is_finite()
        && e.minimum_effect.is_finite()
        && (0.0..=2.0).contains(&e.minimum_effect)
        && (-2.0..=2.0).contains(&e.mean)
        && (-2.0..=2.0).contains(&e.lower)
        && (-2.0..=2.0).contains(&e.upper)
        && e.lower <= e.mean
        && e.mean <= e.upper
        && match e.verdict {
            BenefitVerdict::Insufficient => e.samples < 30,
            BenefitVerdict::Inconclusive => {
                e.samples >= 30 && e.lower <= e.minimum_effect && e.upper >= -e.minimum_effect
            }
            BenefitVerdict::BenefitSupported => {
                e.samples >= 30 && e.lower > e.minimum_effect && status.benefit_supported_groups > 0
            }
            BenefitVerdict::HarmSupported => {
                e.samples >= 30 && e.upper < -e.minimum_effect && status.harm_supported_groups > 0
            }
            BenefitVerdict::ProtocolInvalid => false,
        }
}

fn canary_issuer_consistent(m: &RuntimeMetrics) -> bool {
    let issuer = &m.pair_receipt_provenance;
    issuer.schema_version == 1
        && issuer.daemon_epoch != 0
        && issuer.daemon_epoch == m.daemon_epoch
        && issuer.measured_arms <= issuer.joined_decisions
        && issuer.joined_decisions <= issuer.retained_arms
        && issuer.certified_internal_pairs <= issuer.measured_arms / 2
        && issuer.censored_total >= issuer.censored_arms
        && !issuer.lab_gold_unlocked
        && issuer.decision_examples.len() <= 8
}

fn compatible_utility_status(status: &SequentialBenefitStatus) -> bool {
    status.schema_version == 1
        && status.metric == "paired-system-utility"
        && status.boot_epoch != 0
        && !status.user_benefit_verified
        && status.groups <= 64
        && status.benefit_supported_groups <= status.groups
        && status.harm_supported_groups <= status.groups
        && status
            .benefit_supported_groups
            .saturating_add(status.harm_supported_groups)
            <= status.groups
}

fn utility_short(status: &SequentialBenefitStatus) -> String {
    if status.schema_version == 0 {
        return "n/d".into();
    }
    if !compatible_utility_status(status) {
        return "inconsistente".into();
    }
    if !status.blocker.is_empty() {
        return "bloqueado".into();
    }
    let Some(e) = &status.latest else {
        return "pendiente".into();
    };
    if !valid_estimate(status, e) {
        return "inconsistente".into();
    }
    format!("n{} {}", e.samples, e.verdict.as_str())
}

fn utility_chip(status: &SequentialBenefitStatus) -> String {
    if status.schema_version == 0 {
        return "n/d".into();
    }
    if !compatible_utility_status(status) {
        return "incons".into();
    }
    if !status.blocker.is_empty() {
        return "bloq".into();
    }
    let Some(e) = &status.latest else {
        return "pend".into();
    };
    if !valid_estimate(status, e) {
        return "incons".into();
    }
    let verdict = match e.verdict {
        BenefitVerdict::Insufficient => "pocos",
        BenefitVerdict::Inconclusive => "inc",
        BenefitVerdict::BenefitSupported => "+U",
        BenefitVerdict::HarmSupported => "-U",
        BenefitVerdict::ProtocolInvalid => "incons",
    };
    format!("n{} {verdict}", compact_count(e.samples))
}

/// The learning panel and the impact report must agree on what evidence may be
/// displayed. Return only checked estimates; raw `latest` is untrusted RPC data.
pub(super) fn validated_utility_panel(
    status: &SequentialBenefitStatus,
) -> (String, String, String) {
    let default_interval = "Pair needs randomized, measured control/treatment".to_string();
    let default_scope = "Pair scope: utility only; no direct UX/energy proof".to_string();
    if status.schema_version == 0 {
        return (
            "Check utility unavailable".into(),
            default_interval,
            default_scope,
        );
    }
    if !compatible_utility_status(status) {
        return (
            "Check utility inconsistent".into(),
            default_interval,
            default_scope,
        );
    }
    if !status.blocker.is_empty() {
        return (
            format!("Check utility blocked: {}", safe_label(&status.blocker, 56)),
            default_interval,
            default_scope,
        );
    }
    let Some(estimate) = status.latest.as_ref() else {
        return (
            "Check utility pending n0".into(),
            default_interval,
            default_scope,
        );
    };
    if !valid_estimate(status, estimate) {
        return (
            "Check utility inconsistent".into(),
            default_interval,
            default_scope,
        );
    }
    (
        format!(
            "Check utility {} n{}",
            estimate.verdict.as_str(),
            compact_count(estimate.samples)
        ),
        format!(
            "Pair u{:+.3} CI[{:+.3},{:+.3}] · not UX proof",
            estimate.mean, estimate.lower, estimate.upper
        ),
        format!(
            "Pair {} h{} ctx{:016x} v{}",
            safe_label(&estimate.key.action_key, 48),
            estimate.key.horizon_cycles,
            estimate.key.stratum_hash,
            estimate.key.policy_version,
        ),
    )
}

fn utility_detail(name: &str, status: &SequentialBenefitStatus) -> Vec<String> {
    let mut rows = vec![format!("{name}: {}", utility_short(status))];
    if status.schema_version == 0 || !compatible_utility_status(status) {
        return rows;
    }
    rows.push(format!(
        "  Pares aceptados {} / rechazados {} / repetidos {}",
        status.accepted_pairs, status.rejected_pairs, status.replayed_pairs
    ));
    if !status.blocker.is_empty() {
        rows.push(format!("  Bloqueo: {}", safe_label(&status.blocker, 80)));
    } else if let Some(e) = status.latest.as_ref().filter(|e| valid_estimate(status, e)) {
        rows.push(format!(
            "  Delta utilidad {:+.3}; IC [{:+.3}, {:+.3}]",
            e.mean, e.lower, e.upper
        ));
        rows.push(format!(
            "  Cohorte {} / horizonte {} ciclos / politica {}",
            safe_label(&e.key.action_key, 48),
            e.key.horizon_cycles,
            e.key.policy_version
        ));
    }
    rows
}

fn effect_counters(metrics: &RuntimeMetrics) -> Option<(u64, u64, u64)> {
    let effects = &metrics.effect_verification;
    if !matches!(effects.schema_version, 1 | 2)
        || effects.cohort != "retained-ledger-observations"
        || effects.daemon_epoch == 0
        || effects.daemon_epoch != metrics.daemon_epoch
    {
        return None;
    }
    let mut positive = 0_u64;
    let mut negative = 0_u64;
    let mut blocked = 0_u64;
    let mut measured = 0_u64;
    let mut applied = 0_u64;
    let mut restored = 0_u64;
    let mut pending = 0_u64;
    let mut censored = 0_u64;
    let mut invalid = 0_u64;
    let mut excluded = 0_u64;
    let mut early = 0_u64;
    let mut early_positive = 0_u64;
    let mut early_negative = 0_u64;
    let mut early_neutral = 0_u64;
    let mut classified = BTreeMap::<String, u64>::new();
    for family in &effects.families {
        if family
            .positive
            .checked_add(family.negative)?
            .checked_add(family.neutral)?
            != family.measured
        {
            return None;
        }
        positive = positive.checked_add(family.positive)?;
        negative = negative.checked_add(family.negative)?;
        blocked = blocked.checked_add(family.blocked)?;
        measured = measured.checked_add(family.measured)?;
        applied = applied.checked_add(family.applied)?;
        restored = restored.checked_add(family.restored)?;
        pending = pending.checked_add(family.pending)?;
        censored = censored.checked_add(family.censored)?;
        invalid = invalid.checked_add(family.invalid)?;
        if effects.schema_version == 2 {
            let total = family
                .classifications
                .values()
                .try_fold(0_u64, |acc, val| acc.checked_add(*val))?;
            let counted = |prefix: &str| {
                family
                    .classifications
                    .iter()
                    .filter(|(key, _)| key.starts_with(prefix))
                    .try_fold(0_u64, |acc, (_, val)| acc.checked_add(*val))
            };
            if total != family.receipts
                || counted("invalid-")? != family.invalid
                || counted("excluded-")? != family.excluded
                || family.classifications.get("measured").copied().unwrap_or(0) != family.measured
                || family
                    .classifications
                    .get("excluded-short-possible-event")
                    .copied()
                    .unwrap_or(0)
                    != family.early_observed
                || family
                    .early_positive
                    .checked_add(family.early_negative)?
                    .checked_add(family.early_neutral)?
                    != family.early_observed
            {
                return None;
            }
            excluded = excluded.checked_add(family.excluded)?;
            early = early.checked_add(family.early_observed)?;
            early_positive = early_positive.checked_add(family.early_positive)?;
            early_negative = early_negative.checked_add(family.early_negative)?;
            early_neutral = early_neutral.checked_add(family.early_neutral)?;
            for (reason, n) in &family.classifications {
                let slot = classified.entry(reason.clone()).or_insert(0);
                *slot = slot.checked_add(*n)?;
            }
        }
    }
    (measured == effects.measured
        && applied == effects.applied
        && restored == effects.restored
        && pending == effects.pending
        && censored == effects.censored
        && invalid == effects.invalid
        && (effects.schema_version == 1
            || (excluded == effects.excluded
                && classified == effects.classifications
                && early == effects.early_observed
                && early_positive == effects.early_positive
                && early_negative == effects.early_negative
                && early_neutral == effects.early_neutral
                && effects.decision_examples.len() <= 24
                && effects.decision_examples.iter().all(|e| e.decision_id > 0)))
        && measured
            .checked_add(pending)?
            .checked_add(censored)?
            .checked_add(invalid)?
            .checked_add(excluded)?
            .checked_add(blocked)?
            <= effects.retained_decisions
        && applied.checked_add(restored)?.checked_add(blocked)? <= effects.retained_decisions)
        .then_some((positive, negative, blocked))
}

pub(super) fn validated_effects_panel(metrics: &RuntimeMetrics) -> String {
    let e = &metrics.effect_verification;
    if e.schema_version == 0 {
        "Effects unavailable".into()
    } else if effect_counters(metrics).is_none() {
        "Effects inconsistent / unverified".into()
    } else {
        format!(
            "Effects retained measured{} applied{} restore{} wait{}",
            compact_count(e.measured),
            compact_count(e.applied),
            compact_count(e.restored),
            compact_count(e.pending)
        )
    }
}

/// Short full-width band for the existing dashboard (CW=66).
pub(super) fn summary_lines(m: &RuntimeMetrics) -> Vec<String> {
    let mut lines = vec![
        "📈 IMPACTO / EVIDENCIA".into(),
        "UX A/B n/d | p95 usuario A/B n/d | energia neta A/B n/d".into(),
        "No evaluable: faltan sensor UX, energia+control A/B".into(),
        "Regresiones graves: no evaluadas (no equivale a cero)".into(),
        format!(
            "Utility A/B: canary {} | boost {}",
            utility_chip(&m.benefit_verification),
            utility_chip(&m.boost_trial.verification)
        ),
    ];
    let issuer = &m.pair_receipt_provenance;
    lines.push(if issuer.schema_version == 0 {
        "Emisor A/B: n/d (daemon legacy)".into()
    } else if !canary_issuer_consistent(m) {
        "Emisor A/B: evidencia inconsistente".into()
    } else {
        format!(
            "Emisor A/B: arms{} join{} pairs{} Gold Lab bloqueado",
            compact_count(issuer.retained_arms),
            compact_count(issuer.joined_decisions),
            compact_count(issuer.certified_internal_pairs)
        )
    });
    let lab = &m.lab_pair_provenance;
    lines.push(if lab.schema_version == 0 {
        "Lab PairId: n/d (schema legacy); Gold bloqueado".into()
    } else if !lab_proof_consistent(m) {
        "Lab PairId: evidencia inconsistente; Gold bloqueado".into()
    } else {
        format!(
            "Lab PairId: arm{} join{} par{} Gold BLOQUEADO",
            compact_count(lab.retained_arms),
            compact_count(lab.joined_decisions),
            compact_count(lab.comparable_pairs_internal)
        )
    });

    if let Some((positive, negative, blocked)) = effect_counters(m) {
        let effects = &m.effect_verification;
        lines.push(if effects.schema_version == 2 {
            format!(
                "Ledger: med{} +{} -{} inv{} exc{}",
                compact_count(effects.measured),
                compact_count(positive),
                compact_count(negative),
                compact_count(effects.invalid),
                compact_count(effects.excluded)
            )
        } else {
            format!(
                "Ledger v1: med{} +{} -{} inv{} exc n/d",
                compact_count(effects.measured),
                compact_count(positive),
                compact_count(negative),
                compact_count(effects.invalid)
            )
        });
        lines.push(format!(
            "Guard: blocked{} restored{} (acierto no evaluado)",
            compact_count(blocked),
            compact_count(effects.restored)
        ));
    } else if m.effect_verification.schema_version == 0 {
        lines.push("Ledger de efectos: no disponible (schema legacy)".into());
    } else {
        lines.push("Ledger de efectos: inconsistente / no compatible".into());
    }
    lines.push(format!(
        "No actuar: {} abstenciones Core (acierto no evaluado)",
        compact_count(m.cognitive_abstained_total)
    ));
    let cycle = m.p95_cycle_ms;
    lines.push(
        if cycle.is_finite() && (0.0..=3_600_000.0).contains(&cycle) && cycle > 0.0 {
            format!("Ciclo APOLLO p95 {cycle:.0}ms (costo interno, no UX)")
        } else {
            "Ciclo APOLLO p95: n/d (costo interno, no UX)".into()
        },
    );
    lines
}

/// Expanded, read-only report for `apollo-optimizerctl impact`.
pub(super) fn render_report(m: &RuntimeMetrics) -> String {
    let mut lines = vec![
        "APOLLO · IMPACTO Y EVIDENCIA".to_string(),
        "Datos observados del daemon; no constituyen por si solos prueba causal.".into(),
        String::new(),
        "Mejora UX vs control:         no evaluada".into(),
        "Latencia usuario p95 A/B:    no evaluada".into(),
        "Ahorro energetico neto A/B: no evaluado (incluye costo APOLLO)".into(),
        "Regresiones graves:         no evaluadas; nunca asumir cero".into(),
        "Fluidez percibida:         no evaluable; faltan medidas directas A/B".into(),
        "Energia neta:             requiere ventanas W·s de control, tratamiento y costo APOLLO"
            .into(),
        "Abstenciones correctas:    no evaluables sin oportunidad elegible + contrafactual".into(),
        "Regresiones graves:        requiere umbrales UX y observaciones comparables".into(),
        String::new(),
        "PARES EXPERIMENTALES · solo utilidad interna".into(),
        format!(
            "Lab: fase {} | pares Gold {} | pares protocolo {}",
            if m.microexperiment_phase.is_empty() {
                "n/d".into()
            } else {
                safe_label(&m.microexperiment_phase, 30)
            },
            m.microexperiment_pair_gold_total,
            m.microexperiment_protocol_pairs_validated
        ),
    ];
    lines.push("Gold del Lab por si solo no verifica correlacion emisor/DecisionId.".into());
    lines.push(format!(
        "Lab gate: {} | issuer/receipt {}",
        if m.microexperiment_blocker.is_empty() {
            "no declarado".into()
        } else {
            safe_label(&m.microexperiment_blocker, 72)
        },
        if m.microexperiment_endpoint_contract_ready {
            "ready"
        } else {
            "sin prueba exacta"
        },
    ));
    lines.extend(utility_detail(
        "MicroCanary utilidad",
        &m.benefit_verification,
    ));
    lines.push(format!(
        "Boost: {} | completados {} | censurados {}",
        if m.boost_trial.enabled { "on" } else { "off" },
        m.boost_trial.completed,
        m.boost_trial.censored
    ));
    if !m.boost_trial.state.is_empty() {
        lines.push(format!(
            "Boost A/B: ofertas elegibles {} | ensayos sorteados {} | estado {}",
            m.boost_trial.eligible,
            m.boost_trial.sampled,
            safe_label(&m.boost_trial.state, 40)
        ));
    }
    if m.boost_trial.censored > 0 && !m.boost_trial.last_censor.is_empty() {
        lines.push(format!(
            "Ultima censura Boost: {}",
            safe_label(&m.boost_trial.last_censor, 72)
        ));
    }
    if !m.boost_trial.blocker.is_empty() {
        lines.push(format!(
            "Boost gate: {}",
            safe_label(&m.boost_trial.blocker, 72)
        ));
    }
    lines.extend(utility_detail(
        "Boost utilidad",
        &m.boost_trial.verification,
    ));
    lines.push("Los pares de protocolo y los shadow NO son efecto validado.".into());
    let lab = &m.lab_pair_provenance;
    lines.push("LAB PairId -> emision -> recibo Ledger -> utilidad (sin actuar)".into());
    if lab.schema_version == 0 {
        lines.push("Lab issuer: no disponible en daemon/schema legacy.".into());
    } else if !lab_proof_consistent(m) {
        lines.push("Lab issuer: inconsistente; se descarta el credito experimental.".into());
    } else {
        lines.push(format!(
            "Lab issuer: brazos retenidos {} | DecisionId exactos {} | medidos completos {} | pares internos comparables {} (negativos {})",
            lab.retained_arms, lab.joined_decisions, lab.measured_arms,
            lab.comparable_pairs_internal, lab.negative_pairs_internal
        ));
        lines.push(format!(
            "Plan cohortes: train {} | holdout {} (prosp. {} / legados {}); sombra omitida {}",
            lab.train_arms,
            lab.planned_holdout_arms,
            lab.prospective_arms_audited,
            lab.legacy_unrandomized_arms,
            lab.shadow_directives_skipped
        ));
        lines.push(format!(
            "Baseline previo: {} ventanas; pares con baseline internamente comparable {} (SIN control causal)",
            lab.baseline_records, lab.baseline_comparable_pairs
        ));
        lines.push("Asignacion prospectiva simulada: NO demuestra sorteo/holdout ni actuacion en esta Mac.".into());
        lines.push(format!(
            "Censura retenida {} / acumulada {} | rechazos {} | replay {} | Gold BLOQUEADO",
            lab.censored_retained, lab.censored_total, lab.rejected_total, lab.replayed_total
        ));
        lines.push(format!("Gold Lab gate: {}", safe_label(&lab.blocker, 90)));
        for (reason, n) in &lab.censor_reasons {
            lines.push(format!("  Lab censura {}: {}", safe_label(reason, 48), n));
        }
        for ex in &lab.examples {
            lines.push(format!(
                "  PairId {} {} {} corr {} DecisionId {} epoch {}",
                safe_label(&ex.pair_id, 32),
                safe_label(&ex.arm, 12),
                safe_label(&ex.partition, 20),
                ex.correlation,
                ex.decision_id.map_or("n/d".into(), |id| id.to_string()),
                ex.daemon_epoch
            ));
            lines.push(format!(
                "    {} ctx{:016x} emision {} h{} washout{} TTL {} cierre {} utilidad {}",
                safe_label(&ex.action_key, 48),
                ex.stratum_hash,
                ex.issued_cycle,
                ex.horizon_cycles,
                ex.washout_cycles,
                ex.expires_cycle,
                ex.measured_cycle.map_or("n/d".into(), |v| v.to_string()),
                ex.utility_micros.map_or("n/d".into(), |v| v.to_string())
            ));
            lines.push(format!(
                "    Disposicion {} motivo {} censura {}",
                safe_label(&ex.disposition, 16),
                if ex.recorded_reason.is_empty() {
                    "no registrado".into()
                } else {
                    safe_label(&ex.recorded_reason, 80)
                },
                if ex.censor.is_empty() {
                    "ninguna".into()
                } else {
                    safe_label(&ex.censor, 48)
                }
            ));
        }
        lines.push(
            "Comparabilidad de utilidad NO acredita aleatorizacion, UX, energia, ni causalidad."
                .into(),
        );
    }
    let issuer = &m.pair_receipt_provenance;
    if issuer.schema_version == 0 {
        lines.push("Emisor MicroCanary: no disponible en daemon/schema legacy.".into());
    } else if !canary_issuer_consistent(m) {
        lines.push("Emisor MicroCanary: evidencia inconsistente; sin credito experimental.".into());
    } else {
        lines.push(format!(
            "Emisor MicroCanary: brazos retenidos {} | DecisionId vinculados {} | medidos {} | pares utilidad completa {} | censurados retenidos {} (acum. {})",
            issuer.retained_arms, issuer.joined_decisions, issuer.measured_arms,
            issuer.certified_internal_pairs, issuer.censored_arms, issuer.censored_total
        ));
        lines.push(format!(
            "Rechazos {} | repetidos {} | Gold Lab BLOQUEADO: {}",
            issuer.rejected_total,
            issuer.replayed_total,
            safe_label(&issuer.blocker, 60)
        ));
        for (reason, count) in &issuer.censor_reasons {
            lines.push(format!("  Censura {}: {}", safe_label(reason, 42), count));
        }
        if let Some(estimate) = &issuer.latest_internal_estimate {
            if estimate.samples >= 30
                && estimate.samples <= issuer.certified_internal_pairs
                && estimate.mean.is_finite()
                && estimate.lower.is_finite()
                && estimate.upper.is_finite()
                && estimate.lower <= estimate.mean
                && estimate.mean <= estimate.upper
                && (-2.0..=2.0).contains(&estimate.mean)
                && (-2.0..=2.0).contains(&estimate.lower)
                && (-2.0..=2.0).contains(&estimate.upper)
            {
                lines.push(format!(
                    "Comparacion SOLO utilidad interna: n{} delta {:+.3} IC[{:+.3},{:+.3}] (no UX)",
                    estimate.samples, estimate.mean, estimate.lower, estimate.upper
                ));
            }
        }
        for row in &issuer.decision_examples {
            lines.push(format!(
                "  Par MicroCanary {} brazo {} cor{} DecisionId {} epoch {}",
                safe_label(&row.experiment_id, 32),
                safe_label(&row.arm, 12),
                row.correlation_id,
                row.decision_id.map_or("n/d".into(), |id| id.to_string()),
                row.epoch
            ));
            lines.push(format!(
                "    {} ctx{:016x} politica {} estado {} fuente {}",
                safe_label(&row.action_key, 52),
                row.stratum_hash,
                row.policy_version,
                safe_label(&row.disposition, 18),
                if row.receipt_source.is_empty() {
                    "no registrada".into()
                } else {
                    safe_label(&row.receipt_source, 40)
                }
            ));
            lines.push(format!(
                "    Motivo registrado: {} | alternativas: no registradas",
                if row.recorded_reason.is_empty() {
                    "no registrado".into()
                } else {
                    safe_label(&row.recorded_reason, 96)
                }
            ));
            lines.push(format!(
                "    Experimento [{}..{}] emision {} recibo {} cierre {} h{} utilidad {} censura {}",
                row.opened_cycle, row.expires_cycle,
                row.issued_cycle,
                row.receipt_cycle.map_or("n/d".into(), |n| n.to_string()),
                row.closed_cycle.map_or("n/d".into(), |n| n.to_string()),
                row.horizon_cycles,
                row.utility_micros.map_or("n/d".into(), |n| n.to_string()),
                if row.censor_reason.is_empty() { "ninguna" } else { &row.censor_reason }
            ));
        }
        lines.push("Pares de utilidad interna no prueban ahorro energetico ni UX causales.".into());
    }
    lines.push(if m.microexperiment_shadow_baseline_records_retained > 0 {
        format!(
            "Baseline natural persistido (descriptivo): {} registros acotados; sin control/holdout comparable",
            m.microexperiment_shadow_baseline_records_retained
        )
    } else {
        "Baseline natural: no evaluable en este corte; falta registro previo comparable".into()
    });
    lines.push(String::new());
    lines.push("DECISIONES · observaciones del ledger retenido".into());
    if let Some((positive, negative, blocked)) = effect_counters(m) {
        let e = &m.effect_verification;
        lines.push(format!(
            "Cohorte: {} | ciclo {} | epoch {}",
            safe_label(&e.cohort, 80),
            e.collected_cycle,
            e.daemon_epoch
        ));
        lines.push(format!(
            "Retenidas {} | aplicadas {} | revertidas {} | bloqueadas {}",
            e.retained_decisions, e.applied, e.restored, blocked
        ));
        lines.push(if e.schema_version == 2 {
            format!(
                "Medidas {} (+{} / -{}) | pendientes {} | censuradas {} | invalidas {} | excluidas {}",
                e.measured, positive, negative, e.pending, e.censored, e.invalid, e.excluded
            )
        } else {
            format!(
                "Medidas {} (+{} / -{}) | pendientes {} | censuradas {} | invalidas {} | exclusiones n/d (v1)",
                e.measured, positive, negative, e.pending, e.censored, e.invalid
            )
        });
        if e.schema_version == 2 {
            lines.push(format!(
                "Ventanas cortas observadas {} (+{} / -{} / neutros {}); causa no confirmada, sin A/B completo",
                e.early_observed, e.early_positive, e.early_negative, e.early_neutral
            ));
        }
        lines.push("+/- son utilidad observada, no eficacia causal ni gravedad.".into());
        lines.push("Familias con evidencia (ventana retenida; maximo 6):".into());
        for family in e
            .families
            .iter()
            .filter(|f| {
                f.measured > 0 || f.blocked > 0 || f.invalid > 0 || f.excluded > 0 || f.pending > 0
            })
            .take(6)
        {
            lines.push(format!(
                "  {}: med{} +{} -{} bloq{} inval{} pend{}",
                safe_label(&family.family, 24),
                family.measured,
                family.positive,
                family.negative,
                family.blocked,
                family.invalid,
                family.pending
            ));
        }
        if e.schema_version == 1 {
            lines.push(
                "Causas de los invalidos: no disponibles en schema v1; no inferibles del total."
                    .into(),
            );
        } else {
            lines.push("CLASIFICACION · exclusiva, por DecisionId, cohorte retenida".into());
            for (reason, n) in e
                .classifications
                .iter()
                .filter(|(key, _)| key.starts_with("invalid-") || key.starts_with("excluded-"))
            {
                lines.push(format!("  {}: {}", safe_label(reason, 56), n));
            }
            lines
                .push("Las ventanas excluidas NO cuentan como efecto a horizonte completo.".into());
            lines.push(
                "DECISIONID · muestra acotada; omisiones no implican ausencia de eventos".into(),
            );
            for row in &e.decision_examples {
                lines.push(format!(
                    "  D{} {} [{}] {}",
                    row.decision_id,
                    safe_label(&row.action, 56),
                    safe_label(&row.disposition, 24),
                    safe_label(&row.classification, 40)
                ));
                lines.push(format!(
                    "    Ciclo propuesta {} recibo {} | motivo {}",
                    row.proposed_cycle,
                    row.receipt_cycle,
                    if row.recorded_reason.is_empty() {
                        "no registrado".into()
                    } else {
                        safe_label(&row.recorded_reason, 96)
                    }
                ));
                lines.push(format!(
                    "    Fuente {} | alternativa {} | prediccion {}",
                    if row.source.is_empty() {
                        "no registrada".into()
                    } else {
                        safe_label(&row.source, 40)
                    },
                    if row.recorded_alternatives.is_empty() {
                        "no registrada".into()
                    } else {
                        row.recorded_alternatives.join("; ")
                    },
                    row.prediction.as_deref().unwrap_or("no registrada")
                ));
                if let Some(window) = row.window {
                    lines.push(format!(
                        "    Ventana {}..{} / horizonte {} | epochs {}/{} | carga {}→{}",
                        window.opened_cycle,
                        window.closed_cycle,
                        window.horizon_cycles,
                        row.source_epoch_open,
                        row.source_epoch_close,
                        if row.workload_open.is_empty() {
                            "n/d"
                        } else {
                            &row.workload_open
                        },
                        if row.workload_close.is_empty() {
                            "n/d"
                        } else {
                            &row.workload_close
                        },
                    ));
                }
                lines.push(format!(
                    "    Delta observado {} | calidad {} | atribucion {} | competidoras {}",
                    row.observed_utility
                        .map_or("no medido".into(), |v| format!("{v:+.3}")),
                    row.measurement_quality
                        .map_or("n/d".into(), |v| format!("{v:.2}")),
                    row.attribution_confidence
                        .map_or("no identificada".into(), |v| format!(
                            "modelo {v:.2} (no causal)"
                        )),
                    row.competing_actions
                        .map_or_else(|| "n/d".to_string(), |n| n.to_string()),
                ));
                if row.disposition == "reverted" {
                    lines.push(format!(
                        "    Reversion registrada: {}",
                        safe_label(&row.reversion_reason, 32)
                    ));
                }
            }
        }
    } else if m.effect_verification.schema_version == 0 {
        lines.push("Sin ledger de efectos compatible (schema legacy).".into());
    } else {
        lines.push("Ledger de efectos inconsistente / no compatible.".into());
    }
    lines.push(format!(
        "Core se abstuvo {} veces; no demuestra evitacion de dano.",
        m.cognitive_abstained_total
    ));
    lines.push(
        "Autonomia confiable / dano evitado: No evaluado (falta control contrafactual).".into(),
    );
    lines.push("Beneficio acumulado: No evaluado; deltas de utilidad no son aditivos.".into());
    lines.push(
        "Baseline UX/energia, holdout y p95 por clase de carga: Evidencia insuficiente.".into(),
    );
    lines.push(String::new());
    let cycle = m.p95_cycle_ms;
    lines.push(
        if cycle.is_finite() && (0.0..=3_600_000.0).contains(&cycle) && cycle > 0.0 {
            format!("Costo interno APOLLO: ciclo p95 {cycle:.1} ms")
        } else {
            "Costo interno APOLLO: ciclo p95 no disponible".into()
        },
    );
    lines.push(match m.energy_package_watts {
        Some(watts) if watts.is_finite() && (0.0..=100_000.0).contains(&watts) => {
            format!("Potencia instantanea del host {watts:.2} W; sin delta A/B neto")
        }
        _ => "Potencia instantanea del host no disponible".into(),
    });
    lines.push("Faltan pares control/tratamiento de UX y energia con costo APOLLO.".into());
    lines.join("\n") + "\n"
}

/// Targeted view over bounded, read-only RPC examples. Absence from the
/// retained excerpt is NOT evidence a DecisionId never existed.
pub(super) fn render_decision(m: &RuntimeMetrics, id: u64) -> String {
    let mut lines = vec![
        format!("APOLLO · AUDITORIA DECISIONID {id}"),
        "Consulta de muestras retenidas; NO es una busqueda exhaustiva del Ledger.".into(),
        "Efecto causal UX/energia y contrafactual: no evaluados.".into(),
    ];
    let mut found = false;
    let effects = &m.effect_verification;
    if matches!(effects.schema_version, 1 | 2)
        && effects.daemon_epoch != 0
        && effects.daemon_epoch == m.daemon_epoch
    {
        for row in effects
            .decision_examples
            .iter()
            .filter(|row| row.decision_id == id)
            .take(1)
        {
            found = true;
            lines.push(format!(
                "Ledger D{} {} [{}] clasificacion {}",
                id,
                safe_label(&row.action, 55),
                safe_label(&row.disposition, 20),
                safe_label(&row.classification, 48)
            ));
            lines.push(format!(
                "  propuesta {} recibo {} fuente-epoch {}..{}",
                row.proposed_cycle,
                row.receipt_cycle,
                row.source_epoch_open,
                row.source_epoch_close
            ));
            lines.push(format!(
                "  motivo {}; alternativa registrada {}",
                safe_label(&row.recorded_reason, 92),
                if row.recorded_alternatives.is_empty() {
                    "no".into()
                } else {
                    row.recorded_alternatives
                        .iter()
                        .take(3)
                        .map(|s| safe_label(s, 48))
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            ));
        }
    }
    if lab_proof_consistent(m) {
        for ex in m
            .lab_pair_provenance
            .examples
            .iter()
            .filter(|ex| ex.decision_id == Some(id))
            .take(1)
        {
            found = true;
            lines.push(format!(
                "Lab PairId {} brazo {} cohorte {} corr {}",
                safe_label(&ex.pair_id, 32),
                safe_label(&ex.arm, 12),
                safe_label(&ex.partition, 20),
                ex.correlation
            ));
            lines.push(format!(
                "  epoch {} emision {} h{} washout{} vence {} observacion {} utilidad {}",
                ex.daemon_epoch,
                ex.issued_cycle,
                ex.horizon_cycles,
                ex.washout_cycles,
                ex.expires_cycle,
                ex.measured_cycle.map_or("n/d".into(), |v| v.to_string()),
                ex.utility_micros.map_or("n/d".into(), |v| v.to_string())
            ));
            lines.push(format!(
                "  {} estado {} motivo {} censura {}",
                safe_label(&ex.action_key, 48),
                safe_label(&ex.disposition, 16),
                safe_label(&ex.recorded_reason, 60),
                if ex.censor.is_empty() {
                    "ninguna".into()
                } else {
                    safe_label(&ex.censor, 48)
                }
            ));
            lines.push(format!(
                "  Baseline previo: carga {} fuente-epoch {} calidad {} proxy-fluidez {} potencia instante {}",
                if ex.baseline_workload.is_empty() { "no disponible".into() }
                    else { safe_label(&ex.baseline_workload, 48) },
                ex.baseline_source_epoch,
                ex.baseline_quality_milli.map_or("n/d".into(), |v| format!("{v}/1000")),
                if ex.baseline_perceptual_proxy { "sensor presente" } else { "no evaluable" },
                ex.baseline_power_watts.map_or("n/d".into(), |v| format!("{v:.2}W"))
            ));
            lines.push(format!(
                "  Asignacion: {} (integridad reproducible, NO Gold causal) · n comparables del Lab {}",
                if ex.prospective_assignment { "prospectiva simulada" } else { "legacy/no verificada" },
                m.lab_pair_provenance.comparable_pairs_internal
            ));
            lines
                .push("  Gold causal: BLOQUEADO; sin intervencion aleatorizada real ni medicion UX/energia A/B.".into());
        }
    }
    let canary = &m.pair_receipt_provenance;
    if canary.schema_version == 1
        && canary.daemon_epoch == m.daemon_epoch
        && !canary.lab_gold_unlocked
    {
        for ex in canary
            .decision_examples
            .iter()
            .filter(|ex| ex.decision_id == Some(id))
            .take(1)
        {
            found = true;
            lines.push(format!(
                "MicroCanary experimento {} brazo {} corr {}",
                safe_label(&ex.experiment_id, 32),
                safe_label(&ex.arm, 12),
                ex.correlation_id
            ));
            lines.push(format!(
                "  emision {} horizonte {} vence {} observacion {} utilidad {}",
                ex.issued_cycle,
                ex.horizon_cycles,
                ex.expires_cycle,
                ex.closed_cycle.map_or("n/d".into(), |v| v.to_string()),
                ex.utility_micros.map_or("n/d".into(), |v| v.to_string())
            ));
            lines.push("  MicroCanary NO equivale a Gold del Lab.".into());
        }
    }
    if !found {
        lines
            .push("Sin ejemplo retenido para ese DecisionId; existencia no evaluable aqui.".into());
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_engine::engine::effect_verification::{
        DecisionEffectExcerpt, FamilyEffectVerification,
    };
    use apollo_engine::engine::sequential_benefit::{BenefitEstimate, BenefitKey};

    #[test]
    fn dashboard_and_impact_share_fail_closed_utility_and_effect_checks() {
        let mut m = RuntimeMetrics::default();
        accepted_status(&mut m.benefit_verification, 40);
        m.benefit_verification.benefit_supported_groups = 1;
        m.benefit_verification.latest =
            Some(estimate(BenefitVerdict::BenefitSupported, 40, 0.10, 0.25));
        assert!(validated_utility_panel(&m.benefit_verification)
            .0
            .contains("benefit-supported"));
        m.benefit_verification.boot_epoch = 0;
        let panel = validated_utility_panel(&m.benefit_verification);
        assert_eq!(panel.0, "Check utility inconsistent");
        assert!(!panel.1.contains("CI["));
        assert!(!panel.2.contains("markov"));
        assert_eq!(utility_short(&m.benefit_verification), "inconsistente");

        m.daemon_epoch = 8;
        m.effect_verification.schema_version = 2;
        m.effect_verification.daemon_epoch = 7;
        m.effect_verification.cohort = "retained-ledger-observations".into();
        m.effect_verification.measured = 42;
        assert!(validated_effects_panel(&m).contains("inconsistent"));
        assert!(summary_lines(&m)
            .iter()
            .any(|l| l.contains("inconsistente")));
    }

    fn estimate(verdict: BenefitVerdict, n: u64, lower: f64, upper: f64) -> BenefitEstimate {
        BenefitEstimate {
            key: BenefitKey {
                action_key: "markov-prewarm".into(),
                stratum_hash: 42,
                policy_version: 1,
                horizon_cycles: 10,
                deadline_cycles: 20,
            },
            samples: n,
            mean: (lower + upper) / 2.0,
            lower,
            upper,
            minimum_effect: 0.02,
            verdict,
        }
    }

    fn accepted_status(status: &mut SequentialBenefitStatus, n: u64) {
        status.schema_version = 1;
        status.metric = "paired-system-utility".into();
        status.boot_epoch = 42;
        status.accepted_pairs = n;
        status.groups = 1;
    }

    #[test]
    fn legacy_does_not_turn_missing_data_into_success() {
        let m = RuntimeMetrics::default();
        let report = render_report(&m);
        assert!(report.contains("Mejora UX vs control:         no evaluada"));
        assert!(report.contains("Regresiones graves:         no evaluadas"));
        assert!(report.contains("MicroCanary utilidad: n/d"));
        assert!(report.contains("Boost utilidad: n/d"));
        assert!(report.contains("schema legacy"));
        assert!(report.contains("Baseline natural: no evaluable en este corte"));
        assert!(!report.contains("-18%"));
        assert!(!report.contains("94%"));
        assert!(summary_lines(&m)
            .iter()
            .all(|line| line.chars().count() <= 66));
    }

    #[test]
    fn supported_internal_utility_is_never_promoted_to_user_benefit() {
        let mut m = RuntimeMetrics::default();
        accepted_status(&mut m.benefit_verification, 35);
        m.benefit_verification.benefit_supported_groups = 1;
        m.benefit_verification.latest =
            Some(estimate(BenefitVerdict::BenefitSupported, 35, 0.05, 0.30));
        accepted_status(&mut m.boost_trial.verification, 40);
        m.boost_trial.verification.harm_supported_groups = 1;
        m.boost_trial.verification.latest =
            Some(estimate(BenefitVerdict::HarmSupported, 40, -0.31, -0.10));
        let report = render_report(&m);
        assert!(report.contains("MicroCanary utilidad: n35 benefit-supported"));
        assert!(report.contains("Boost utilidad: n40 harm-supported"));
        assert!(report.contains("IC [+0.050, +0.300]"));
        assert!(report.contains("Mejora UX vs control:         no evaluada"));
        assert!(report.contains("Ahorro energetico neto A/B: no evaluado"));
    }

    #[test]
    fn blockers_inconsistent_and_nonfinite_estimates_fail_closed() {
        let mut m = RuntimeMetrics::default();
        let check = &mut m.benefit_verification;
        accepted_status(check, 40);
        check.latest = Some(estimate(BenefitVerdict::BenefitSupported, 40, 0.1, 0.2));
        check.blocker = "censored-experiment\x1b[31m\n".into();
        assert_eq!(utility_short(check), "bloqueado");
        assert!(!render_report(&m).contains("\x1b"));
        m.benefit_verification.blocker.clear();
        m.benefit_verification.latest.as_mut().unwrap().lower = f64::NAN;
        assert_eq!(utility_short(&m.benefit_verification), "inconsistente");
        m.benefit_verification.latest =
            Some(estimate(BenefitVerdict::BenefitSupported, 2, 0.1, 0.3));
        assert_eq!(utility_short(&m.benefit_verification), "inconsistente");
    }

    #[test]
    fn wrong_epoch_metric_schema_or_inconclusive_verdict_fail_closed() {
        let mut status = SequentialBenefitStatus::default();
        accepted_status(&mut status, 40);
        status.benefit_supported_groups = 1;
        status.latest = Some(estimate(BenefitVerdict::BenefitSupported, 40, 0.10, 0.25));
        assert!(utility_short(&status).contains("benefit-supported"));

        status.metric = "screen-latency".into();
        assert_eq!(utility_short(&status), "inconsistente");
        status.metric = "paired-system-utility".into();
        status.boot_epoch = 0;
        assert_eq!(utility_short(&status), "inconsistente");
        status.boot_epoch = 42;
        status.schema_version = 2;
        assert_eq!(utility_chip(&status), "incons");
        status.schema_version = 1;
        status.user_benefit_verified = true;
        assert_eq!(utility_short(&status), "inconsistente");
        status.user_benefit_verified = false;

        status.latest.as_mut().unwrap().verdict = BenefitVerdict::Inconclusive;
        assert_eq!(utility_short(&status), "inconsistente");
        status.latest.as_mut().unwrap().verdict = BenefitVerdict::BenefitSupported;
        status.latest.as_mut().unwrap().key.horizon_cycles = 0;
        assert_eq!(utility_short(&status), "inconsistente");
        status.latest.as_mut().unwrap().key.horizon_cycles = 10;
        status.benefit_supported_groups = 0;
        assert_eq!(utility_short(&status), "inconsistente");
    }

    #[test]
    fn observational_counts_do_not_claim_zero_severe_regressions() {
        let mut m = RuntimeMetrics {
            microexperiment_phase: "shadow".into(),
            microexperiment_protocol_pairs_validated: 1200,
            microexperiment_pair_gold_total: 0,
            cognitive_abstained_total: 70,
            p95_cycle_ms: 46.0,
            energy_package_watts: Some(9.2),
            daemon_epoch: 42,
            ..Default::default()
        };
        m.effect_verification.schema_version = 1;
        m.effect_verification.cohort = "retained-ledger-observations".into();
        m.effect_verification.daemon_epoch = 42;
        m.effect_verification.retained_decisions = 9;
        m.effect_verification.applied = 5;
        m.effect_verification.measured = 3;
        m.effect_verification.restored = 1;
        m.effect_verification.families = vec![FamilyEffectVerification {
            family: "boost".into(),
            applied: 5,
            restored: 1,
            measured: 3,
            positive: 2,
            negative: 1,
            blocked: 2,
            ..Default::default()
        }];
        let report = render_report(&m);
        assert!(report.contains("fase shadow | pares Gold 0 | pares protocolo 1200"));
        assert!(report.contains("Medidas 3 (+2 / -1)"));
        assert!(report.contains("exclusiones n/d (v1)"));
        assert!(summary_lines(&m)
            .iter()
            .any(|line| line.contains("exc n/d")));
        assert!(report.contains("bloqueadas 2"));
        assert!(report.contains("boost: med3 +2 -1 bloq2 inval0 pend0"));
        assert!(report.contains("Core se abstuvo 70 veces; no demuestra"));
        assert!(report.contains("ciclo p95 46.0 ms"));
        assert!(report.contains("9.20 W; sin delta A/B neto"));
        assert!(report.contains("Regresiones graves:         no evaluadas"));
        assert!(summary_lines(&m)
            .iter()
            .all(|line| line.chars().count() <= 66));
    }

    #[test]
    fn huge_or_corrupt_metrics_cannot_overflow_dashboard_or_fake_power() {
        let mut m = RuntimeMetrics::default();
        accepted_status(&mut m.benefit_verification, u64::MAX);
        m.benefit_verification.latest = Some(estimate(
            BenefitVerdict::BenefitSupported,
            u64::MAX,
            0.04,
            0.3,
        ));
        m.boost_trial.verification = m.benefit_verification.clone();
        m.effect_verification.schema_version = 1;
        m.effect_verification.measured = u64::MAX;
        m.effect_verification.restored = u64::MAX;
        m.effect_verification.families = vec![FamilyEffectVerification {
            positive: u64::MAX,
            negative: u64::MAX,
            blocked: u64::MAX,
            ..Default::default()
        }];
        m.cognitive_abstained_total = u64::MAX;
        m.p95_cycle_ms = f64::MAX;
        m.energy_package_watts = Some(f64::MAX);
        let lines = summary_lines(&m);
        assert!(
            lines.iter().all(|line| line.chars().count() <= 66),
            "{lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("canary incons")));
        assert_eq!(compact_count(u64::MAX), ">=10T");
        assert!(lines.iter().any(|line| line.contains("p95: n/d")));
        assert!(render_report(&m).contains("Potencia instantanea del host no disponible"));
    }

    #[test]
    fn corrupt_family_totals_are_not_presented_as_measured_successes() {
        let mut m = RuntimeMetrics::default();
        m.effect_verification.schema_version = 1;
        m.daemon_epoch = 7;
        m.effect_verification.cohort = "retained-ledger-observations".into();
        m.effect_verification.daemon_epoch = 7;
        m.effect_verification.measured = 1;
        m.effect_verification
            .families
            .push(FamilyEffectVerification {
                family: "boost\x1b[31m".into(),
                measured: 1,
                positive: 2,
                ..Default::default()
            });
        assert!(render_report(&m).contains("Ledger de efectos inconsistente"));
        assert!(summary_lines(&m)
            .iter()
            .any(|line| line.contains("inconsistente")));
        m.effect_verification.families[0].positive = 1;
        m.effect_verification.retained_decisions = 1;
        assert!(!render_report(&m).contains("\x1b"));
        assert!(render_report(&m).contains("boost[31m: med1"));
        m.daemon_epoch = 8;
        assert!(render_report(&m).contains("Ledger de efectos inconsistente"));
        m.daemon_epoch = 7;
        m.effect_verification.retained_decisions = 0;
        assert!(render_report(&m).contains("Ledger de efectos inconsistente"));
        m.effect_verification.retained_decisions = 1;
        assert!(render_report(&m).contains("boost[31m: med1"));
    }

    #[test]
    fn boost_report_separates_unsampled_offers_from_censored_trials() {
        let mut m = RuntimeMetrics::default();
        assert!(!render_report(&m).contains("ofertas elegibles"));
        m.boost_trial.state = "blocked".into();
        m.boost_trial.eligible = 37;
        m.boost_trial.sampled = 1;
        m.boost_trial.censored = 1;
        m.boost_trial.last_censor = "control-contaminated".into();
        let report = render_report(&m);
        assert!(report.contains("ofertas elegibles 37 | ensayos sorteados 1"));
        assert!(report.contains("Ultima censura Boost: control-contaminated"));
    }

    #[test]
    fn schema_two_reports_provenance_exclusions_and_exact_recorded_decision() {
        let mut m = RuntimeMetrics {
            daemon_epoch: 42,
            ..Default::default()
        };
        let e = &mut m.effect_verification;
        e.schema_version = 2;
        e.daemon_epoch = 42;
        e.cohort = "retained-ledger-observations".into();
        e.retained_decisions = 4;
        e.applied = 3;
        e.measured = 1;
        e.invalid = 1;
        e.excluded = 1;
        let reasons = BTreeMap::from([
            ("measured".into(), 1),
            ("invalid-future-same-epoch".into(), 1),
            ("excluded-prior-epoch".into(), 1),
            ("blocked".into(), 1),
        ]);
        e.classifications = reasons.clone();
        e.families.push(FamilyEffectVerification {
            family: "boost".into(),
            receipts: 4,
            applied: 3,
            measured: 1,
            positive: 1,
            invalid: 1,
            excluded: 1,
            blocked: 1,
            classifications: reasons,
            ..Default::default()
        });
        e.decision_examples.push(DecisionEffectExcerpt {
            decision_id: 117,
            action: "boost:bounded".into(),
            disposition: "applied".into(),
            classification: "excluded-prior-epoch".into(),
            recorded_reason: "applied-owner-ack".into(),
            proposed_cycle: 11,
            receipt_cycle: 12,
            source_epoch_open: 41,
            source_epoch_close: 41,
            observed_utility: Some(-0.10),
            prediction: Some("world-model expected +0.1 uncertainty 0.3".into()),
            ..Default::default()
        });
        let report = render_report(&m);
        assert!(report.contains("invalidas 1 | excluidas 1"));
        assert!(report.contains("excluded-prior-epoch: 1"));
        assert!(report.contains("invalid-future-same-epoch: 1"));
        assert!(report.contains("D117 boost:bounded [applied] excluded-prior-epoch"));
        assert!(report.contains("motivo applied-owner-ack"));
        assert!(report.contains("alternativa no registrada"));
        assert!(report.contains("Delta observado -0.100"));
        assert!(report.contains("competidoras n/d"));
        assert!(report.contains("Mejora UX vs control:         no evaluada"));
        assert!(report.contains("Abstenciones correctas:    no evaluables"));
        assert!(summary_lines(&m)
            .iter()
            .all(|line| line.chars().count() <= 66));

        m.effect_verification
            .classifications
            .remove("excluded-prior-epoch");
        assert!(render_report(&m).contains("Ledger de efectos inconsistente"));
    }

    #[test]
    fn lab_issuer_readiness_is_observational_and_corrupt_gold_or_epoch_fail_closed() {
        let mut m = RuntimeMetrics {
            daemon_epoch: 42,
            ..Default::default()
        };
        let p = &mut m.lab_pair_provenance;
        p.schema_version = 1;
        p.daemon_epoch = 42;
        p.retained_arms = 2;
        p.joined_decisions = 1;
        p.measured_arms = 1;
        p.train_arms = 2;
        p.blocker = "no-randomized-lab-issuer-to-actuator-and-direct-user-metrics".into();
        p.examples
            .push(apollo_engine::engine::lab_pair_proof::LabProofExample {
                pair_id: "000000000000002a0000000000000001".into(),
                arm: "control".into(),
                partition: "train".into(),
                correlation: 0xc000_0000_0000_0001,
                decision_id: Some(117),
                daemon_epoch: 42,
                action_key: "markov_prewarm:predicted_app".into(),
                stratum_hash: 99,
                issued_cycle: 10,
                horizon_cycles: 120,
                washout_cycles: 3,
                expires_cycle: 142,
                disposition: "blocked".into(),
                recorded_reason: "withheld by issuer".into(),
                measured_cycle: Some(130),
                utility_micros: Some(-170_000),
                ..Default::default()
            });
        let report = render_report(&m);
        assert!(report.contains("Lab issuer:"));
        assert!(report.contains("Gold BLOQUEADO"));
        assert!(report.contains("prosp. 0 / legados 0"));
        assert!(report.contains("SIN control causal"));
        assert!(report.contains("negativos 0"));
        assert!(report.contains("Mejora UX vs control:         no evaluada"));
        assert!(summary_lines(&m).iter().all(|s| s.chars().count() <= 66));
        assert!(summary_lines(&m).iter().any(|s| s.contains("Lab PairId:")));
        let decision = render_decision(&m, 117);
        assert!(decision.contains("Lab PairId"));
        assert!(decision.contains("corr"));
        assert!(decision.contains("h120 washout3"));
        assert!(decision.contains("-170000"));
        assert!(decision.contains("Gold causal: BLOQUEADO"));
        assert!(decision.contains("Baseline previo: carga no disponible"));
        assert!(render_decision(&m, 99).contains("Sin ejemplo retenido"));
        m.lab_pair_provenance.lab_gold_unlocked = true;
        assert!(render_report(&m).contains("Lab issuer: inconsistente"));
        m.lab_pair_provenance.lab_gold_unlocked = false;
        m.lab_pair_provenance.daemon_epoch = 41;
        assert!(summary_lines(&m)
            .iter()
            .any(|s| s.contains("evidencia inconsistente")));
    }
}
