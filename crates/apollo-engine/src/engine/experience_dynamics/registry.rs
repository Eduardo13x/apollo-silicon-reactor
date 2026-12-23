use super::types::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct ExperienceRegistry {
    pub(super) entries: BTreeMap<ExperienceSignalId, ExperienceSignalDescriptor>,
}

impl ExperienceRegistry {
    pub fn register(
        &mut self,
        descriptor: ExperienceSignalDescriptor,
    ) -> Result<RegistryChange, ExperienceError> {
        if descriptor.schema_version != 1
            || descriptor.id.0 == 0
            || descriptor.version == 0
            || !descriptor.minimum.is_finite()
            || !descriptor.maximum.is_finite()
            || descriptor.minimum >= descriptor.maximum
            || descriptor.minimum.abs().max(descriptor.maximum.abs()) > 1e15
            || descriptor.max_age_ns == 0
            || descriptor.cost_class > 3
        {
            return Err(ExperienceError::InvalidDescriptor);
        }
        let change = match self.entries.get(&descriptor.id) {
            Some(previous) if previous == &descriptor => RegistryChange::Unchanged,
            Some(previous) if descriptor.version <= previous.version => {
                return Err(ExperienceError::IncompatibleDescriptor)
            }
            Some(_) => RegistryChange::Updated,
            None if self.len() >= super::MAX_EXPERIENCE_SIGNALS => {
                return Err(ExperienceError::Capacity)
            }
            None => RegistryChange::Inserted,
        };
        self.entries.insert(descriptor.id, descriptor);
        Ok(change)
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn get(&self, id: ExperienceSignalId) -> Option<&ExperienceSignalDescriptor> {
        self.entries.get(&id)
    }
}
