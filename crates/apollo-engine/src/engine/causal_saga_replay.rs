//! Independent verifier for persisted causal saga histories.
//!
//! This intentionally re-implements the transition and continuity checks rather
//! than calling `CausalSaga::accept`; it is a second implementation suitable for
//! auditing journals produced by the primary saga state machine.
use super::causal_saga::{AuthenticatedAnchor, Digest, SagaEvent, SagaStage, MAX_EVENTS};
use super::proof_chain::{ChainLink, GENESIS_DIGEST};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayViolation {
    InvalidTrust,
    IdentityMismatch,
    InitialStateMismatch,
    EventLimit,
    Sequence { index: u64 },
    PreviousDigest { index: u64 },
    EventDigest { index: u64 },
    IllegalTransition { index: u64 },
    InputDiscontinuity { index: u64 },
    EmptyOutputOrEvidence { index: u64 },
    AnchorCount,
    AnchorHead,
    AnchorOutput,
    AnchorStage,
}

impl std::fmt::Display for ReplayViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "causal replay violation: {self:?}")
    }
}
impl std::error::Error for ReplayViolation {}

fn transition(previous: Option<SagaStage>, next: SagaStage) -> bool {
    use SagaStage::*;
    matches!(
        (previous, next),
        (None, Observed)
            | (Some(Observed), Proposed | Rejected | Failed)
            | (Some(Proposed), Decided | Rejected | Failed)
            | (Some(Decided), Materialized | Rejected | Failed)
            | (Some(Materialized), Executed | Rejected | Failed)
            | (Some(Executed), Outcome | Failed)
            | (Some(Outcome), Learned | Failed)
            | (Some(Failed), Compensated)
    )
}

fn event_bytes(identity: Digest, event: &SagaEvent) -> Vec<u8> {
    let mut bytes = b"apollo-causal-event-v1\0".to_vec();
    bytes.extend_from_slice(&identity);
    bytes.push(event.stage as u8);
    bytes.extend_from_slice(&event.input);
    bytes.extend_from_slice(&event.output);
    bytes.extend_from_slice(&event.evidence);
    bytes
}

/// Verify the event sequence against a separately provisioned authenticated
/// anchor. Returns the final state only after every independent invariant holds.
pub fn verify(
    identity: Digest,
    initial: Digest,
    events: &[SagaEvent],
    trusted: &AuthenticatedAnchor,
    key: &Digest,
) -> Result<(Digest, SagaStage), ReplayViolation> {
    if !trusted.verifies(key) {
        return Err(ReplayViolation::InvalidTrust);
    }
    if trusted.identity != identity {
        return Err(ReplayViolation::IdentityMismatch);
    }
    if trusted.initial != initial {
        return Err(ReplayViolation::InitialStateMismatch);
    }
    if events.len() as u64 > MAX_EVENTS {
        return Err(ReplayViolation::EventLimit);
    }
    if trusted.count != events.len() as u64 {
        return Err(ReplayViolation::AnchorCount);
    }

    let mut head = GENESIS_DIGEST;
    let mut output = initial;
    let mut previous = None;
    for (position, event) in events.iter().enumerate() {
        let index = position as u64;
        if event.link.seq != index {
            return Err(ReplayViolation::Sequence { index });
        }
        if event.link.prev_digest != head {
            return Err(ReplayViolation::PreviousDigest { index });
        }
        if !transition(previous, event.stage) {
            return Err(ReplayViolation::IllegalTransition { index });
        }
        if event.input != output {
            return Err(ReplayViolation::InputDiscontinuity { index });
        }
        if event.output == GENESIS_DIGEST || event.evidence == GENESIS_DIGEST {
            return Err(ReplayViolation::EmptyOutputOrEvidence { index });
        }
        let payload = event_bytes(identity, event);
        let expected = ChainLink::compute(index, head, &payload);
        if expected.digest != event.link.digest {
            return Err(ReplayViolation::EventDigest { index });
        }
        head = expected.digest;
        output = event.output;
        previous = Some(event.stage);
    }
    let stage = previous.ok_or(ReplayViolation::AnchorStage)?;
    if head != trusted.head {
        return Err(ReplayViolation::AnchorHead);
    }
    if output != trusted.output {
        return Err(ReplayViolation::AnchorOutput);
    }
    if stage != trusted.stage {
        return Err(ReplayViolation::AnchorStage);
    }
    Ok((output, stage))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(n: u8) -> Digest {
        [n; 32]
    }
    fn history() -> (Vec<SagaEvent>, AuthenticatedAnchor) {
        let mut saga = super::super::causal_saga::CausalSaga::new(d(1), d(2)).unwrap();
        let events = [SagaStage::Observed, SagaStage::Proposed, SagaStage::Decided]
            .into_iter()
            .enumerate()
            .map(|(i, stage)| {
                saga.append(stage, d(i as u8 + 2), d(i as u8 + 3), d(9))
                    .unwrap()
            })
            .collect();
        let anchor = saga.anchor(&d(8)).unwrap();
        (events, anchor)
    }
    #[test]
    fn independently_replays_valid_history_and_reports_specific_tampering() {
        let (events, anchor) = history();
        assert_eq!(
            verify(d(1), d(2), &events, &anchor, &d(8)),
            Ok((d(5), SagaStage::Decided))
        );

        assert_eq!(
            verify(d(7), d(2), &events, &anchor, &d(8)),
            Err(ReplayViolation::IdentityMismatch)
        );
        assert_eq!(
            verify(d(1), d(3), &events, &anchor, &d(8)),
            Err(ReplayViolation::InitialStateMismatch)
        );
        assert_eq!(
            verify(d(1), d(2), &events[..2], &anchor, &d(8)),
            Err(ReplayViolation::AnchorCount)
        );
        assert_eq!(
            verify(d(1), d(2), &events, &anchor, &d(7)),
            Err(ReplayViolation::InvalidTrust)
        );

        let mut changed = events.clone();
        changed[1].output[0] ^= 1;
        assert_eq!(
            verify(d(1), d(2), &changed, &anchor, &d(8)),
            Err(ReplayViolation::EventDigest { index: 1 })
        );

        let mut reordered = events.clone();
        reordered.swap(0, 1);
        assert_eq!(
            verify(d(1), d(2), &reordered, &anchor, &d(8)),
            Err(ReplayViolation::Sequence { index: 0 })
        );

        let mut broken = events.clone();
        broken[1].input = d(77);
        broken[1].link =
            ChainLink::compute(1, broken[0].link.digest, &event_bytes(d(1), &broken[1]));
        let mut forged_anchor = anchor;
        // Even a freshly authenticated anchor cannot make a semantically broken chain valid.
        assert_eq!(
            verify(d(1), d(2), &broken, &forged_anchor, &d(8)),
            Err(ReplayViolation::InputDiscontinuity { index: 1 })
        );
        forged_anchor.tag[0] ^= 1;
        assert_eq!(
            verify(d(1), d(2), &events, &forged_anchor, &d(8)),
            Err(ReplayViolation::InvalidTrust)
        );
    }

    #[test]
    fn rejects_stage_skip_and_anchor_field_substitution() {
        let mut saga = super::super::causal_saga::CausalSaga::new(d(1), d(2)).unwrap();
        let event = saga.append(SagaStage::Observed, d(2), d(3), d(9)).unwrap();
        let anchor = saga.anchor(&d(8)).unwrap();
        let mut skipped = event;
        skipped.stage = SagaStage::Executed;
        skipped.link = ChainLink::compute(0, GENESIS_DIGEST, &event_bytes(d(1), &skipped));
        assert_eq!(
            verify(d(1), d(2), &[skipped], &anchor, &d(8)),
            Err(ReplayViolation::IllegalTransition { index: 0 })
        );
        let mut substituted = anchor;
        substituted.output = d(44);
        assert_eq!(
            verify(d(1), d(2), &[event], &substituted, &d(8)),
            Err(ReplayViolation::InvalidTrust)
        );
    }
}
