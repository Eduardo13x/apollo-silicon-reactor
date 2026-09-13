//! Process-scoped I/O policy requires a task port. Darwin `setpriority` can
//! background only the calling thread, not an arbitrary PID, so the public
//! fallback must abstain rather than issue an invalid syscall or use `nice`.

#![cfg(target_os = "macos")]

use apollo_engine::engine::io_tiering::{apply_io_tier, IOTier};
use std::process::{Command, Stdio};

/// A live child is still not authority to apply process-scoped Darwin I/O
/// policy without a task port. The fallback must be explicit about that.
#[test]
fn process_fallback_abstains_without_task_port() {
    let mut child = Command::new("/bin/sleep")
        .arg("10")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn /bin/sleep");
    let pid = child.id();

    let throttled = apply_io_tier(pid, IOTier::Throttle);
    let restored = apply_io_tier(pid, IOTier::Standard);

    let _ = child.kill();
    let _ = child.wait();

    assert!(
        !throttled,
        "without a task port the fallback must abstain rather than fake a tier"
    );
    assert!(
        !restored,
        "a missing task port must not turn restoration into a nice-based mutation"
    );
}

/// All fallback tiers have the same explicit abstention behavior.
#[test]
fn every_fallback_tier_abstains_without_task_port() {
    let mut child = Command::new("/bin/sleep")
        .arg("10")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn /bin/sleep");
    let pid = child.id();

    let results: Vec<(IOTier, bool)> = [
        IOTier::Interactive,
        IOTier::Standard,
        IOTier::Utility,
        IOTier::Throttle,
        IOTier::Passive,
    ]
    .into_iter()
    .map(|tier| (tier, apply_io_tier(pid, tier)))
    .collect();

    let _ = child.kill();
    let _ = child.wait();

    let applied: Vec<&IOTier> = results
        .iter()
        .filter(|(_, ok)| *ok)
        .map(|(tier, _)| tier)
        .collect();
    assert!(
        applied.is_empty(),
        "fallback reported process authority it does not possess: {applied:?}"
    );
}
