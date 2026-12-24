//! Durable unfreeze through the actuation broker and saga restore capability.
//! Direct SIGCONT helpers are classification-only on production paths.

use std::collections::HashMap;
use std::path::Path;

use apollo_engine::engine::actuation_broker::ActuationBroker;
use apollo_engine::engine::causal_saga::Digest;
use apollo_engine::engine::continuity::ContinuityGuardian;
use apollo_engine::engine::daemon_helpers::UnfreezeOutcome;
use apollo_engine::engine::daemon_state::SharedState;
use apollo_engine::engine::types::{CapabilityReport, FrozenEntry};

#[cfg(target_os = "macos")]
pub type SagaAuthority = (
    apollo_engine::engine::external_anchor_client::ExternalAnchorClient,
    Digest,
);

pub fn unfreeze_entries(
    entries: &HashMap<u32, FrozenEntry>,
    state: &SharedState,
    caps: &CapabilityReport,
    journal_path: &Path,
    dry_run: bool,
    guardian: &mut ContinuityGuardian,
    saga_authority: Option<&SagaAuthority>,
) -> UnfreezeOutcome {
    let _ = state;
    ActuationBroker::from_runtime(caps, dry_run).unfreeze_frozen_entries(
        entries,
        caps,
        journal_path,
        dry_run,
        guardian,
        saga_authority.map(|(client, key)| (client, key)),
        &[],
        &[],
    )
}
