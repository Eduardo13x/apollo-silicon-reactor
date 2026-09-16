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
    next_id: u64,
    last_unix_ms: u64,
    open: Vec<PredictionRecord>,
    closed: Vec<PredictionRecord>,
}

impl PredictionLedger {
    pub fn record(&mut self, mut record: PredictionRecord) -> Result<u64, &'static str> {
        if record.observed.is_some() || record.error.is_some() {
            return Err("hindsight");
        }
        if record.unix_ms == 0 || !record.confidence.is_finite() || !record.predicted.is_finite() {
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
        }
        Ok(self.next_id)
    }

    pub fn observe(
        &mut self,
        id: u64,
        observed: f64,
        now_cycle: u64,
    ) -> Result<&PredictionRecord, &'static str> {
        if !observed.is_finite() {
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
        if now_cycle.saturating_sub(self.open[index].cycle) > 32 {
            let stale = self.open.remove(index);
            let _ = stale;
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
}
