//! Typed cognitive memory. One ring per kind; no mixed bag.

use serde::{Deserialize, Serialize};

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

    pub fn query(&self, kind: MemoryKind) -> &[MemoryTrace] {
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

    #[test]
    fn kinds_do_not_share_a_ring() {
        let mut memory = CognitiveMemory::default();
        memory.remember(MemoryTrace {
            kind: MemoryKind::Scar,
            cycle: 1,
            summary: "thermal regression".to_string(),
            hash: 1,
        });
        memory.remember(MemoryTrace {
            kind: MemoryKind::Episodic,
            cycle: 1,
            summary: "pressure eased".to_string(),
            hash: 2,
        });
        assert_eq!(memory.query(MemoryKind::Scar).len(), 1);
        assert_eq!(memory.query(MemoryKind::Episodic).len(), 1);
        assert!(memory.query(MemoryKind::Causal).is_empty());
    }
}
