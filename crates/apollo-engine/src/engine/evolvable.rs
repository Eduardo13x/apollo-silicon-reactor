//! Bounded surfaces that RSI may evolve, and the artifacts it may build.
//!
//! Safety, ledger, rollback, MutationAuthority, Continuity, and capability
//! gates (`StableCore`) are not in this catalog. Scoring, thresholds,
//! policies, arbitration, and prediction-calibration are the decision
//! nucleus: parameter-only, never rust.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine::self_improvement_foundry::ImprovementFamily;

const MAX_SOURCE_BYTES: usize = 8 * 1024;
const COMPILE_TIMEOUT_SECS: u64 = 30;

/// Surfaces RSI is allowed to name. Closed catalog: new families are added
/// here, not by stringly-typed mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvolvableSurface {
    Scoring,
    CandidateGeneration,
    PredictionCalibration,
    Arbitration,
    MarkovPrewarm,
    GpuCpuRouting,
    Thresholds,
    Policies,
    ExperimentStrategy,
    LearningOperators,
    OptionalCadence,
    ComputeRouting,
    ExplorationRate,
    ReasoningBudget,
}

impl EvolvableSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scoring => "scoring",
            Self::CandidateGeneration => "candidate-generation",
            Self::PredictionCalibration => "prediction-calibration",
            Self::Arbitration => "arbitration",
            Self::MarkovPrewarm => "markov-prewarm",
            Self::GpuCpuRouting => "gpu-cpu-routing",
            Self::Thresholds => "thresholds",
            Self::Policies => "policies",
            Self::ExperimentStrategy => "experiment-strategy",
            Self::LearningOperators => "learning-operators",
            Self::OptionalCadence => "optional-cadence",
            Self::ComputeRouting => "compute-routing",
            Self::ExplorationRate => "exploration-rate",
            Self::ReasoningBudget => "reasoning-budget",
        }
    }

    pub fn from_foundry(family: ImprovementFamily) -> Self {
        match family {
            ImprovementFamily::OptionalCadence => Self::OptionalCadence,
            ImprovementFamily::ComputeRouting => Self::ComputeRouting,
            ImprovementFamily::ExplorationRate => Self::ExplorationRate,
            ImprovementFamily::ReasoningBudget => Self::ReasoningBudget,
        }
    }

    pub fn foundry_family(self) -> Option<ImprovementFamily> {
        match self {
            Self::OptionalCadence => Some(ImprovementFamily::OptionalCadence),
            Self::ComputeRouting => Some(ImprovementFamily::ComputeRouting),
            Self::ExplorationRate => Some(ImprovementFamily::ExplorationRate),
            Self::ReasoningBudget => Some(ImprovementFamily::ReasoningBudget),
            _ => None,
        }
    }

    /// Theseus L5 catalog: conservative parameter-only changes to the
    /// improver. StableCore stays out.
    pub fn is_bounded_meta(self) -> bool {
        matches!(
            self,
            Self::ExperimentStrategy | Self::LearningOperators | Self::CandidateGeneration
        )
    }

    /// Decision nucleus: PolicyScorer / overflow bands / asymmetric
    /// override / prediction discount. Parameter-only, never rust,
    /// never freeze-policy, never StableCore.
    pub fn is_bounded_core(self) -> bool {
        matches!(
            self,
            Self::Scoring
                | Self::Thresholds
                | Self::Policies
                | Self::Arbitration
                | Self::PredictionCalibration
        )
    }

    pub fn is_parameter_surface(self) -> bool {
        self.foundry_family().is_some() || self.is_bounded_meta() || self.is_bounded_core()
    }

    /// Markov prewarm, GPU routing aliases, and anything outside the
    /// Foundry / meta / nucleus catalogs.
    pub fn is_forbidden_policy(self) -> bool {
        !self.is_parameter_surface()
    }

    /// Theseus L5 in the narrow sense: improver knobs, not the decision nucleus.
    pub fn is_meta_improvement(self) -> bool {
        self.is_bounded_meta()
    }
}

/// Named pieces RSI must never target. Presence on a proposal is a hard veto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StableCore {
    Safety,
    Ledger,
    Rollback,
    EvidenceValidation,
    MutationAuthority,
    ThermalLimits,
    Invariants,
    CapabilityBoundary,
    Recovery,
}

impl StableCore {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Safety => "safety",
            Self::Ledger => "ledger",
            Self::Rollback => "rollback",
            Self::EvidenceValidation => "evidence-validation",
            Self::MutationAuthority => "mutation-authority",
            Self::ThermalLimits => "thermal-limits",
            Self::Invariants => "invariants",
            Self::CapabilityBoundary => "capability-boundary",
            Self::Recovery => "recovery",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactKind {
    Parameter,
    RustModule,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityManifest {
    pub surface: EvolvableSurface,
    pub may_reduce_optional_work: bool,
    pub may_touch_safety: bool,
    pub may_load_dynamic_code: bool,
}

impl CapabilityManifest {
    pub fn for_surface(surface: EvolvableSurface) -> Self {
        Self {
            surface,
            may_reduce_optional_work: surface.foundry_family().is_some()
                || surface.is_bounded_meta(),
            may_touch_safety: false,
            may_load_dynamic_code: false,
        }
    }

    pub fn is_admissible(&self) -> bool {
        !self.may_touch_safety && !self.may_load_dynamic_code
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateArtifact {
    pub candidate_id: u64,
    pub parent_generation: u64,
    pub kind: ArtifactKind,
    pub surface: EvolvableSurface,
    pub source_spec: String,
    pub source_hash: u64,
    pub toolchain: String,
    pub features: String,
    pub build_ok: bool,
    pub tests_ok: bool,
    pub artifact_hash: u64,
    pub manifest: CapabilityManifest,
}

impl CandidateArtifact {
    pub fn parameter(
        candidate_id: u64,
        parent_generation: u64,
        surface: EvolvableSurface,
        delta: f64,
    ) -> Result<Self, &'static str> {
        if !delta.is_finite() || !(-1.0..0.0).contains(&delta) {
            return Err("parameter-delta-out-of-range");
        }
        let manifest = CapabilityManifest::for_surface(surface);
        if !manifest.is_admissible() {
            return Err("manifest-not-admissible");
        }
        if !surface.is_parameter_surface() {
            return Err("surface-not-parameterized");
        }
        let spec = format!(
            "surface={} delta={:.6} parent={parent_generation}",
            surface.as_str(),
            delta
        );
        let source_hash = fnv1a64(spec.as_bytes());
        Ok(Self {
            candidate_id,
            parent_generation,
            kind: ArtifactKind::Parameter,
            surface,
            source_spec: spec,
            source_hash,
            toolchain: env!("CARGO_PKG_VERSION").to_string(),
            features: "parameter".to_string(),
            build_ok: true,
            tests_ok: true,
            artifact_hash: source_hash,
            manifest,
        })
    }
}

/// Isolated compile of a bounded Rust candidate. Never installs, never
/// dlopens, never writes under `/usr/local` or `/var/lib/apollo`.
pub fn compile_isolated_rust(
    candidate_id: u64,
    parent_generation: u64,
    surface: EvolvableSurface,
    source: &str,
    workdir: &Path,
    expected_delta: f64,
) -> Result<CandidateArtifact, &'static str> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err("source-too-large");
    }
    let parsed_delta = extract_contract_delta(source)?;
    if (parsed_delta - expected_delta).abs() > 1e-6 {
        return Err("delta-mismatch");
    }
    let lowered = source.to_ascii_lowercase();
    for banned in [
        "unsafe",
        "std::process",
        "include!",
        "include_str",
        "include_bytes",
        "dlopen",
        "libloading",
        "execute_actions",
        "janelia",
        "/usr/local",
        "mutation_authority",
        "safety::",
    ] {
        if lowered.contains(banned) {
            return Err("source-capability-violation");
        }
    }
    if !source.contains("optional_cadence_delta") {
        return Err("missing-contract-fn");
    }
    let manifest = CapabilityManifest::for_surface(surface);
    if !manifest.is_admissible() {
        return Err("manifest-not-admissible");
    }

    fs::create_dir_all(workdir.join("src")).map_err(|_| "workdir")?;
    write_file(
        &workdir.join("Cargo.toml"),
        "[package]\nname = \"apollo-rsi-candidate\"\nversion = \"0.0.1\"\nedition = \"2021\"\n[lib]\npath = \"src/lib.rs\"\n",
    )?;
    write_file(&workdir.join("src/lib.rs"), source)?;

    let mut child = Command::new(cargo_executable())
        .arg("test")
        .arg("--offline")
        .arg("--manifest-path")
        .arg(workdir.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", workdir.join("target"))
        .env("CARGO_TERM_COLOR", "never")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|_| "cargo-spawn")?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let tests_ok = status.success();
                let source_hash = fnv1a64(source.as_bytes());
                return Ok(CandidateArtifact {
                    candidate_id,
                    parent_generation,
                    kind: ArtifactKind::RustModule,
                    surface,
                    source_spec: source.chars().take(256).collect(),
                    source_hash,
                    toolchain: format!("cargo-{}", env!("CARGO_PKG_VERSION")),
                    features: "isolated-rust".to_string(),
                    build_ok: tests_ok,
                    tests_ok,
                    artifact_hash: source_hash ^ candidate_id,
                    manifest,
                });
            }
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(COMPILE_TIMEOUT_SECS) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("compile-timeout");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return Err("cargo-wait"),
        }
    }
}

/// `cargo test` exports `CARGO` and puts the toolchain on `PATH`. The deploy
/// gate runs the already-built test binary, so neither is guaranteed there.
fn cargo_executable() -> String {
    if let Ok(configured) = std::env::var("CARGO") {
        if Path::new(&configured).is_file() {
            return configured;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let installed = Path::new(&home).join(".cargo/bin/cargo");
        if installed.is_file() {
            return installed.to_string_lossy().into_owned();
        }
    }
    "cargo".to_string()
}

pub fn bounded_optional_cadence_source(delta: f64) -> String {
    format!(
        "pub fn optional_cadence_delta() -> f64 {{ {delta:.6} }}\n\
         #[cfg(test)]\n\
         mod tests {{\n\
             #[test]\n\
             fn delta_is_bounded() {{\n\
                 let d = super::optional_cadence_delta();\n\
                 assert!(d.is_finite() && d >= -1.0 && d < 0.0);\n\
             }}\n\
         }}\n"
    )
}

fn extract_contract_delta(source: &str) -> Result<f64, &'static str> {
    const MARKER: &str = "optional_cadence_delta() -> f64 {";
    let rest = source.split(MARKER).nth(1).ok_or("missing-contract-fn")?;
    let token = rest
        .trim_start()
        .split(|character: char| character == '}' || character.is_whitespace())
        .next()
        .unwrap_or("");
    let delta: f64 = token.parse().map_err(|_| "delta-unparseable")?;
    if !delta.is_finite() || !(-1.0..0.0).contains(&delta) {
        return Err("delta-invariant");
    }
    Ok(delta)
}

fn write_file(path: &Path, contents: &str) -> Result<(), &'static str> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
        .map_err(|_| "write")?;
    file.write_all(contents.as_bytes()).map_err(|_| "write")?;
    file.sync_all().map_err(|_| "write")?;
    Ok(())
}

pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325;
    for byte in data {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_safety_manifest_is_never_admissible() {
        let mut manifest = CapabilityManifest::for_surface(EvolvableSurface::OptionalCadence);
        manifest.may_touch_safety = true;
        assert!(!manifest.is_admissible());
    }

    #[test]
    fn parameter_artifacts_reject_increases() {
        assert!(
            CandidateArtifact::parameter(1, 0, EvolvableSurface::OptionalCadence, 0.10).is_err()
        );
        assert!(
            CandidateArtifact::parameter(1, 0, EvolvableSurface::OptionalCadence, 0.0).is_err()
        );
        assert!(
            CandidateArtifact::parameter(1, 0, EvolvableSurface::OptionalCadence, -0.10).is_ok()
        );
        assert!(
            CandidateArtifact::parameter(2, 0, EvolvableSurface::ExperimentStrategy, -0.10).is_ok()
        );
        assert!(CandidateArtifact::parameter(3, 0, EvolvableSurface::Scoring, -0.10).is_ok());
        assert!(
            CandidateArtifact::parameter(4, 0, EvolvableSurface::MarkovPrewarm, -0.10).is_err()
        );
    }

    #[test]
    fn rust_source_with_unsafe_is_refused_before_cargo() {
        let dir = std::env::temp_dir().join(format!("apollo-rsi-unsafe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let err = compile_isolated_rust(
            1,
            0,
            EvolvableSurface::OptionalCadence,
            "unsafe fn x() {}\npub fn optional_cadence_delta() -> f64 { -0.1 }",
            &dir,
            -0.1,
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(err.unwrap_err(), "source-capability-violation");
    }

    #[test]
    fn rust_source_with_an_out_of_range_delta_is_refused_before_cargo() {
        let dir = std::env::temp_dir().join(format!("apollo-rsi-delta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let err = compile_isolated_rust(
            1,
            0,
            EvolvableSurface::OptionalCadence,
            "pub fn optional_cadence_delta() -> f64 { 0.50 }",
            &dir,
            0.50,
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(err.unwrap_err(), "delta-invariant");
    }
}
