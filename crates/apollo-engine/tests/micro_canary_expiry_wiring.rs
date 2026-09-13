//! `MicroCanary::expire()` had no production caller: exhaustive grep shows
//! `.expire(` used only inside `micro_canary.rs`'s own tests and one test in
//! `microexperiment_lab.rs`. `arm_burst`/`offer_with_stratum` open
//! experiments, `settle_from_observed_receipt` and `censor` close known
//! shapes — but nothing abandoned an experiment whose arm never got a
//! matching disposition (e.g. its ledger decision ages out of the bounded
//! `recent`/`episodic` retention before its own `EXPERIMENT_HORIZON_CYCLES`
//! elapses, so `arm_for_ledger_id` never fires for it). With
//! `MAX_OPEN_GLOBAL = 2` / `MAX_OPEN_PER_FAMILY = 1`, one stuck experiment
//! occupies its family's only slot until a daemon restart — `MicroCanary` is
//! not persisted, so nothing else clears it.
//!
//! This is a source-seam test in `protection_contract.rs`'s convention: the
//! daemon binary is not reachable from an integration test in this crate, so
//! the wiring is asserted by reading the daemon's own source text rather
//! than by driving real cycles. It fails if the call site is deleted or
//! never added, but — as with `protection_contract.rs`'s wiring checks — it
//! cannot prove the site actually executes on a live daemon; that would need
//! a black-box test that starts the real binary and drives its socket.

const DAEMON_MAIN: &str = include_str!("../../../src/bin/apollo-optimizerd/main.rs");

#[test]
fn the_daemon_ages_out_open_micro_canary_experiments() {
    assert!(
        DAEMON_MAIN.matches("micro_canary").count() > 3,
        "sanity: micro_canary must still be wired into the daemon at all"
    );

    assert!(
        DAEMON_MAIN.contains(".expire(cycle_count)"),
        "MicroCanary::expire(cycle_count) must be called from the daemon's \
         per-cycle loop, or an experiment whose arm never resolves occupies \
         its MAX_OPEN_GLOBAL/MAX_OPEN_PER_FAMILY slot forever"
    );
}

/// The kill-switch pause `continue`s before the loop ever reaches the
/// ordinary canary settle block, so a canary left open when the switch
/// engages would never age out for as long as the pause lasts unless this
/// branch also calls `expire` before its own `continue`.
#[test]
fn the_kill_switch_pause_still_ages_out_open_experiments() {
    let branch_start = DAEMON_MAIN
        .find("if !dry_run && Path::new(kill_switch_path()).exists() {")
        .expect("the kill-switch branch exists at its documented shape");
    let wait_offset = DAEMON_MAIN[branch_start..]
        .find("wait_for_cycle_signal(&state.cycle_condvar, Duration::from_secs(5));")
        .expect("the kill-switch branch still ends by waiting on the cycle condvar");
    let branch = &DAEMON_MAIN[branch_start..branch_start + wait_offset];

    assert!(
        branch.contains(".expire(cycle_count)"),
        "the kill-switch branch must expire the micro-canary before its \
         continue, or an experiment left open when the switch engages never \
         ages out for as long as the pause lasts"
    );
}
