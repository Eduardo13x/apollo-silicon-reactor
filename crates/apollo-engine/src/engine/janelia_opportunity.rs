//! `JaneliaOpportunity` — the one decision context Janelia is allowed to see.
//!
//! # What an opportunity is
//!
//! A coherent four-tuple taken from the production decision seam, not
//! assembled beside it:
//!
//! - the **candidate** [`RootAction`] `decide_actions` actually emitted,
//! - the [`ActionContext`] that same call site had already built for it,
//! - the [`WorldIdentity`] the cycle was decided under,
//! - the [`DecisionId`] it will become once the ledger allocates one.
//!
//! Nothing here computes a context. [`JaneliaOpportunity::observe`] takes an
//! `&ActionContext` and copies it verbatim; there is no constructor that
//! builds one from a snapshot. That is the whole point: an observation made
//! against a re-derived context is an observation of a different decision,
//! and no later evaluation could tell the two apart.
//!
//! # Scope — which decision classes Janelia may participate in
//!
//! The circuit behind Janelia is the *MaleCNS* right mushroom body
//! (ALPN→KC→MBON, see [`crate::engine::malecns_circuit`]). Its biological
//! function is associative: a high-dimensional sensory context is bound to a
//! valence, and the MBON readout expresses approach or avoid. The only
//! hypothesis it can defensibly carry here is the same shape — *does this
//! combination of signals, on this target, precede an incident?* — which is
//! also exactly what [`crate::engine::associative_survival`] already
//! forecasts ("incident in the next 30s").
//!
//! In scope, therefore: [`RootAction::FreezeProcess`] and
//! [`RootAction::ThrottleProcess`] **as emitted from the extreme-pressure
//! candidate loop in `decide_actions`**. Those two share one seam, one ranked
//! candidate pool, and one per-candidate `ActionContext` carrying the
//! multi-signal vector (pressure, swap, thrashing, `p_oom_30s`, `p_jank_60s`,
//! hot-page fraction, WSS, learned yield, imagined margin) that a
//! context-pattern / signal-combination hypothesis needs. They are also the
//! only production decisions whose outcome is observable per target.
//!
//! Out of scope, and why — a class is excluded because no such hypothesis
//! applies to it, never because it was inconvenient:
//!
//! - `SetSysctl`, `ToggleSpotlight`, `QuarantineDaemon` — system-wide knobs
//!   owned by their own governors. There is no per-target association to
//!   learn; the "context" is the whole machine.
//! - `BoostProcess` — emitted by foreground/display identity rules. The
//!   decision is a lookup ("is this the app the user is in front of"), not a
//!   pattern over combined signals.
//! - `UnfreezeProcess` — TTL and cooldown bookkeeping, driven by elapsed
//!   time, which is precisely the kind of evidence this campaign refuses to
//!   let stand on its own.
//! - `SetThreadQoS` — hardware-topology routing, decided from core counts.
//! - `SetMemorystatus` — the closest miss. The B.6 cooperation arm selects
//!   the *same* candidates under the *same* gates, so the hypothesis would
//!   fit; but that arm returns before the per-candidate `ActionContext`
//!   exists, and synthesizing one for it is the parallel data path this
//!   module refuses to create. It becomes eligible if and when that arm
//!   builds a real context.
//!
//! # Authority
//!
//! None. An opportunity is a record of what Apollo decided, made after the
//! action was already chosen and pushed. It is carried out of `decide_actions`
//! on [`DecisionOutput`](crate::engine::decide_actions::DecisionOutput)
//! alongside the existing observability fields, and no execution path reads
//! it.

use crate::engine::action_policy::ActionContext;
use crate::engine::decision_ledger::DecisionId;
use crate::engine::types::RootAction;
use crate::engine::world_state::WorldIdentity;

/// Whether a candidate action belongs to a decision class Janelia may form a
/// hypothesis about. See the module docs for the reasoning behind each class.
///
/// Kept separate from [`JaneliaOpportunity::observe`] so the decision loop can
/// count in-scope opportunities even on a cycle where Janelia never runs —
/// the distinction J5 needs between "saw nothing" and "was never invoked".
pub fn in_janelia_scope(candidate: &RootAction) -> bool {
    matches!(
        candidate,
        RootAction::FreezeProcess { .. } | RootAction::ThrottleProcess { .. }
    )
}

/// One in-scope candidate action, with the context and world it was decided
/// in. Constructed only by [`JaneliaOpportunity::observe`].
#[derive(Debug, Clone)]
pub struct JaneliaOpportunity {
    candidate: RootAction,
    context: ActionContext,
    identity: WorldIdentity,
    decision_id: Option<DecisionId>,
}

impl JaneliaOpportunity {
    /// Record an opportunity from a decision that has already been made.
    ///
    /// Returns `None` — no observation, rather than a defaulted one — when
    /// either:
    ///
    /// - the candidate is out of scope ([`in_janelia_scope`]), or
    /// - the cycle published no [`WorldIdentity`]. An observation that cannot
    ///   name the world it was made in can never be evaluated against an
    ///   outcome later (J4's `revision-mismatch` check has nothing to compare),
    ///   so the seam fails closed here instead of inventing an identity.
    ///
    /// `context` is copied as given. This function performs no derivation.
    pub fn observe(
        candidate: &RootAction,
        context: &ActionContext,
        identity: Option<WorldIdentity>,
    ) -> Option<Self> {
        if !in_janelia_scope(candidate) {
            return None;
        }
        Some(Self {
            candidate: candidate.clone(),
            context: context.clone(),
            identity: identity?,
            decision_id: None,
        })
    }

    /// The action Apollo emitted, verbatim.
    pub fn candidate(&self) -> &RootAction {
        &self.candidate
    }

    /// The context the decision was made in — the same value the gate tower
    /// and the shadow scorer saw for this candidate.
    pub fn context(&self) -> &ActionContext {
        &self.context
    }

    /// The world this decision belongs to.
    pub fn identity(&self) -> WorldIdentity {
        self.identity
    }

    /// The ledger identity this decision will carry. `None` at the decision
    /// seam: the [`DecisionId`] is allocated downstream, when the proposal
    /// reaches the ledger.
    pub fn decision_id(&self) -> Option<DecisionId> {
        self.decision_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audit_types::DecisionReason;

    fn freeze() -> RootAction {
        RootAction::freeze(1, "candidate", "r", DecisionReason::PressureContext)
    }

    #[test]
    fn scope_covers_the_two_candidate_loop_classes_and_nothing_else() {
        assert!(in_janelia_scope(&freeze()));
        assert!(in_janelia_scope(&RootAction::throttle(
            1,
            "candidate",
            true,
            "r",
            DecisionReason::PressureContext,
        )));
        assert!(!in_janelia_scope(&RootAction::toggle_spotlight(
            false,
            "r",
            DecisionReason::PressureContext,
        )));
        assert!(!in_janelia_scope(&RootAction::set_memorystatus(
            1,
            -1,
            "r",
            DecisionReason::PressureContext,
        )));
    }
}
