//! Predictions recorded before outcomes. Hindsight is a parse error.

use serde::{Deserialize, Serialize};

use crate::engine::jepa::{JepaVerdict, PredictionKind};

const MAX_OPEN: usize = 256;
const MAX_CLOSED: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictionRecord {
    pub id: u64,
    pub engine: String,
    pub model_version: u64,
    pub generation: u64,
    pub cycle: u64,
    pub unix_ms: u64,
    pub state_hash: u64,
    pub latent_hash: u64,
    pub candidate: String,
    pub kind: PredictionKind,
    pub horizon: u8,
    pub confidence: f64,
    pub uncertainty: f64,
    pub predicted: f64,
    pub observed: Option<f64>,
    pub error: Option<f64>,
    pub regime: f64,
    pub verdict: JepaVerdict,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PredictionLedger {
    #[serde(default)]
    censored_total: u64,
    next_id: u64,
    last_unix_ms: u64,
    open: Vec<PredictionRecord>,
    closed: Vec<PredictionRecord>,
}

impl PredictionLedger {
    /// Open windows belong to one uninterrupted observation timeline.
    pub fn begin_daemon_epoch(&mut self) {
        self.censor_open();
        self.last_unix_ms = 0;
    }

    pub fn censor_open(&mut self) {
        self.censored_total = self.censored_total.saturating_add(self.open.len() as u64);
        self.open.clear();
    }

    pub fn record(&mut self, mut record: PredictionRecord) -> Result<u64, &'static str> {
        if record.observed.is_some() || record.error.is_some() {
            return Err("hindsight");
        }
        if record.unix_ms == 0
            || record.horizon == 0
            || record.horizon > 32
            || !(0.0..=1.0).contains(&record.confidence)
            || !(0.0..=1.0).contains(&record.uncertainty)
            || !(0.0..=1.0).contains(&record.predicted)
            || !record.regime.is_finite()
        {
            return Err("non-finite");
        }
        if self.last_unix_ms > 0 && record.unix_ms < self.last_unix_ms {
            return Err("backwards-timestamp");
        }
        self.next_id = self.next_id.saturating_add(1);
        record.id = self.next_id;
        self.last_unix_ms = record.unix_ms;
        self.open.push(record);
        if self.open.len() > MAX_OPEN {
            self.open.remove(0);
            self.censored_total = self.censored_total.saturating_add(1);
        }
        Ok(self.next_id)
    }

    pub fn observe(
        &mut self,
        id: u64,
        observed: f64,
        now_cycle: u64,
    ) -> Result<&PredictionRecord, &'static str> {
        if !(0.0..=1.0).contains(&observed) {
            return Err("non-finite");
        }
        let index = self
            .open
            .iter()
            .position(|record| record.id == id)
            .ok_or("unknown-prediction")?;
        if now_cycle < self.open[index].cycle {
            return Err("backwards-timestamp");
        }
        let due_cycle = self.open[index]
            .cycle
            .saturating_add(u64::from(self.open[index].horizon));
        if now_cycle < due_cycle {
            return Err("not-due");
        }
        if now_cycle > due_cycle {
            self.open.remove(index);
            self.censored_total = self.censored_total.saturating_add(1);
            return Err("stale");
        }
        let mut record = self.open.remove(index);
        record.observed = Some(observed);
        record.error = Some((observed - record.predicted).abs().min(1.0));
        self.closed.push(record);
        if self.closed.len() > MAX_CLOSED {
            self.closed.remove(0);
        }
        Ok(self.closed.last().expect("just pushed"))
    }

    pub fn get(&self, id: u64) -> Option<&PredictionRecord> {
        self.open
            .iter()
            .chain(self.closed.iter())
            .find(|record| record.id == id)
    }

    pub fn due_ids(&self, now_cycle: u64) -> Vec<u64> {
        self.open
            .iter()
            .filter(|record| now_cycle >= record.cycle.saturating_add(u64::from(record.horizon)))
            .map(|record| record.id)
            .collect()
    }

    pub fn open_len(&self) -> usize {
        self.open.len()
    }

    pub fn latest_closed(&self) -> Option<&PredictionRecord> {
        self.closed.last()
    }

    pub fn closed(&self) -> &[PredictionRecord] {
        &self.closed
    }

    pub fn predicted_before_outcome(&self, id: u64) -> bool {
        self.get(id)
            .is_some_and(|record| record.observed.is_some() && record.id > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::jepa::JepaVerdict;

    fn record(cycle: u64, unix_ms: u64) -> PredictionRecord {
        PredictionRecord {
            id: 0,
            engine: "jepa".to_string(),
            model_version: 1,
            generation: 0,
            cycle,
            unix_ms,
            state_hash: 1,
            latent_hash: 2,
            candidate: "noop".to_string(),
            kind: PredictionKind::Observational,
            horizon: 2,
            confidence: 0.4,
            uncertainty: 0.6,
            predicted: 0.3,
            observed: None,
            error: None,
            regime: 0.2,
            verdict: JepaVerdict::Unknown,
        }
    }

    #[test]
    fn rejects_hindsight_at_record_time() {
        let mut ledger = PredictionLedger::default();
        let mut poisoned = record(1, 1000);
        poisoned.observed = Some(0.1);
        assert_eq!(ledger.record(poisoned).unwrap_err(), "hindsight");
    }

    #[test]
    fn rejects_backwards_timestamps() {
        let mut ledger = PredictionLedger::default();
        ledger.record(record(2, 2000)).unwrap();
        assert_eq!(
            ledger.record(record(3, 1000)).unwrap_err(),
            "backwards-timestamp"
        );
    }

    #[test]
    fn stale_observe_is_refused() {
        let mut ledger = PredictionLedger::default();
        let id = ledger.record(record(1, 1000)).unwrap();
        assert_eq!(ledger.observe(id, 0.4, 80).unwrap_err(), "stale");
    }

    #[test]
    fn outcome_attaches_only_after_record() {
        let mut ledger = PredictionLedger::default();
        let id = ledger.record(record(1, 1000)).unwrap();
        assert!(ledger.get(id).unwrap().observed.is_none());
        ledger.observe(id, 0.35, 3).unwrap();
        assert!(ledger.predicted_before_outcome(id));
    }

    #[test]
    fn integrity_epoch_censors_only_unfinished_predictions_and_preserves_ids() {
        let mut ledger = PredictionLedger::default();
        let measured = ledger.record(record(100, 1000)).unwrap();
        ledger.observe(measured, 0.4, 102).unwrap();
        let unfinished = ledger.record(record(103, 2000)).unwrap();
        ledger.begin_daemon_epoch();
        assert_eq!(ledger.open_len(), 0);
        assert_eq!(ledger.censored_total, 1);
        ledger.begin_daemon_epoch();
        assert_eq!(ledger.censored_total, 1);
        assert!(ledger.get(measured).unwrap().observed.is_some());
        assert!(ledger.get(unfinished).is_none());
        let current = ledger.record(record(1, 3000)).unwrap();
        assert!(current > unfinished);
    }

    #[test]
    fn bounded_predictions_must_precede_exactly_their_future_labels() {
        let mut ledger = PredictionLedger::default();
        for altered in [
            PredictionRecord {
                horizon: 0,
                ..record(1, 1000)
            },
            PredictionRecord {
                horizon: 33,
                ..record(1, 1000)
            },
            PredictionRecord {
                confidence: f64::NAN,
                ..record(1, 1000)
            },
            PredictionRecord {
                uncertainty: 1.1,
                ..record(1, 1000)
            },
            PredictionRecord {
                predicted: -0.1,
                ..record(1, 1000)
            },
        ] {
            assert_eq!(ledger.record(altered), Err("non-finite"));
        }
        let id = ledger.record(record(10, 1000)).unwrap();
        assert_eq!(ledger.observe(id, 0.2, 11).unwrap_err(), "not-due");
        assert_eq!(ledger.open_len(), 1);
        assert_eq!(ledger.observe(id, f64::NAN, 12).unwrap_err(), "non-finite");
        assert_eq!(ledger.open_len(), 1);
        assert_eq!(ledger.observe(id, 0.4, 12).unwrap().cycle, 10);
        assert_eq!(
            ledger.observe(id, 0.4, 12).unwrap_err(),
            "unknown-prediction"
        );
        let missed = ledger.record(record(20, 2000)).unwrap();
        assert_eq!(ledger.observe(missed, 0.4, 23).unwrap_err(), "stale");
        assert_eq!(ledger.open_len(), 0);
        assert!(ledger.get(missed).is_none());
        assert_eq!(ledger.censored_total, 1);
    }

    #[test]
    fn capacity_eviction_counts_as_unobserved_not_success() {
        let mut ledger = PredictionLedger::default();
        for index in 1..=MAX_OPEN + 1 {
            ledger
                .record(record(index as u64, index as u64 * 1_000))
                .unwrap();
        }
        assert_eq!(ledger.open_len(), MAX_OPEN);
        assert_eq!(ledger.censored_total, 1);
        assert!(ledger.get(1).is_none());
        assert!(ledger.get(2).is_some());
        ledger.begin_daemon_epoch();
        assert_eq!(ledger.censored_total, (MAX_OPEN + 1) as u64);
    }
}
