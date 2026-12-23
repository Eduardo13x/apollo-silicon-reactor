//! Prospective allocation for **offline** Lab preparation, never an actuator gate.
//! An independent seed drawn once from OS entropy is committed before any
//! outcome. Replaying the plan reproduces all subsequent pair assignments.
//! The mixed pseudorandom draws are not cryptographic proof of randomness.

use crate::engine::exploration_scheduler::ExplorationOrigin;
use crate::engine::microexperiment_lab::{LabPhase, PairId, PairOrder};
use serde::{Deserialize, Serialize};
use std::io::Read;

const VERSION: u16 = 1;
const ORDER_DOMAIN: u64 = 0x5041_4952_4f52_4452;
const COHORT_DOMAIN: u64 = 0x434f_484f_5254_3131;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LabPartition {
    Train,
    Holdout,
}

/// This plan may be constructed by a deliberate, offline simulation caller.
/// Holding a plan is not permission to open a Lab experiment. The production
/// runtime neither creates nor arms it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabRandomizationPlan {
    origin: ExplorationOrigin,
    epoch: u64,
    seed: [u64; 2],
    algorithm: u16,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabAllocationReceipt {
    pub version: u16,
    pub pair_id: PairId,
    pub origin: ExplorationOrigin,
    pub epoch: u64,
    pub stratum_hash: u64,
    pub order: PairOrder,
    pub partition: LabPartition,
    /// A reproducible checksum, not a cryptographic precommitment.
    pub seed_fingerprint: u64,
    /// Binds every allocation input, not merely the two low-entropy draws.
    /// Public, reproducible integrity check (NOT a digital signature).
    pub assignment_commitment: u64,
}

fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl LabRandomizationPlan {
    pub fn for_simulation(origin: ExplorationOrigin, epoch: u64, seed: [u64; 2]) -> Option<Self> {
        let plan = Self {
            origin,
            epoch,
            seed,
            algorithm: VERSION,
        };
        plan.valid().then_some(plan)
    }

    /// OS entropy is obtained at explicit setup time and never silently
    /// substituted with a clock, counter, or deterministic test fixture.
    pub fn from_os_entropy_for_simulation(
        origin: ExplorationOrigin,
        epoch: u64,
    ) -> std::io::Result<Self> {
        let mut bytes = [0u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let seed = [
            u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
            u64::from_le_bytes(bytes[8..].try_into().expect("8 bytes")),
        ];
        Self::for_simulation(origin, epoch, seed).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid randomized plan")
        })
    }

    pub fn valid(self) -> bool {
        self.algorithm == VERSION
            && self.origin.is_known()
            && self.epoch != 0
            && self.seed != [0, 0]
    }

    pub fn origin(self) -> ExplorationOrigin {
        self.origin
    }
    pub fn epoch(self) -> u64 {
        self.epoch
    }

    pub fn fingerprint(self) -> u64 {
        mix64(
            self.seed[0]
                ^ mix64(self.seed[1] ^ 0x93a1_976b_5f2c_880d)
                ^ self.origin.installation_id.rotate_left(17)
                ^ self.epoch.rotate_left(7),
        )
    }

    pub fn allocate(self, pair_id: PairId, stratum_hash: u64) -> Option<LabAllocationReceipt> {
        if !self.valid()
            || pair_id.0 >> 64 != u128::from(self.origin.installation_id)
            || pair_id.0 as u64 == 0
            || stratum_hash == 0
        {
            return None;
        }
        let pair = pair_id.0 as u64;
        let domain = self.seed[0]
            ^ mix64(self.seed[1])
            ^ mix64(self.origin.installation_id)
            ^ self.epoch.rotate_left(9)
            ^ mix64(pair)
            ^ stratum_hash.rotate_left(17);
        let order = if mix64(domain ^ ORDER_DOMAIN) & 1 == 0 {
            PairOrder::ControlThenTreatment
        } else {
            PairOrder::TreatmentThenControl
        };
        let partition = if mix64(domain ^ COHORT_DOMAIN) & 3 == 0 {
            LabPartition::Holdout
        } else {
            LabPartition::Train
        };
        Some(LabAllocationReceipt {
            version: VERSION,
            pair_id,
            origin: self.origin,
            epoch: self.epoch,
            stratum_hash,
            order,
            partition,
            seed_fingerprint: self.fingerprint(),
            assignment_commitment: mix64(domain ^ 0x41_53_53_49_47_4e_4d_54),
        })
    }

    pub fn verifies(self, receipt: &LabAllocationReceipt) -> bool {
        self.allocate(receipt.pair_id, receipt.stratum_hash)
            .as_ref()
            == Some(receipt)
    }
}

impl LabAllocationReceipt {
    pub fn structural_valid(self) -> bool {
        self.version == VERSION
            && self.origin.is_known()
            && self.epoch != 0
            && self.pair_id.0 >> 64 == u128::from(self.origin.installation_id)
            && self.pair_id.0 as u64 != 0
            && self.stratum_hash != 0
            && self.seed_fingerprint != 0
            && self.assignment_commitment != 0
    }
    /// A real control and a real treatment must be allocated to the same
    /// cohort; the cohort never implies a control or a treatment.
    pub fn first_arm(self) -> crate::engine::microexperiment_lab::ArmKind {
        match self.order {
            PairOrder::ControlThenTreatment => crate::engine::microexperiment_lab::ArmKind::Control,
            PairOrder::TreatmentThenControl => {
                crate::engine::microexperiment_lab::ArmKind::Treatment
            }
        }
    }
    pub fn phase_eligible(self, phase: LabPhase) -> bool {
        self.structural_valid() && phase != LabPhase::Shadow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::exploration_scheduler::HardwareIdentity;
    fn origin() -> ExplorationOrigin {
        ExplorationOrigin {
            installation_id: 0xa110,
            hardware: HardwareIdentity {
                p_core_count: 4,
                e_core_count: 4,
                ram_gib: 16,
            },
        }
    }
    #[test]
    fn seeded_plan_is_reproducible_independent_and_bounded() {
        let a = LabRandomizationPlan::for_simulation(origin(), 7, [11, 23]).unwrap();
        let b = LabRandomizationPlan::for_simulation(origin(), 7, [11, 23]).unwrap();
        let other = LabRandomizationPlan::for_simulation(origin(), 7, [29, 31]).unwrap();
        let mut orders = [0_u64; 2];
        let mut cohorts = [0_u64; 2];
        let mut different = 0_u64;
        for seq in 1..=1024_u128 {
            let id = PairId((u128::from(origin().installation_id) << 64) | seq);
            let r = a.allocate(id, 0xabc).unwrap();
            assert_eq!(Some(r), b.allocate(id, 0xabc));
            assert!(a.verifies(&r));
            assert!(!other.verifies(&r));
            orders[usize::from(r.order == PairOrder::TreatmentThenControl)] += 1;
            cohorts[usize::from(r.partition == LabPartition::Holdout)] += 1;
            different += u64::from(other.allocate(id, 0xabc).unwrap().order != r.order);
        }
        assert!(orders.into_iter().all(|n| (400..=625).contains(&n)));
        assert!(cohorts[1] > 175 && cohorts[1] < 345);
        assert!(different > 400 && different < 625);
    }
    #[test]
    fn cannot_relabel_origin_epoch_stratum_or_partition_after_emission() {
        let plan = LabRandomizationPlan::for_simulation(origin(), 7, [11, 23]).unwrap();
        let id = PairId((u128::from(origin().installation_id) << 64) | 3);
        let receipt = plan.allocate(id, 99).unwrap();
        let mut forged = receipt;
        forged.partition = if receipt.partition == LabPartition::Train {
            LabPartition::Holdout
        } else {
            LabPartition::Train
        };
        assert!(!plan.verifies(&forged));
        forged = receipt;
        forged.epoch = 8;
        assert!(!plan.verifies(&forged));
        forged = receipt;
        forged.stratum_hash = 100;
        assert!(!plan.verifies(&forged));
        assert!(LabRandomizationPlan::for_simulation(origin(), 0, [11, 23]).is_none());
        assert!(LabRandomizationPlan::for_simulation(origin(), 7, [0, 0]).is_none());
    }
}
