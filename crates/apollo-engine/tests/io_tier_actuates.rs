//! `apply_io_tier` is the only knob a non-aggressive throttle actually moves —
//! the scheduling, latency and throughput tiers it sets are each that knob's
//! own default, so they never mutate anything. Three weeks of production:
//! 1535 throttles, every one `aggressive: false`, every one `success: false`.
//!
//! The call was `setpriority(PRIO_DARWIN_BG, pid, 1)`. `PRIO_DARWIN_BG`
//! (0x1000) is a priority *value*, not a `which` selector, so it was being
//! passed in the wrong slot and Darwin returned EINVAL for every process,
//! including the caller's own. Measured 2026-09-06:
//!
//! ```text
//! setpriority(PRIO_DARWIN_BG, pid, 1)                  rc=-1  EINVAL
//! setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG) rc=0   OK
//! ```
//!
//! No unit test could have caught it: the function returns `bool` and every
//! caller treats `false` as "already in that state".

#![cfg(target_os = "macos")]

use apollo_engine::engine::io_tiering::{apply_io_tier, IOTier};
use std::process::{Command, Stdio};

/// Spawns a real child and asks the kernel to background it. A syscall that
/// cannot succeed on a live process we own is not a tiering policy.
#[test]
fn backgrounding_a_live_child_actually_succeeds() {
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
        throttled,
        "PRIO_DARWIN_BG on a live child must succeed; EINVAL here is the \
         argument order, not a permission"
    );
    assert!(
        restored,
        "the throttle must be reversible — a tier we cannot lift is a leak"
    );
}

/// Every tier has to reach the kernel, or the ones that do not are silent
/// no-ops wearing a policy name.
#[test]
fn every_tier_reaches_the_kernel() {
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

    let failed: Vec<&IOTier> = results
        .iter()
        .filter(|(_, ok)| !ok)
        .map(|(tier, _)| tier)
        .collect();
    assert!(
        failed.is_empty(),
        "these tiers never reach the kernel: {failed:?}"
    );
}
