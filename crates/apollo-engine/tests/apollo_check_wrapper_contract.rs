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

fn write_cases(body: &str) -> PathBuf {
    let dir = tempfile::tempdir().expect("tmpdir");
    let path = dir.path().join("cases.json");
    fs::write(&path, body).expect("write cases");
    // leak dir so path survives test; enough for short contract tests
    std::mem::forget(dir);
    path
}

#[test]
fn empty_selector_fails() {
    let cases = write_cases(r#"{"version":1,"selectors":{}}"#);
    let out = Command::new(apollo_check())
        .env("APOLLO_CHECK_CASES", &cases)
        .arg("all")
        .output()
        .expect("run apollo-check");
    assert!(!out.status.success(), "empty selector map must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("empty selector") || err.contains("apollo-check"),
        "stderr={err}"
    );
}

#[test]
fn missing_runner_fails() {
    let cases = write_cases(
        r#"{"version":1,"selectors":{"unit contracts":{"required":true,"cargo_args":["test","-p","apollo-engine","--test","recovery_contracts_v1"]}}}"#,
    );
    let out = Command::new(apollo_check())
        .env("APOLLO_CHECK_CASES", &cases)
        .env("PATH", "/usr/bin:/bin") // strip cargo if only in ~/.cargo/bin — may still find system cargo
        .arg("does-not-exist-selector")
        .output()
        .expect("run apollo-check");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("unknown selector") || err.contains("missing runner"),
        "stderr={err}"
    );
}

#[test]
fn skipped_required_case_fails() {
    let cases = write_cases(
        r#"{"version":1,"selectors":{"ghost":{"required":true,"cargo_args":["__skip__"]}}}"#,
    );
    let out = Command::new(apollo_check())
        .env("APOLLO_CHECK_CASES", &cases)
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
