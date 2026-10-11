//! # Daemon Warn Limits
//!
//! Mechanical cleanup for warn limits that were installed by an older daemon
//! generation. New adaptive warn-limit writes are intentionally retired until
//! the Unified Core has an exact typed intent/materialization contract for
//! `memorystatus_control` warn limits. This keeps the Core as the sole owner of
//! new adaptive mutations while preserving reversible cleanup on upgrade.

use std::collections::HashMap;

use apollo_engine::engine::jetsam_control;

/// Count down and clear previously installed warn limits. Clearing an old
/// restriction is recovery/cleanup, not a new adaptive optimization.
pub fn expire_warn_limits(warn_limit_pids: &mut HashMap<u32, u8>) {
    warn_limit_pids.retain(|&pid, countdown| {
        *countdown = countdown.saturating_sub(1);
        if *countdown == 0 {
            let _ = jetsam_control::set_warn_limit(pid, 0);
            false
        } else {
            true
        }
    });
}
