//! Typed cognitive memory. One ring per kind; no mixed bag.

use serde::{Deserialize, Serialize};

use crate::engine::adaptive_intelligence::MemoryLayout;

const RING: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryKind {
    Episodic,
    Prediction,
    Causal,
    Semantic,
    Scar,
    Generation,
    Capability,
    Interaction,
    Consent,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Episodic => "episodic",
            Self::Prediction => "prediction",
            Self::Causal => "causal",
            Self::Semantic => "semantic",
            Self::Scar => "scar",
            Self::Generation => "generation",
            Self::Capability => "capability",
            Self::Interaction => "interaction",
            Self::Consent => "consent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryTrace {
    pub kind: MemoryKind,
    pub cycle: u64,
    pub summary: String,
    pub hash: u64,
    #[serde(default)]
    pub regime: u64,
    #[serde(default)]
    pub contradicted: bool,
}

impl MemoryTrace {
    pub fn plain(kind: MemoryKind, cycle: u64, summary: String, hash: u64) -> Self {
        Self {
            kind,
            cycle,
            summary,
            hash,
            regime: 0,
            contradicted: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CognitiveMemory {
    episodic: Vec<MemoryTrace>,
    prediction: Vec<MemoryTrace>,
    causal: Vec<MemoryTrace>,
    semantic: Vec<MemoryTrace>,
    scar: Vec<MemoryTrace>,
    generation: Vec<MemoryTrace>,
    capability: Vec<MemoryTrace>,
    interaction: Vec<MemoryTrace>,
    #[serde(default)]
    consent: Vec<MemoryTrace>,
    #[serde(default)]
    layout: MemoryLayout,
}

impl CognitiveMemory {
    pub fn remember(&mut self, trace: MemoryTrace) {
        if trace.summary.is_empty() || trace.summary.len() > 240 {
            return;
        }
        let ring = self.ring_mut(trace.kind);
        ring.push(trace);
        if ring.len() > RING {
            ring.remove(0);
        }
    }

    pub fn set_layout(&mut self, layout: MemoryLayout) {
        self.layout = layout;
    }

    pub fn layout(&self) -> MemoryLayout {
        self.layout
    }

    /// Align traces written this cycle with the daemon workload fingerprint.
    /// Insertion order is unchanged.
    pub fn stamp_cycle_regime(&mut self, cycle: u64, regime: u64) {
        for kind in [
            MemoryKind::Episodic,
            MemoryKind::Prediction,
            MemoryKind::Causal,
            MemoryKind::Semantic,
            MemoryKind::Scar,
            MemoryKind::Generation,
            MemoryKind::Capability,
            MemoryKind::Interaction,
            MemoryKind::Consent,
        ] {
            for trace in self.ring_mut(kind) {
                if trace.cycle == cycle {
                    trace.regime = regime;
                }
            }
        }
    }

    pub fn query(&self, kind: MemoryKind) -> &[MemoryTrace] {
        self.ring(kind)
    }

    /// Layout-ordered view. Storage order stays insertion order so existing
    /// callers that take the latest trace with `query().last()` keep working.
    pub fn recall(&self, kind: MemoryKind) -> Vec<MemoryTrace> {
        self.recall_as(kind, self.layout)
    }

    /// Counterfactual recall. Does not change the applied layout or storage order.
    pub fn recall_as(&self, kind: MemoryKind, layout: MemoryLayout) -> Vec<MemoryTrace> {
        let mut traces = self.ring(kind).to_vec();
        match layout {
            MemoryLayout::Recency => traces.sort_by(|a, b| b.cycle.cmp(&a.cycle)),
            MemoryLayout::RegimePartitioned => {
                traces.sort_by(|a, b| a.regime.cmp(&b.regime).then(b.cycle.cmp(&a.cycle)));
            }
            MemoryLayout::ContradictionAware => {
                traces.sort_by(|a, b| {
                    b.contradicted
                        .cmp(&a.contradicted)
                        .then(b.cycle.cmp(&a.cycle))
                });
            }
        }
        traces
    }

    fn ring(&self, kind: MemoryKind) -> &[MemoryTrace] {
        match kind {
            MemoryKind::Episodic => &self.episodic,
            MemoryKind::Prediction => &self.prediction,
            MemoryKind::Causal => &self.causal,
            MemoryKind::Semantic => &self.semantic,
            MemoryKind::Scar => &self.scar,
            MemoryKind::Generation => &self.generation,
            MemoryKind::Capability => &self.capability,
            MemoryKind::Interaction => &self.interaction,
            MemoryKind::Consent => &self.consent,
        }
    }

    fn ring_mut(&mut self, kind: MemoryKind) -> &mut Vec<MemoryTrace> {
        match kind {
            MemoryKind::Episodic => &mut self.episodic,
            MemoryKind::Prediction => &mut self.prediction,
            MemoryKind::Causal => &mut self.causal,
            MemoryKind::Semantic => &mut self.semantic,
            MemoryKind::Scar => &mut self.scar,
            MemoryKind::Generation => &mut self.generation,
            MemoryKind::Capability => &mut self.capability,
            MemoryKind::Interaction => &mut self.interaction,
            MemoryKind::Consent => &mut self.consent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(kind: MemoryKind, cycle: u64, regime: u64, contradicted: bool) -> MemoryTrace {
        MemoryTrace {
            kind,
            cycle,
            summary: format!("c{cycle}"),
            hash: cycle,
            regime,
            contradicted,
        }
    }

    #[test]
    fn kinds_do_not_share_a_ring() {
        let mut memory = CognitiveMemory::default();
        memory.remember(MemoryTrace::plain(
            MemoryKind::Scar,
            1,
            "thermal regression".to_string(),
            1,
        ));
        memory.remember(MemoryTrace::plain(
            MemoryKind::Episodic,
            1,
            "pressure eased".to_string(),
            2,
        ));
        assert_eq!(memory.query(MemoryKind::Scar).len(), 1);
        assert_eq!(memory.query(MemoryKind::Episodic).len(), 1);
        assert!(memory.query(MemoryKind::Causal).is_empty());
    }

    #[test]
    fn recall_follows_the_applied_layout() {
        let mut memory = CognitiveMemory::default();
        memory.remember(trace(MemoryKind::Prediction, 1, 2, false));
        memory.remember(trace(MemoryKind::Prediction, 2, 1, true));
        memory.remember(trace(MemoryKind::Prediction, 3, 2, false));

        memory.set_layout(MemoryLayout::Recency);
        let recency: Vec<u64> = memory
            .recall(MemoryKind::Prediction)
            .iter()
            .map(|item| item.cycle)
            .collect();
        assert_eq!(recency, vec![3, 2, 1]);

        memory.set_layout(MemoryLayout::RegimePartitioned);
        let partitioned: Vec<(u64, u64)> = memory
            .recall(MemoryKind::Prediction)
            .iter()
            .map(|item| (item.regime, item.cycle))
            .collect();
        assert_eq!(partitioned, vec![(1, 2), (2, 3), (2, 1)]);

        memory.set_layout(MemoryLayout::ContradictionAware);
        let contradicted: Vec<u64> = memory
            .recall(MemoryKind::Prediction)
            .iter()
            .map(|item| item.cycle)
            .collect();
        assert_eq!(contradicted, vec![2, 3, 1]);
        assert_eq!(
            memory.query(MemoryKind::Prediction).last().unwrap().cycle,
            3
        );

        memory.set_layout(MemoryLayout::Recency);
        let shadow: Vec<u64> = memory
            .recall_as(MemoryKind::Prediction, MemoryLayout::ContradictionAware)
            .iter()
            .map(|item| item.cycle)
            .collect();
        assert_eq!(shadow, vec![2, 3, 1]);
        assert_eq!(memory.layout(), MemoryLayout::Recency);
        assert_eq!(
            memory.query(MemoryKind::Prediction).last().unwrap().cycle,
            3
        );
    }

    #[test]
    fn stamp_cycle_regime_rewrites_only_that_cycle() {
        let mut memory = CognitiveMemory::default();
        memory.remember(trace(MemoryKind::Episodic, 4, 1, false));
        memory.remember(trace(MemoryKind::Episodic, 5, 1, false));
        memory.stamp_cycle_regime(5, 42);
        let regimes: Vec<(u64, u64)> = memory
            .query(MemoryKind::Episodic)
            .iter()
            .map(|item| (item.cycle, item.regime))
            .collect();
        assert_eq!(regimes, vec![(4, 1), (5, 42)]);
    }
}
