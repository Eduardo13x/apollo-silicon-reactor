//! F0: every SIGSTOP path asks `freeze_is_permitted` with the same case
//! folding as the canonical classifier. A case-sensitive policy `contains`
//! is how a learned `"Slack"` protected one path and not another.

use std::fs;
use std::path::PathBuf;

use apollo_engine::engine::audit_types::{BlockReason, DecisionReason};
use apollo_engine::engine::execute_actions::execute_actions;
use apollo_engine::engine::safety::{
    can_freeze, classify_protection_canonical, freeze_is_permitted, FreezeBlock, ProtectionLevel,
};
use apollo_engine::engine::types::{CapabilityReport, RootAction};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A name that is not hard-protected, not a Chromium family root, and not
/// a build tool — so the only reason to deny freeze is the learned policy.
const LEARNED_NAME: &str = "things";
const LEARNED_PATTERN: &str = "Things";

#[test]
fn signal_backend_rejects_new_stops_before_even_probing_a_pid() {
    use apollo_engine::engine::mediator::{BlockReason, Effect, Effector, SignalEffector};
    assert!(matches!(SignalEffector.apply(&Effect::SigStop {
        pid: i32::MAX as u32, start_sec: 1,
    }), Err(BlockReason::GateRejected { gate }) if gate == "freeze-crash-ownership-unavailable"));
}

#[cfg(target_os = "macos")]
#[test]
fn requester_crash_preserves_running_and_externally_stopped_children() {
    use apollo_engine::engine::{
        chromium_manager::ChromiumManager,
        mediator::{Effect, Effector, SignalEffector},
        process_identity::ProcessIdentity,
    };
    use std::os::unix::process::ExitStatusExt;
    const TEST_NAME: &str = "requester_crash_preserves_running_and_externally_stopped_children";
    const HELPER_TARGET: &str = "APOLLO_TEST_FREEZE_QUARANTINE_CHILD";
    if let Ok(target) = std::env::var(HELPER_TARGET) {
        let pid = target.parse().unwrap();
        let identity = ProcessIdentity::from_pid(pid).unwrap();
        assert!(SignalEffector
            .apply(&Effect::SigStop {
                pid,
                start_sec: identity.start_sec
            })
            .is_err());
        assert!(!ChromiumManager::freeze_renderer(&identity));
        // Simulate abrupt owner death, with no destructor or recovery callback.
        unsafe { libc::raise(libc::SIGKILL) };
        unreachable!();
    }
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = Child(
        std::process::Command::new("/bin/sleep")
            .arg("10")
            .spawn()
            .unwrap(),
    );
    let pid = child.0.id();
    let crash_requester = || {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST_NAME])
            .env(HELPER_TARGET, pid.to_string())
            .output()
            .unwrap();
        assert_eq!(result.status.signal(), Some(libc::SIGKILL), "{result:?}");
    };
    let stopped = || {
        let state = std::process::Command::new("/bin/ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        assert!(state.status.success());
        String::from_utf8_lossy(&state.stdout)
            .trim()
            .starts_with('T')
    };
    crash_requester();
    assert!(!stopped());
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGSTOP) }, 0);
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, &mut status, libc::WUNTRACED) },
        pid as i32
    );
    assert!(libc::WIFSTOPPED(status));
    crash_requester();
    assert!(stopped());
}

#[test]
fn learned_policy_protects_case_insensitively() {
    let policy = vec![LEARNED_PATTERN.to_string()];
    assert_eq!(
        classify_protection_canonical(LEARNED_NAME, &policy, None, false),
        ProtectionLevel::Unconditional,
        "canonical classifier is case-insensitive"
    );
    assert_eq!(
        freeze_is_permitted(LEARNED_NAME, &policy, None),
        Err(FreezeBlock::ProtectedProcess),
        "freeze chokepoint must use that same folding, not name.contains(pattern)"
    );
    assert_eq!(
        freeze_is_permitted(LEARNED_NAME, &[], None),
        Ok(()),
        "without the learned pattern the same name stays freezable"
    );
}

#[test]
fn chromium_family_cannot_be_frozen_through_the_chokepoint() {
    assert!(!can_freeze("Brave"));
    assert!(!can_freeze("Brave Helper (Renderer)"));
    assert_eq!(
        freeze_is_permitted("Brave Helper (Renderer)", &[], None),
        Err(FreezeBlock::CapabilityForbidden)
    );
}

#[test]
fn freeze_renderer_asks_the_chokepoint_before_sigstop() {
    let src =
        fs::read_to_string(repo_root().join("crates/apollo-engine/src/engine/chromium_manager.rs"))
            .expect("chromium_manager.rs");
    let fn_start = src
        .find("pub fn freeze_renderer")
        .expect("freeze_renderer exists");
    let body = &src[fn_start..];
    let kill_at = body
        .find("libc::kill")
        .expect("freeze_renderer still issues libc::kill");
    let permit_at = body
        .find("freeze_is_permitted")
        .expect("freeze_renderer must ask freeze_is_permitted");
    assert!(
        permit_at < kill_at,
        "freeze_is_permitted must sit upstream of libc::kill in freeze_renderer"
    );
}

#[test]
fn thermal_turbo_and_chromium_tick_ask_the_chokepoint_before_sigstop() {
    let thermal =
        fs::read_to_string(repo_root().join("src/bin/apollo-optimizerd/daemon_thermal_freeze.rs"))
            .expect("thermal");
    let kill_at = thermal
        .find("libc::kill")
        .expect("thermal must still contain libc::kill");
    let permit_at = thermal
        .find("freeze_is_permitted")
        .expect("thermal must call freeze_is_permitted");
    assert!(
        permit_at < kill_at,
        "thermal: freeze_is_permitted must appear before libc::kill"
    );

    // Display turbo used to SIGSTOP; CognitiveCore is now the unique freeze
    // producer. Turbo may still consult the chokepoint to skip candidates,
    // but it must not issue kill.
    let turbo =
        fs::read_to_string(repo_root().join("src/bin/apollo-optimizerd/daemon_turbo_manager.rs"))
            .expect("turbo");
    assert!(
        !turbo.contains("libc::kill"),
        "turbo must not SIGSTOP; CognitiveCore is the unique freeze producer"
    );
    assert!(
        turbo.contains("freeze_is_permitted"),
        "turbo must still consult freeze_is_permitted when skipping candidates"
    );
    assert!(
        turbo.contains("CognitiveCore is the unique freeze producer"),
        "turbo must refuse freeze actuation at the unique-producer seam"
    );

    let tick =
        fs::read_to_string(repo_root().join("src/bin/apollo-optimizerd/daemon_chromium_tick.rs"))
            .expect("chromium tick");
    let call_at = tick
        .find("ChromiumManager::freeze_renderer")
        .expect("tick still calls freeze_renderer");
    let permit_at = tick
        .find("freeze_is_permitted")
        .expect("tick must call freeze_is_permitted");
    assert!(
        permit_at < call_at,
        "chromium tick: freeze_is_permitted must sit upstream of freeze_renderer"
    );
}

#[test]
fn quarantine_windowserver_does_not_signal() {
    let journal = std::env::temp_dir().join("apollo-test-quarantine-windowserver.jsonl");
    let mut frozen = std::collections::HashSet::new();
    let caps = CapabilityReport {
        can_taskpolicy: false,
        can_sysctl: false,
        can_memorystatus: false,
        can_memory_pressure_send: false,
        can_mdutil: false,
        can_tmutil: false,
        is_root: false,
        p_core_count: Some(8),
        e_core_count: Some(4),
        unavailable: vec![],
        memorystatus_probe: None,
        task_for_pid_probe: None,
    };
    let outcomes = execute_actions(
        vec![RootAction::QuarantineDaemon {
            daemon: "WindowServer".to_string(),
            active: true,
            reason: "must never SIGSTOP WindowServer".to_string(),
            decision_reason: DecisionReason::PressureContext,
        }],
        &caps,
        &journal,
        &mut frozen,
        &[],
        &[],
        None,
        None,
        false,
        0.0,
        0.0,
        None,
        0.0,
    );
    assert_eq!(
        outcomes.failures, 0,
        "protected quarantine is a skip, not a syscall failure"
    );
    assert!(
        matches!(
            outcomes.audit_traces.as_slice(),
            [apollo_engine::engine::audit_types::PolicyDecisionTrace {
                applied: false,
                block_reason: Some(BlockReason::ProtectedProcess),
                ..
            }]
        ),
        "got {:?}",
        outcomes.audit_traces
    );
}
