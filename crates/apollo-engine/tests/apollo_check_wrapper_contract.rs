//! C02 — apollo-check wrapper contract (no live OS mutation).
//!
//! Validates empty/missing/skipped-required selectors fail, and that ordinary
//! fixtures do not claim to mutate real processes.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn apollo_check() -> PathBuf {
    repo_root().join("tools/apollo-check")
}

struct CaseFixture {
    directory: tempfile::TempDir,
}

impl CaseFixture {
    fn command(&self) -> Command {
        let mut command = Command::new(apollo_check());
        command
            .env(
                "APOLLO_CHECK_CASES",
                self.directory.path().join("cases.json"),
            )
            .env(
                "APOLLO_CHECK_SUMMARY",
                self.directory.path().join("summary.json"),
            )
            .env(
                "APOLLO_CHECK_CARGO",
                self.directory.path().join("missing-cargo"),
            )
            .env("PATH", "/usr/bin:/bin");
        command
    }
}

fn write_cases(body: &str) -> CaseFixture {
    let dir = tempfile::tempdir().expect("tmpdir");
    let path = dir.path().join("cases.json");
    fs::write(&path, body).expect("write cases");
    CaseFixture { directory: dir }
}

#[test]
fn empty_selector_fails() {
    let cases = write_cases(r#"{"version":1,"selectors":{}}"#);
    let out = cases
        .command()
        .arg("all")
        .output()
        .expect("run apollo-check");
    assert!(!out.status.success(), "empty selector map must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("empty selector"), "stderr={err}");
}

#[test]
fn missing_runner_fails() {
    let cases = write_cases(
        r#"{"version":1,"selectors":{"unit contracts":{"required":true,"cargo_args":["test","-p","apollo-engine","--test","recovery_contracts_v1"]}}}"#,
    );
    let out = cases
        .command()
        .arg("unit contracts")
        .output()
        .expect("run apollo-check");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("missing runner"), "stderr={err}");
}

#[test]
fn skipped_required_case_fails() {
    let cases = write_cases(
        r#"{"version":1,"selectors":{"ghost":{"required":true,"cargo_args":["__skip__"]}}}"#,
    );
    let out = cases
        .command()
        .arg("ghost")
        .output()
        .expect("run apollo-check");
    assert!(!out.status.success(), "skipped required must fail");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("skipped") || combined.contains("failures"),
        "output={combined}"
    );
}

#[test]
fn ordinary_fixtures_do_not_invoke_mutating_syscalls() {
    // Contract: fixture docs describe fake identities only — no live kill/setpriority.
    let fixture = repo_root().join("tests/apollo/fixtures/os-adapters/README.md");
    let text = fs::read_to_string(&fixture).expect("os-adapters README");
    assert!(text.contains("no live mutation"));
    assert!(!text.contains("setpriority("));
    assert!(!text.contains("task_policy_set"));
}
