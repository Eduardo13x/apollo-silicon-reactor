//! Bounded causal protocol. The caller supplies independently trusted identity,
//! initial state, anchor key and expected final commitment. Digests bind bytes;
//! producers remain responsible for proving the semantics of their transformations.
use super::proof_chain::{sha256, ChainLink, GENESIS_DIGEST};

pub type Digest = [u8; 32];
pub const MAX_EVENTS: u64 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SagaStage {
    Observed = 1,
    Proposed = 2,
    Decided = 3,
    Materialized = 4,
    Executed = 5,
    Outcome = 6,
    Learned = 7,
    Rejected = 8,
    Failed = 9,
    Compensated = 10,
}

impl SagaStage {
    fn allows(self, next: Self) -> bool {
        use SagaStage::*;
        matches!(
            (self, next),
            (Observed, Proposed | Rejected | Failed)
                | (Proposed, Decided | Rejected | Failed)
                | (Decided, Materialized | Rejected | Failed)
                | (Materialized, Executed | Rejected | Failed)
                | (Executed, Outcome | Failed)
                | (Outcome, Learned | Failed)
                | (Failed, Compensated)
        )
    }
    pub fn terminal(self) -> bool {
        matches!(self, Self::Learned | Self::Rejected | Self::Compensated)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SagaError {
    Identity,
    Transition,
    Continuity,
    InvalidEvidence,
    Capacity,
    Chain,
    Anchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SagaEvent {
    pub stage: SagaStage,
    pub input: Digest,
    pub output: Digest,
    pub evidence: Digest,
    pub link: ChainLink,
}

fn payload(
    identity: Digest,
    stage: SagaStage,
    input: Digest,
    output: Digest,
    evidence: Digest,
) -> Vec<u8> {
    let mut bytes = b"apollo-causal-event-v1\0".to_vec();
    bytes.extend_from_slice(&identity);
    bytes.push(stage as u8);
    bytes.extend_from_slice(&input);
    bytes.extend_from_slice(&output);
    bytes.extend_from_slice(&evidence);
    bytes
}

/// A symmetric authentication key must be provisioned outside the event log.
pub(crate) fn hmac(key: &Digest, message: &[u8]) -> Digest {
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in key.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    inner.extend_from_slice(message);
    outer.extend_from_slice(&sha256(&inner));
    sha256(&outer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthenticatedAnchor {
    pub identity: Digest,
    pub initial: Digest,
    pub count: u64,
    pub head: Digest,
    pub output: Digest,
    pub stage: SagaStage,
    pub tag: Digest,
}

impl AuthenticatedAnchor {
    fn bytes(&self) -> Vec<u8> {
        let mut bytes = b"apollo-causal-anchor-v1\0".to_vec();
        bytes.extend_from_slice(&self.identity);
        bytes.extend_from_slice(&self.initial);
        bytes.extend_from_slice(&self.count.to_be_bytes());
        bytes.extend_from_slice(&self.head);
        bytes.extend_from_slice(&self.output);
        bytes.push(self.stage as u8);
        bytes
    }
    pub fn verifies(&self, key: &Digest) -> bool {
        if *key == GENESIS_DIGEST {
            return false;
        }
        let expected = hmac(key, &self.bytes());
        expected
            .iter()
            .zip(self.tag.iter())
            .fold(0u8, |acc, (a, b)| acc | (*a ^ *b))
            == 0
    }
}

#[derive(Debug)]
pub struct CausalSaga {
    identity: Digest,
    initial: Digest,
    output: Digest,
    stage: Option<SagaStage>,
    count: u64,
    head: Digest,
}

impl CausalSaga {
    pub fn new(identity: Digest, initial: Digest) -> Result<Self, SagaError> {
        if identity == GENESIS_DIGEST || initial == GENESIS_DIGEST {
            return Err(SagaError::Identity);
        }
        Ok(Self {
            identity,
            initial,
            output: initial,
            stage: None,
            count: 0,
            head: GENESIS_DIGEST,
        })
    }
    pub fn stage(&self) -> Option<SagaStage> {
        self.stage
    }
    pub fn output(&self) -> Digest {
        self.output
    }
    pub fn append(
        &mut self,
        stage: SagaStage,
        input: Digest,
        output: Digest,
        evidence: Digest,
    ) -> Result<SagaEvent, SagaError> {
        let link = ChainLink::compute(
            self.count,
            self.head,
            &payload(self.identity, stage, input, output, evidence),
        );
        let event = SagaEvent {
            stage,
            input,
            output,
            evidence,
            link,
        };
        self.accept(&event)?;
        Ok(event)
    }
    pub fn accept(&mut self, event: &SagaEvent) -> Result<(), SagaError> {
        if self.count >= MAX_EVENTS {
            return Err(SagaError::Capacity);
        }
        if !self.stage.map_or(event.stage == SagaStage::Observed, |s| {
            s.allows(event.stage)
        }) {
            return Err(SagaError::Transition);
        }
        if event.input != self.output {
            return Err(SagaError::Continuity);
        }
        if event.output == GENESIS_DIGEST || event.evidence == GENESIS_DIGEST {
            return Err(SagaError::InvalidEvidence);
        }
        event
            .link
            .verify(
                self.count,
                self.head,
                &payload(
                    self.identity,
                    event.stage,
                    event.input,
                    event.output,
                    event.evidence,
                ),
            )
            .map_err(|_| SagaError::Chain)?;
        self.count += 1;
        self.head = event.link.digest;
        self.output = event.output;
        self.stage = Some(event.stage);
        Ok(())
    }
    pub fn anchor(&self, key: &Digest) -> Result<AuthenticatedAnchor, SagaError> {
        if *key == GENESIS_DIGEST {
            return Err(SagaError::Anchor);
        }
        let mut anchor = AuthenticatedAnchor {
            identity: self.identity,
            initial: self.initial,
            count: self.count,
            head: self.head,
            output: self.output,
            stage: self.stage.ok_or(SagaError::Transition)?,
            tag: GENESIS_DIGEST,
        };
        anchor.tag = hmac(key, &anchor.bytes());
        Ok(anchor)
    }
    /// Replay requires the expected anchor from a separate trusted source.
    /// An older valid anchor must not be substituted for the current anchor.
    pub fn replay(
        identity: Digest,
        initial: Digest,
        events: &[SagaEvent],
        expected: &AuthenticatedAnchor,
        key: &Digest,
    ) -> Result<Self, SagaError> {
        if !expected.verifies(key)
            || expected.identity != identity
            || expected.initial != initial
            || expected.count != events.len() as u64
            || expected.count > MAX_EVENTS
        {
            return Err(SagaError::Anchor);
        }
        let mut saga = Self::new(identity, initial)?;
        for event in events {
            saga.accept(event)?;
        }
        if saga.anchor(key)? != *expected {
            return Err(SagaError::Anchor);
        }
        Ok(saga)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(n: u8) -> Digest {
        [n; 32]
    }
    #[test]
    fn replay_rejects_tampering_truncation_and_wrong_identity() {
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        let a = saga.append(SagaStage::Observed, d(2), d(3), d(9)).unwrap();
        let b = saga.append(SagaStage::Proposed, d(3), d(4), d(9)).unwrap();
        let anchor = saga.anchor(&d(8)).unwrap();
        assert!(CausalSaga::replay(d(1), d(2), &[a, b], &anchor, &d(8)).is_ok());
        assert!(CausalSaga::replay(d(1), d(2), &[a], &anchor, &d(8)).is_err());
        assert!(CausalSaga::replay(d(7), d(2), &[a, b], &anchor, &d(8)).is_err());
        assert!(CausalSaga::replay(d(1), d(2), &[b, a], &anchor, &d(8)).is_err());
        assert!(CausalSaga::replay(d(1), d(2), &[a, b], &anchor, &d(7)).is_err());
        let mut forged = b;
        forged.evidence[0] ^= 1;
        forged.link = ChainLink::compute(
            1,
            a.link.digest,
            &payload(
                d(1),
                forged.stage,
                forged.input,
                forged.output,
                forged.evidence,
            ),
        );
        assert!(CausalSaga::replay(d(1), d(2), &[a, forged], &anchor, &d(8)).is_err());
    }
    #[test]
    fn rejects_bypass_and_preserves_state_on_failure() {
        let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
        assert_eq!(
            saga.append(SagaStage::Executed, d(2), d(3), d(9)),
            Err(SagaError::Transition)
        );
        saga.append(SagaStage::Observed, d(2), d(3), d(9)).unwrap();
        assert_eq!(
            saga.append(SagaStage::Proposed, d(2), d(4), d(9)),
            Err(SagaError::Continuity)
        );
        assert_eq!(saga.output(), d(3));
        saga.append(SagaStage::Rejected, d(3), d(4), d(9)).unwrap();
        assert_eq!(
            saga.append(SagaStage::Learned, d(4), d(5), d(9)),
            Err(SagaError::Transition)
        );
    }
    #[test]
    fn complete_learning_and_compensation_paths() {
        for path in [
            vec![
                SagaStage::Observed,
                SagaStage::Proposed,
                SagaStage::Decided,
                SagaStage::Materialized,
                SagaStage::Executed,
                SagaStage::Outcome,
                SagaStage::Learned,
            ],
            vec![
                SagaStage::Observed,
                SagaStage::Proposed,
                SagaStage::Failed,
                SagaStage::Compensated,
            ],
        ] {
            let mut saga = CausalSaga::new(d(1), d(2)).unwrap();
            let mut events = Vec::new();
            for (i, stage) in path.into_iter().enumerate() {
                events.push(
                    saga.append(stage, d(i as u8 + 2), d(i as u8 + 3), d(9))
                        .unwrap(),
                );
            }
            assert!(saga.stage().unwrap().terminal());
            let anchor = saga.anchor(&d(8)).unwrap();
            assert!(CausalSaga::replay(d(1), d(2), &events, &anchor, &d(8)).is_ok());
        }
    }
}
