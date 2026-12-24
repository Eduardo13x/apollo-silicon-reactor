//! Read-only paired forecast evaluation. Keep only additive, anonymous counters
//! between reads. Missing wire fields must never look like a measured zero.
use anyhow::{bail, ensure, Context, Result};
use apollo_engine::engine::causal_saga::{AuthenticatedAnchor, Digest, SagaStage};
use apollo_engine::engine::causal_saga_journal;
use apollo_engine::engine::causal_saga_replay;
use apollo_engine::engine::proof_chain::{verify_sequence, ChainLink, ProofChain};
use apollo_engine::engine::protocol::DaemonRequest;
use serde::Deserialize;
use std::io::{self, Write};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(tag = "type", content = "payload")]
enum Reply {
    Status {
        running: bool,
        kill_switch: bool,
        post_wake_grace_active: bool,
        last_wake_at: Option<String>,
        metrics: Box<Metrics>,
    },
    Error {
        message: String,
    },
}

#[derive(Deserialize)]
struct Metrics {
    cycles: u64,
    failures: u64,
    daemon_epoch: u64,
    kernel_outlook: Kernel,
    pressure_forecast_5s: PressureAxis,
    pressure_forecast_30s: PressureAxis,
    native_resource_forecast: Native,
    #[serde(default)]
    expert_forecasts: Option<Expert>,
    #[serde(default)]
    resource_experts: Option<Resources>,
}

#[derive(Deserialize)]
struct Kernel {
    cpu_audit_since_cycle: u64,
    cpu_capability_revision: u64,
    cpu_selection_audit: Audit,
}

#[derive(Deserialize)]
struct PressureAxis {
    selection_audit: Audit,
}

#[derive(Deserialize)]
struct NativeAxis {
    selection_audit: Audit,
    shadow_audit: Audit,
}

#[derive(Deserialize)]
struct Native {
    busiest_core_fraction: NativeAxis,
    system_cpu_fraction: NativeAxis,
    vm_recovery_bytes_per_sec: NativeAxis,
}

#[derive(Deserialize)]
struct Expert {
    generation: u64,
    audit: Audit,
    shadow: Audit,
}

#[derive(Deserialize)]
struct Resource {
    selector: Expert,
}

// Order is the engine's expert_memory::resources::AXES wire contract.
const LABELS: [&str; 5] = ["CPU", "GPU", "RAM", "Watts", "Fluidez"];

#[derive(Deserialize)]
struct Resources {
    axes: [Resource; LABELS.len()],
    response_audit: [Audit; LABELS.len()],
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
struct Audit {
    pairs: u64,
    changed: u64,
    wins: u64,
    losses: u64,
    baseline_error: f64,
    changed_baseline_error: f64,
    changed_pick_error: f64,
}

impl Audit {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.changed <= self.pairs
                && self
                    .wins
                    .checked_add(self.losses)
                    .is_some_and(|n| n <= self.changed),
            "contadores no reconciliados"
        );
        let base = self.baseline_error;
        let before = self.changed_baseline_error;
        let after = self.changed_pick_error;
        ensure!(
            [base, before, after]
                .iter()
                .all(|x| x.is_finite() && *x >= 0.0)
                && before <= base + 1e-9 * base.max(1.0),
            "errores absolutos incoherentes"
        );
        ensure!(
            self.changed != 0 || (before == 0.0 && after == 0.0),
            "error sin cambios"
        );
        ensure!(self.pairs != 0 || base == 0.0, "error sin pares");
        Ok(())
    }

    fn since(self, old: Self) -> Result<Self> {
        let diff = |a: u64, b: u64| a.checked_sub(b).context("contador reiniciado");
        let delta = Self {
            pairs: diff(self.pairs, old.pairs)?,
            changed: diff(self.changed, old.changed)?,
            wins: diff(self.wins, old.wins)?,
            losses: diff(self.losses, old.losses)?,
            baseline_error: self.baseline_error - old.baseline_error,
            changed_baseline_error: self.changed_baseline_error - old.changed_baseline_error,
            changed_pick_error: self.changed_pick_error - old.changed_pick_error,
        };
        delta.validate()?;
        Ok(delta)
    }
}

#[derive(PartialEq)]
struct Scope {
    epoch: u64,
    since: u64,
    revision: u64,
    generation: Option<u64>,
    last_wake: Option<String>,
}

struct Snapshot {
    cycle: u64,
    scope: Scope,
    rows: Vec<(String, Audit)>,
}

impl Snapshot {
    fn read() -> Result<Self> {
        let reply = super::exchange::<Reply>(DaemonRequest::GetStatus).context(
            "No se pudo leer la auditoría. Comprueba la conexión y la versión del daemon",
        )?;
        Self::from_reply(reply)
    }

    fn from_reply(reply: Reply) -> Result<Self> {
        let (m, last_wake) = match reply {
            Reply::Error { message } => bail!("Daemon: {message}"),
            Reply::Status {
                running,
                kill_switch,
                post_wake_grace_active,
                last_wake_at,
                metrics,
            } => {
                ensure!(
                    running && !kill_switch && !post_wake_grace_active,
                    "Daemon detenido, en pausa o recuperándose del reposo"
                );
                (*metrics, last_wake_at)
            }
        };
        let kernel = m.kernel_outlook;
        ensure!(
            m.failures == 0,
            "El daemon reporta fallos. Revisa apollo-optimizerctl health"
        );
        let scope = Scope {
            epoch: m.daemon_epoch,
            since: kernel.cpu_audit_since_cycle,
            revision: kernel.cpu_capability_revision,
            generation: m.expert_forecasts.as_ref().map(|e| e.generation),
            last_wake,
        };
        ensure!(
            scope.epoch > 0 && scope.revision > 0 && (1..=m.cycles).contains(&scope.since),
            "Auditoría aún no disponible. Espera a que termine el arranque"
        );
        let mut rows = vec![("CPU5s".to_owned(), kernel.cpu_selection_audit)];
        if let Some(e) = m.expert_forecasts {
            rows.push(("Ens5s-vs-previo".into(), e.audit));
            rows.push(("Ens5s-sombra".into(), e.shadow));
        }
        if let Some(bank) = m.resource_experts {
            for ((name, axis), response) in
                LABELS.into_iter().zip(bank.axes).zip(bank.response_audit)
            {
                ensure!(
                    Some(axis.selector.generation) == scope.generation,
                    "Generación incompatible en {name}"
                );
                rows.push((format!("Ens-{name}"), axis.selector.audit));
                rows.push((format!("Act-{name}"), response));
            }
        }
        rows.push(("Pres5s".into(), m.pressure_forecast_5s.selection_audit));
        rows.push(("Pres30s".into(), m.pressure_forecast_30s.selection_audit));
        let native = m.native_resource_forecast;
        for (name, axis) in [
            ("Peak5s", native.busiest_core_fraction),
            ("Sys5s", native.system_cpu_fraction),
            ("VMio5s", native.vm_recovery_bytes_per_sec),
        ] {
            rows.push((name.into(), axis.selection_audit));
            rows.push((format!("{name}-sombra"), axis.shadow_audit));
        }
        for (name, row) in &rows {
            row.validate().with_context(|| name.clone())?;
        }
        Ok(Self {
            cycle: m.cycles,
            scope,
            rows,
        })
    }

    fn since(&self, old: &Self) -> Result<Vec<Audit>> {
        ensure!(
            self.scope == old.scope && self.cycle > old.cycle,
            "Cambió la sesión, la generación o el hardware, o no avanzó el daemon. Repite la medición"
        );
        ensure!(
            self.rows.len() == old.rows.len(),
            "Cambió el esquema de la auditoría"
        );
        self.rows
            .iter()
            .zip(&old.rows)
            .map(|((name, new), (previous, old))| {
                ensure!(name == previous, "Cambió el eje {name}");
                new.since(*old).with_context(|| name.clone())
            })
            .collect()
    }

    /// Canonical byte encoding using exact integer and IEEE-754 bit patterns
    /// so any 1-bit change in a counter, loss, or scope breaks the proof chain.
    fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.rows.len() * 80);
        out.extend_from_slice(b"apollo-eval-snapshot-v1\0");
        out.extend_from_slice(&self.cycle.to_le_bytes());
        out.extend_from_slice(&self.scope.epoch.to_le_bytes());
        out.extend_from_slice(&self.scope.since.to_le_bytes());
        out.extend_from_slice(&self.scope.revision.to_le_bytes());
        match self.scope.generation {
            Some(g) => {
                out.push(1);
                out.extend_from_slice(&g.to_le_bytes());
            }
            None => out.push(0),
        }
        match &self.scope.last_wake {
            Some(w) => {
                out.push(1);
                out.extend_from_slice(&(w.len() as u32).to_le_bytes());
                out.extend_from_slice(w.as_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&(self.rows.len() as u32).to_le_bytes());
        for (name, a) in &self.rows {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            for v in [a.pairs, a.changed, a.wins, a.losses] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for f in [
                a.baseline_error,
                a.changed_baseline_error,
                a.changed_pick_error,
            ] {
                out.extend_from_slice(&f.to_bits().to_le_bytes());
            }
        }
        out
    }
}

fn build_snapshot_chain(snapshots: &[Snapshot]) -> Result<(Vec<ChainLink>, Vec<Vec<u8>>, String)> {
    let mut chain = ProofChain::new();
    let mut links = Vec::with_capacity(snapshots.len());
    let mut payloads = Vec::with_capacity(snapshots.len());
    for snap in snapshots {
        let bytes = snap.canonical_bytes();
        let link = chain.append(&bytes).context("error al encadenar lectura")?;
        links.push(link);
        payloads.push(bytes);
    }
    let head = verify_sequence(links.iter().zip(payloads.iter().map(Vec::as_slice)))
        .context("cadena de auditoría inválida")?;
    Ok((
        links,
        payloads,
        apollo_engine::engine::proof_chain::short_hex(&head),
    ))
}

fn verdict(rows: &[Audit]) -> &'static str {
    if rows.iter().all(|a| a.pairs == 0) {
        "sin pares"
    } else if rows.iter().all(|a| a.changed == 0) {
        "sin cambios"
    } else if rows.iter().any(|a| a.changed < 8) {
        "muestra corta"
    } else if rows
        .iter()
        .all(|a| a.changed_pick_error < a.changed_baseline_error)
    {
        "menor error"
    } else if rows
        .iter()
        .all(|a| a.changed_pick_error > a.changed_baseline_error)
    {
        "mayor error"
    } else if rows
        .iter()
        .all(|a| a.changed_pick_error == a.changed_baseline_error)
    {
        "empate"
    } else {
        "mixto"
    }
}

const PROOF_ALPHA: f64 = 0.05;
const MIN_EFFECT_REL: f64 = 0.02;

fn binom(n: u32, k: u32) -> u128 {
    if k > n {
        return 0;
    }
    let k = k.min(n - k);
    let mut acc = 1_u128;
    for i in 0..k {
        acc = acc * u128::from(n - i) / u128::from(i + 1);
    }
    acc
}

/// Exact anytime-valid mixture e-value for H0: p <= 0.5 vs p ~ Uniform(0.5, 1].
/// E(k, n) = 2 * integral_{0.5}^{1} (2p)^k (2(1-p))^{n-k} dp
///         = (sum_{j=0}^{k} C(n + 1, j)) / ((n + 1) * C(n, k)).
/// Nonnegative supermartingale under any p <= 0.5 (valid under optional stopping).
fn window_e_value(wins: usize, total: usize) -> f64 {
    if total == 0 {
        return 1.0;
    }
    let n = total as u32;
    let k = wins.min(total) as u32;
    let num: u128 = (0..=k).map(|j| binom(n + 1, j)).sum();
    let den: u128 = u128::from(n + 1) * binom(n, k);
    num as f64 / den as f64
}

struct ProofResult {
    e_gain: f64,
    threshold: f64,
    wins: usize,
    total: usize,
    status: &'static str,
}

/// Anytime-valid window-level sign proof with Bonferroni FWER control across all
/// reported axes (valid even when axes are correlated) and a >=2% effect floor.
fn proof(rows: &[Audit], axes_count: usize, pooled: Audit) -> ProofResult {
    let mut wins = 0usize;
    let mut losses = 0usize;
    for a in rows {
        if a.changed < 8 {
            continue;
        }
        if a.changed_pick_error < a.changed_baseline_error {
            wins += 1;
        } else if a.changed_pick_error > a.changed_baseline_error {
            losses += 1;
        }
    }
    let total = wins + losses;
    let e_gain = window_e_value(wins, total);
    let e_harm = window_e_value(losses, total);
    let threshold = axes_count.max(1) as f64 / PROOF_ALPHA;
    let rel_gain = if pooled.changed_baseline_error > 0.0 {
        (pooled.changed_baseline_error - pooled.changed_pick_error) / pooled.changed_baseline_error
    } else {
        0.0
    };
    let harm_effect = (pooled.changed_baseline_error == 0.0 && pooled.changed_pick_error > 0.0)
        || rel_gain <= -MIN_EFFECT_REL;
    let status = if e_gain >= threshold && rel_gain >= MIN_EFFECT_REL {
        "probado"
    } else if e_harm >= threshold && harm_effect {
        "refutado"
    } else {
        "inconcluso"
    };
    ProofResult {
        e_gain,
        threshold,
        wins,
        total,
        status,
    }
}

/// Optional read-only diagnostic inputs. The anchor and key must originate
/// from a trusted source independent of the journal, never from its replay.
#[derive(Deserialize)]
struct JournalTrust {
    identity: Digest,
    initial: Digest,
    count: u64,
    head: Digest,
    output: Digest,
    stage: u8,
    tag: Digest,
    key: Digest,
}

fn journal_classification(path: &std::path::Path, trust: &JournalTrust) -> String {
    let stage = match trust.stage {
        1 => SagaStage::Observed,
        2 => SagaStage::Proposed,
        3 => SagaStage::Decided,
        4 => SagaStage::Materialized,
        5 => SagaStage::Executed,
        6 => SagaStage::Outcome,
        7 => SagaStage::Learned,
        8 => SagaStage::Rejected,
        9 => SagaStage::Failed,
        10 => SagaStage::Compensated,
        _ => return "invalid:anchor-stage".to_owned(),
    };
    let anchor = AuthenticatedAnchor {
        identity: trust.identity,
        initial: trust.initial,
        count: trust.count,
        head: trust.head,
        output: trust.output,
        stage,
        tag: trust.tag,
    };
    match causal_saga_journal::read_events(path) {
        Ok(events) => match causal_saga_replay::verify(
            trust.identity,
            trust.initial,
            &events,
            &anchor,
            &trust.key,
        ) {
            Ok((output, replayed_stage)) if output == anchor.output && replayed_stage == stage => {
                if stage == SagaStage::Learned {
                    "not-demonstrable:authenticated-learned-journal-operational-proof-unavailable"
                        .to_owned()
                } else if stage.terminal() {
                    "verified:authenticated-terminal-journal-independent-replay-ok".to_owned()
                } else {
                    "incomplete:authenticated-incomplete-journal-independent-replay-ok".to_owned()
                }
            }
            Ok(_) => "invalid:independent-replay-anchor-state-mismatch".to_owned(),
            Err(violation) => format!("invalid:independent-replay-violation:{violation}"),
        },
        Err(error) => format!("invalid:journal-verification-failed:{error:?}"),
    }
}

fn newest_daemon_journal(directory: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let entries = std::fs::read_dir(directory).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("saga") {
            continue;
        }
        let modified = entry.metadata().ok()?.modified().ok()?;
        if newest.as_ref().is_none_or(|(seen, _)| modified > *seen) {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path)
}

fn render_journal_diagnostic(out: &mut impl Write) -> Result<()> {
    let trust_path = std::env::var_os("APOLLO_EVALUATE_SAGA_TRUST");
    let journal_path = std::env::var_os("APOLLO_EVALUATE_SAGA_JOURNAL").or_else(|| {
        std::env::var_os("APOLLO_SAGA_JOURNAL_DIR").and_then(|directory| {
            newest_daemon_journal(std::path::Path::new(&directory))
                .map(|path| path.into_os_string())
        })
    });
    let classification = match (journal_path, trust_path) {
        (None, None) => {
            "not-demonstrable:authenticated-learned-journal-operational-proof-unavailable"
                .to_owned()
        }
        (Some(journal), Some(trust)) => {
            use std::io::Read;
            let parsed = std::fs::File::open(trust).ok().and_then(|file| {
                let mut bytes = Vec::new();
                file.take(16385).read_to_end(&mut bytes).ok()?;
                if bytes.len() > 16384 {
                    return None;
                }
                serde_json::from_slice::<JournalTrust>(&bytes).ok()
            });
            match parsed {
                Some(trust) => journal_classification(std::path::Path::new(&journal), &trust),
                None => "invalid:independent-trust".to_owned(),
            }
        }
        _ => "not-demonstrable:independent-trust-or-journal-missing".to_owned(),
    };
    writeln!(out, "Saga journal: {classification}; autenticación condicionada a confianza externa, no prueba de beneficio causal ni de origen operativo.")?;
    let reasoning = match (
        std::env::var_os("APOLLO_SAGA_JOURNAL_DIR").or_else(|| {
            std::env::var_os("APOLLO_EVALUATE_SAGA_JOURNAL").and_then(|journal| {
                std::path::Path::new(&journal)
                    .parent()
                    .map(|parent| parent.as_os_str().to_os_string())
            })
        }),
        std::env::var_os("APOLLO_EVALUATE_SAGA_TRUST"),
    ) {
        (Some(directory), Some(trust)) => {
            use std::io::Read;
            let parsed = std::fs::File::open(trust).ok().and_then(|file| {
                let mut bytes = Vec::new();
                file.take(16385).read_to_end(&mut bytes).ok()?;
                if bytes.len() > 16384 {
                    return None;
                }
                serde_json::from_slice::<JournalTrust>(&bytes).ok()
            });
            match parsed {
                Some(trust) => {
                    apollo_engine::engine::causal_saga_pre_effect::classify_retained_pre_effects(
                        std::path::Path::new(&directory),
                        &trust.key,
                    )
                }
                None => "invalid:independent-trust".to_owned(),
            }
        }
        _ => "not-demonstrable:retained-pre-effect-originals-or-trust-missing".to_owned(),
    };
    writeln!(
        out,
        "Razonamiento pre-efecto: {reasoning}; replay local de originales retenidos, no prueba operativa de producción."
    )?;
    let outcome = match (
        std::env::var_os("APOLLO_SAGA_JOURNAL_DIR").or_else(|| {
            std::env::var_os("APOLLO_EVALUATE_SAGA_JOURNAL").and_then(|journal| {
                std::path::Path::new(&journal)
                    .parent()
                    .map(|parent| parent.as_os_str().to_os_string())
            })
        }),
        std::env::var_os("APOLLO_EVALUATE_SAGA_TRUST"),
    ) {
        (Some(directory), Some(trust)) => {
            use std::io::Read;
            let parsed = std::fs::File::open(trust).ok().and_then(|file| {
                let mut bytes = Vec::new();
                file.take(16385).read_to_end(&mut bytes).ok()?;
                if bytes.len() > 16384 {
                    return None;
                }
                serde_json::from_slice::<JournalTrust>(&bytes).ok()
            });
            match parsed {
                Some(trust) => {
                    apollo_engine::engine::causal_saga_outcome::classify_retained_outcomes(
                        std::path::Path::new(&directory),
                        &trust.key,
                    )
                }
                None => "invalid:independent-trust".to_owned(),
            }
        }
        _ => "not-demonstrable:retained-outcome-originals-or-trust-missing".to_owned(),
    };
    writeln!(
        out,
        "Razonamiento Outcome: {outcome}; replay local de Gold y atribución retenidos, no prueba operativa de producción."
    )?;
    Ok(())
}

fn render(out: &mut impl Write, snapshots: &[Snapshot]) -> Result<()> {
    ensure!(snapshots.len() >= 2, "Se requieren al menos dos lecturas");
    let first = &snapshots[0];
    let last = &snapshots[snapshots.len() - 1];
    let windows = snapshots
        .windows(2)
        .map(|w| w[1].since(&w[0]))
        .collect::<Result<Vec<_>>>()?;
    // Pool sums, not window averages: different windows can have different exposure.
    let totals = last.since(first)?;
    let (_, _, chain_head) = build_snapshot_chain(snapshots)?;
    let axes_count = first.rows.len();
    writeln!(
        out,
        "Cadena SHA-256 de snapshots sintéticos de evaluación: {chain_head} ({} lecturas; integridad local, no prueba operativa)",
        snapshots.len()
    )?;
    render_journal_diagnostic(out)?;
    writeln!(
        out,
        "Eje                Pares Cambios  MAE base -> elegido       Solo cambios: base -> elegido  Unid  Veredicto      Prueba(FWER<=0.05,>=2%)"
    )?;
    for (i, ((name, _), a)) in first.rows.iter().zip(totals).enumerate() {
        let (scale, unit) = if name.starts_with("VMio") {
            (1.0 / 1_048_576.0, "MiB/s")
        } else if name.ends_with("-Watts") {
            (1.0, "W")
        } else {
            (100.0, "pp")
        };
        let pair = |before: f64, after: f64, n: u64| {
            if n == 0 {
                return "--".to_owned();
            }
            format!(
                "{:.4} -> {:.4}",
                before / n as f64 * scale,
                after / n as f64 * scale
            )
        };
        let picked = (a.baseline_error - a.changed_baseline_error).max(0.0) + a.changed_pick_error;
        ensure!(picked.is_finite(), "Pérdida fuera de rango: {name}");
        let all = pair(a.baseline_error, picked, a.pairs);
        let changed = pair(a.changed_baseline_error, a.changed_pick_error, a.changed);
        let samples: Vec<_> = windows.iter().map(|w| w[i]).collect();
        let gate = proof(&samples, axes_count, a);
        writeln!(
            out,
            "{name:17} {:6} {:7}  {all:25} {changed:25} {unit:5} {:14} {} e+={:.2}/{:.0} ({}/{}v)",
            a.pairs,
            a.changed,
            verdict(&samples),
            gate.status,
            gate.e_gain,
            gate.threshold,
            gate.wins,
            gate.total
        )?;
    }
    Ok(())
}

pub(super) fn run(minutes: u64, windows: u8) -> Result<()> {
    super::check_version_once();
    let mut snapshots = vec![Snapshot::read()?];
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Ciclo {}. {windows} ventanas de {minutes} min. Usa la Mac sin suspenderla.",
        snapshots[0].cycle
    )?;
    writeln!(
        out,
        "MAE: error absoluto medio. Base: último valor, salvo vs-previo. pp: puntos porcentuales."
    )?;
    if snapshots[0]
        .rows
        .iter()
        .any(|(name, _)| name == "Ens-Watts")
    {
        writeln!(
            out,
            "Ens-: sin actuación, 5 a 7 s (Watts: 6 a 11 s). Act-: tras decisión Gold. Fluidez: indicador indirecto."
        )?;
    }
    writeln!(
        out,
        "Se requieren 8 cambios por ventana y el mismo signo. Prueba formal: e-value por ventanas (FWER<=0.05, efecto >=2%); menor error no prueba beneficio causal."
    )?;
    for i in 1..=usize::from(windows) {
        out.flush()?;
        std::thread::sleep(Duration::from_secs(minutes * 60));
        snapshots.push(Snapshot::read()?);
        writeln!(
            out,
            "\nVentana {i}/{windows}: ciclos {} a {}",
            snapshots[i - 1].cycle,
            snapshots[i].cycle
        )?;
        render(&mut out, &snapshots[i - 1..=i])?;
    }
    if windows > 1 {
        writeln!(out, "\nBalance de {windows} ventanas")?;
        render(&mut out, &snapshots)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn journal_diagnostic_rejects_stale_and_tampered_anchors() {
        use apollo_engine::engine::causal_saga::CausalSaga;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saga");
        let mut saga = CausalSaga::new([1; 32], [2; 32]).unwrap();
        let event = saga
            .append(SagaStage::Observed, [2; 32], [3; 32], [9; 32])
            .unwrap();
        let anchor = saga.anchor(&[8; 32]).unwrap();
        causal_saga_journal::persist(&path, [1; 32], [2; 32], &[event], &anchor, &[8; 32]).unwrap();
        let mut trust = JournalTrust {
            identity: anchor.identity,
            initial: anchor.initial,
            count: anchor.count,
            head: anchor.head,
            output: anchor.output,
            stage: anchor.stage as u8,
            tag: anchor.tag,
            key: [8; 32],
        };
        assert_eq!(
            journal_classification(&path, &trust),
            "incomplete:authenticated-incomplete-journal-independent-replay-ok"
        );
        trust.count += 1;
        assert!(journal_classification(&path, &trust)
            .starts_with("invalid:independent-replay-violation:"));
        trust.count -= 1;
        trust.key[0] ^= 1;
        assert!(journal_classification(&path, &trust)
            .starts_with("invalid:independent-replay-violation:"));
    }
    use crate::{Cli, Commands};
    use clap::Parser;
    use serde_json::{json, Value};

    fn row_json(pairs: u64, changed: u64, before: f64, after: f64) -> Value {
        json!({
            "pairs": pairs,
            "changed": changed,
            "wins": if before > after { changed } else { 0 },
            "losses": if before < after { changed } else { 0 },
            "baseline_error": before + 1.0,
            "changed_baseline_error": before,
            "changed_pick_error": after,
        })
    }

    fn row(pairs: u64, changed: u64, before: f64, after: f64) -> Audit {
        Audit {
            pairs,
            changed,
            wins: if before > after { changed } else { 0 },
            losses: if before < after { changed } else { 0 },
            baseline_error: before + 1.0,
            changed_baseline_error: before,
            changed_pick_error: after,
        }
    }

    fn status_json(metrics: Value) -> Value {
        json!({
            "type": "Status",
            "payload": {
                "running": true,
                "kill_switch": false,
                "post_wake_grace_active": false,
                "last_wake_at": null,
                "metrics": metrics,
            }
        })
    }

    fn legacy_metrics(cycle: u64, factor: f64) -> Value {
        let count = factor as u64;
        let audit = json!({
            "pairs": 12 * count,
            "changed": 8 * count,
            "wins": 8 * count,
            "losses": 0,
            "baseline_error": 5.0 * factor,
            "changed_baseline_error": 4.0 * factor,
            "changed_pick_error": 2.0 * factor,
        });
        let pressure_axis = json!({ "selection_audit": audit });
        let native_axis = json!({ "selection_audit": audit, "shadow_audit": audit });
        json!({
            "cycles": cycle,
            "failures": 0,
            "daemon_epoch": 42,
            "kernel_outlook": {
                "cpu_audit_since_cycle": 1,
                "cpu_capability_revision": 1,
                "cpu_selection_audit": audit,
            },
            "pressure_forecast_5s": pressure_axis,
            "pressure_forecast_30s": pressure_axis,
            "native_resource_forecast": {
                "busiest_core_fraction": native_axis,
                "system_cpu_fraction": native_axis,
                "vm_recovery_bytes_per_sec": native_axis,
            },
        })
    }

    fn parse_snapshot(payload: Value) -> Result<Snapshot> {
        let reply: Reply = serde_json::from_value(payload)?;
        Snapshot::from_reply(reply)
    }

    #[test]
    fn cli_bounds_and_defaults() {
        let default_cli = Cli::try_parse_from(["apollo-optimizerctl", "evaluate"]).unwrap();
        assert!(matches!(
            default_cli.command,
            Commands::Evaluate {
                minutes: 20,
                windows: 3
            }
        ));
        let bounded = Cli::try_parse_from([
            "apollo-optimizerctl",
            "evaluate",
            "--minutes",
            "240",
            "--windows",
            "12",
        ])
        .unwrap();
        assert!(matches!(
            bounded.command,
            Commands::Evaluate {
                minutes: 240,
                windows: 12
            }
        ));
        for args in [
            vec!["apollo-optimizerctl", "evaluate", "--minutes", "0"],
            vec!["apollo-optimizerctl", "evaluate", "--minutes", "241"],
            vec!["apollo-optimizerctl", "evaluate", "--windows", "0"],
            vec!["apollo-optimizerctl", "evaluate", "--windows", "13"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn supports_9_11_and_21_rows_and_rejects_mixed_or_missing_schema() {
        let legacy = parse_snapshot(status_json(legacy_metrics(100, 1.0))).unwrap();
        assert_eq!(legacy.rows.len(), 9);

        let mut experts = legacy_metrics(100, 1.0);
        experts["expert_forecasts"] = json!({
            "generation": 0,
            "audit": row_json(12, 8, 4.0, 2.0),
            "shadow": row_json(12, 8, 1.0, 4.0),
        });
        let with_experts = parse_snapshot(status_json(experts.clone())).unwrap();
        assert_eq!(with_experts.rows.len(), 11);
        assert_eq!(with_experts.rows[1].0, "Ens5s-vs-previo");
        assert_eq!(with_experts.rows[2].1.losses, 8);

        let mut full = experts.clone();
        let selector = json!({
            "generation": 0,
            "audit": row_json(12, 8, 4.0, 2.0),
            "shadow": row_json(12, 8, 4.0, 2.0),
        });
        let axes: Vec<Value> = (0..5).map(|_| json!({ "selector": selector })).collect();
        let responses: Vec<Value> = (0..5).map(|_| row_json(12, 8, 1.0, 4.0)).collect();
        full["resource_experts"] = json!({
            "axes": axes,
            "response_audit": responses,
        });
        let with_resources = parse_snapshot(status_json(full.clone())).unwrap();
        assert_eq!(with_resources.rows.len(), 21);

        let mut mixed_gen = full.clone();
        mixed_gen["resource_experts"]["axes"][0]["selector"]["generation"] = json!(7);
        assert!(parse_snapshot(status_json(mixed_gen)).is_err());

        let mut no_parent_experts = full;
        no_parent_experts
            .as_object_mut()
            .unwrap()
            .remove("expert_forecasts");
        assert!(parse_snapshot(status_json(no_parent_experts)).is_err());

        let mut missing_cpu = legacy_metrics(100, 1.0);
        missing_cpu["kernel_outlook"]
            .as_object_mut()
            .unwrap()
            .remove("cpu_selection_audit");
        assert!(serde_json::from_value::<Reply>(status_json(missing_cpu)).is_err());

        let mut missing_shadow = legacy_metrics(100, 1.0);
        missing_shadow["native_resource_forecast"]["busiest_core_fraction"]
            .as_object_mut()
            .unwrap()
            .remove("shadow_audit");
        assert!(serde_json::from_value::<Reply>(status_json(missing_shadow)).is_err());

        let mut null_shadow = legacy_metrics(100, 1.0);
        null_shadow["native_resource_forecast"]["busiest_core_fraction"]["shadow_audit"] =
            Value::Null;
        assert!(serde_json::from_value::<Reply>(status_json(null_shadow)).is_err());
    }

    #[test]
    fn rejects_discontinuity_reset_overflow_and_corrupt_counters() {
        let first = parse_snapshot(status_json(legacy_metrics(10, 1.0))).unwrap();
        let same_cycle = parse_snapshot(status_json(legacy_metrics(10, 2.0))).unwrap();
        assert!(same_cycle.since(&first).is_err());

        let mut epoch_metrics = legacy_metrics(20, 2.0);
        epoch_metrics["daemon_epoch"] = json!(43);
        assert!(parse_snapshot(status_json(epoch_metrics))
            .unwrap()
            .since(&first)
            .is_err());

        let mut wake_status = status_json(legacy_metrics(20, 2.0));
        wake_status["payload"]["last_wake_at"] = json!("2026-12-23T20:00:00Z");
        assert!(parse_snapshot(wake_status).unwrap().since(&first).is_err());

        let mut paused = status_json(legacy_metrics(20, 2.0));
        paused["payload"]["kill_switch"] = json!(true);
        assert!(parse_snapshot(paused).is_err());

        let mut failed = legacy_metrics(20, 2.0);
        failed["failures"] = json!(1);
        assert!(parse_snapshot(status_json(failed)).is_err());

        let reset = parse_snapshot(status_json(legacy_metrics(20, 1.0))).unwrap();
        let mut decreased = legacy_metrics(25, 1.0);
        decreased["kernel_outlook"]["cpu_selection_audit"]["pairs"] = json!(11);
        assert!(parse_snapshot(status_json(decreased))
            .unwrap()
            .since(&reset)
            .is_err());

        assert!(Audit {
            pairs: u64::MAX,
            changed: u64::MAX,
            wins: u64::MAX,
            losses: 1,
            ..Audit::default()
        }
        .validate()
        .is_err());
        assert!(Audit {
            changed_baseline_error: f64::NAN,
            ..Audit::default()
        }
        .validate()
        .is_err());
        assert!(Audit {
            pairs: 0,
            baseline_error: 1.0,
            ..Audit::default()
        }
        .validate()
        .is_err());
        assert!(Audit {
            pairs: 5,
            changed: 0,
            baseline_error: 1.0,
            changed_pick_error: 0.1,
            ..Audit::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn verdict_sign_consistency_and_pooled_units() {
        let good = row(12, 8, 4.0, 2.0);
        let bad = row(12, 8, 1.0, 4.0);
        assert_eq!(verdict(&[good, good, good]), "menor error");
        assert_eq!(verdict(&[good, bad]), "mixto");
        assert_eq!(verdict(&[bad, bad, bad]), "mayor error");
        assert_eq!(verdict(&[row(12, 7, 4.0, 2.0)]), "muestra corta");
        assert_eq!(verdict(&[row(12, 0, 0.0, 0.0)]), "sin cambios");
        assert_eq!(verdict(&[Audit::default()]), "sin pares");
        assert_eq!(verdict(&[row(12, 8, 2.0, 2.0)]), "empate");

        let mut m1 = legacy_metrics(10, 1.0);
        let mut m2 = legacy_metrics(20, 2.0);
        let selector = json!({
            "generation": 0,
            "audit": row_json(12, 8, 4.0, 2.0),
            "shadow": row_json(12, 8, 4.0, 2.0),
        });
        let selector2 = json!({
            "generation": 0,
            "audit": row_json(24, 16, 8.0, 4.0),
            "shadow": row_json(24, 16, 8.0, 4.0),
        });
        m1["expert_forecasts"] = json!({
            "generation": 0,
            "audit": row_json(12, 8, 4.0, 2.0),
            "shadow": row_json(12, 8, 4.0, 2.0),
        });
        m2["expert_forecasts"] = json!({
            "generation": 0,
            "audit": row_json(24, 16, 8.0, 4.0),
            "shadow": row_json(24, 16, 8.0, 4.0),
        });
        m1["resource_experts"] = json!({
            "axes": (0..5).map(|_| json!({ "selector": selector })).collect::<Vec<_>>(),
            "response_audit": (0..5).map(|_| row_json(12, 8, 4.0, 2.0)).collect::<Vec<_>>(),
        });
        m2["resource_experts"] = json!({
            "axes": (0..5).map(|_| json!({ "selector": selector2 })).collect::<Vec<_>>(),
            "response_audit": (0..5).map(|_| row_json(24, 16, 8.0, 4.0)).collect::<Vec<_>>(),
        });
        let s1 = parse_snapshot(status_json(m1)).unwrap();
        let s2 = parse_snapshot(status_json(m2)).unwrap();
        let mut buf = Vec::new();
        render(&mut buf, &[s1, s2]).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let cpu = text.lines().find(|l| l.starts_with("CPU5s")).unwrap();
        assert!(cpu.contains("41.6667 -> 25.0000"));
        assert!(cpu.contains("50.0000 -> 25.0000"));
        assert!(cpu.contains("pp"));
        let watts = text.lines().find(|l| l.starts_with("Ens-Watts")).unwrap();
        assert!(watts.contains("0.5000 -> 0.2500"));
        assert!(watts.contains(" W "));
        assert!(!watts.contains(" pp "));
        let vmio = text.lines().find(|l| l.starts_with("VMio5s")).unwrap();
        assert!(vmio.contains("MiB/s"));
        assert!(cpu.contains("inconcluso"));
        assert!(cpu.contains("e+=1.50/420 (1/1v)"));
    }

    #[test]
    fn anytime_valid_e_value_martingale_and_proof_gate() {
        assert_eq!(window_e_value(0, 0), 1.0);
        assert!((window_e_value(0, 1) - 0.5).abs() < 1e-12);
        assert!((window_e_value(1, 1) - 1.5).abs() < 1e-12);
        // Exact expectation under H0: p = 0.5 must equal 1.0 for every horizon.
        for n in 1..=12usize {
            let expected: f64 = (0..=n)
                .map(|k| binom(n as u32, k as u32) as f64 * window_e_value(k, n))
                .sum::<f64>()
                / (1_u64 << n) as f64;
            assert!((expected - 1.0).abs() < 1e-12, "n={n}: E[e]={expected}");
        }
        // Thresholds for FWER <= 0.05: 9->180 (10/10), 11->220 (11/11), 21->420 (12/12).
        let good = row(12, 8, 4.0, 2.0);
        let pooled_good = row(120, 80, 40.0, 20.0);
        assert_eq!(proof(&vec![good; 3], 9, pooled_good).status, "inconcluso");
        assert_eq!(proof(&vec![good; 10], 9, pooled_good).status, "probado");
        assert_eq!(proof(&vec![good; 10], 11, pooled_good).status, "inconcluso");
        assert_eq!(proof(&vec![good; 11], 11, pooled_good).status, "probado");
        assert_eq!(proof(&vec![good; 11], 21, pooled_good).status, "inconcluso");
        assert_eq!(proof(&vec![good; 12], 21, pooled_good).status, "probado");
        // Tiny effect (<2%) stays inconclusive even with 12/12 winning windows.
        let tiny_good = row(12, 8, 100.0, 99.0);
        let pooled_tiny = row(144, 96, 1200.0, 1188.0);
        assert_eq!(
            proof(&vec![tiny_good; 12], 21, pooled_tiny).status,
            "inconcluso"
        );
        // Consistent regression crosses threshold -> refutado.
        let bad = row(12, 8, 2.0, 4.0);
        let pooled_bad = row(144, 96, 24.0, 48.0);
        assert_eq!(proof(&vec![bad; 12], 21, pooled_bad).status, "refutado");
    }

    #[test]
    fn snapshot_proof_chain_detects_bit_flip_and_reorder() {
        let s1 = parse_snapshot(status_json(legacy_metrics(10, 1.0))).unwrap();
        let s2 = parse_snapshot(status_json(legacy_metrics(20, 2.0))).unwrap();
        let (links, payloads, head) = build_snapshot_chain(&[s1, s2]).unwrap();
        assert_eq!(head.len(), 16);
        assert_eq!(links.len(), 2);

        // Single-bit flip in serialized snapshot breaks the chain.
        let mut flipped = payloads[1].clone();
        if let Some(last) = flipped.last_mut() {
            *last ^= 0x01;
        }
        assert!(verify_sequence([
            (&links[0], payloads[0].as_slice()),
            (&links[1], flipped.as_slice()),
        ])
        .is_err());

        // Swapping snapshot order breaks the chain.
        assert!(verify_sequence([
            (&links[1], payloads[1].as_slice()),
            (&links[0], payloads[0].as_slice()),
        ])
        .is_err());
    }
}
