use super::{
    memory::{Cell, CellKey, Stream, StreamKey},
    *,
};
use crate::engine::installation_identity::InstallationId;
use serde::{
    de::{self, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{fmt, marker::PhantomData};

pub const MAX_EXPERIENCE_PAYLOAD_BYTES: usize = 1_048_576;
pub const MAX_EXPERIENCE_CHECKPOINT_BYTES: usize = 2_097_152;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperienceCheckpoint {
    pub schema_version: u16,
    #[serde(deserialize_with = "bounded_payload")]
    pub payload: String,
}

// Consume malformed optional data completely before returning a bounded quarantine
// marker. A nested deserialize error would otherwise abort unrelated medallions.
pub(crate) fn deserialize_optional_checkpoint<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ExperienceCheckpoint>, D::Error> {
    #[derive(Deserialize)]
    #[serde(field_identifier, rename_all = "snake_case")]
    enum Field {
        SchemaVersion,
        Payload,
        #[serde(other)]
        Other,
    }
    fn invalid() -> Option<ExperienceCheckpoint> {
        Some(ExperienceCheckpoint {
            schema_version: 0,
            payload: "invalid-or-oversized-envelope".into(),
        })
    }
    struct EnvelopeVisitor;
    impl<'de> Visitor<'de> for EnvelopeVisitor {
        type Value = Option<ExperienceCheckpoint>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("optional experience checkpoint")
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(invalid())
        }
        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(invalid())
        }
        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(invalid())
        }
        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(invalid())
        }
        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(invalid())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(invalid())
        }
        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut schema = None;
            let mut payload = None;
            let mut seen_schema = false;
            let mut seen_payload = false;
            let mut duplicate = false;
            while let Some(field) = map.next_key::<Field>()? {
                match field {
                    Field::SchemaVersion => {
                        duplicate |= seen_schema;
                        seen_schema = true;
                        schema = map.next_value::<LooseAtom>()?.number;
                    }
                    Field::Payload => {
                        duplicate |= seen_payload;
                        seen_payload = true;
                        payload = map.next_value::<LooseAtom>()?.text;
                    }
                    Field::Other => {
                        let _ = map.next_value::<de::IgnoredAny>()?;
                    }
                }
            }
            Ok(match (schema, payload) {
                (Some(schema_version), Some(payload)) if !duplicate => Some(ExperienceCheckpoint {
                    schema_version,
                    payload,
                }),
                _ => invalid(),
            })
        }
    }
    deserializer.deserialize_any(EnvelopeVisitor)
}

#[derive(Default)]
struct LooseAtom {
    number: Option<u16>,
    text: Option<String>,
}

impl<'de> Deserialize<'de> for LooseAtom {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AtomVisitor;
        impl<'de> Visitor<'de> for AtomVisitor {
            type Value = LooseAtom;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("bounded optional checkpoint atom")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LooseAtom::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LooseAtom::default())
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(LooseAtom {
                    number: u16::try_from(value).ok(),
                    text: None,
                })
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(LooseAtom {
                    number: u16::try_from(value).ok(),
                    text: None,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LooseAtom::default())
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(LooseAtom {
                    text: (value.len() <= MAX_EXPERIENCE_PAYLOAD_BYTES).then(|| value.to_owned()),
                    number: None,
                })
            }
            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(LooseAtom {
                    text: (value.len() <= MAX_EXPERIENCE_PAYLOAD_BYTES).then_some(value),
                    number: None,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<de::IgnoredAny>()?.is_some() {}
                Ok(LooseAtom::default())
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<de::IgnoredAny, de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LooseAtom::default())
            }
        }
        deserializer.deserialize_any(AtomVisitor)
    }
}

impl ExperienceCheckpoint {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ExperienceError> {
        if bytes.len() > MAX_EXPERIENCE_CHECKPOINT_BYTES {
            return Err(ExperienceError::OversizedCheckpoint);
        }
        serde_json::from_slice(bytes).map_err(|_| ExperienceError::InvalidCheckpoint)
    }
}

fn bounded_payload<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    struct PayloadVisitor;
    impl Visitor<'_> for PayloadVisitor {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("bounded experience payload")
        }
        fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
            if value.len() > MAX_EXPERIENCE_PAYLOAD_BYTES {
                return Err(E::custom("experience payload too large"));
            }
            Ok(value.to_owned())
        }
        fn visit_string<E: de::Error>(self, value: String) -> Result<String, E> {
            if value.len() > MAX_EXPERIENCE_PAYLOAD_BYTES {
                return Err(E::custom("experience payload too large"));
            }
            Ok(value)
        }
    }
    deserializer.deserialize_string(PayloadVisitor)
}

#[derive(Serialize, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Bounded<T, const N: usize>(#[serde(deserialize_with = "bounded_vec::<_, T, N>")] Vec<T>);

fn bounded_vec<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    struct BoundedVisitor<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for BoundedVisitor<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "at most {N} records")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut values = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(N));
            loop {
                if values.len() == N {
                    if seq.next_element::<de::IgnoredAny>()?.is_some() {
                        return Err(de::Error::custom("experience capacity exceeded"));
                    }
                    break;
                }
                match seq.next_element()? {
                    Some(value) => values.push(value),
                    None => break,
                }
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(BoundedVisitor::<T, N>(PhantomData))
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    installation: InstallationId,
    registry_revision: u64,
    access: u64,
    descriptors: Bounded<ExperienceSignalDescriptor, MAX_EXPERIENCE_SIGNALS>,
    contexts: Bounded<ExperienceContextKey, MAX_EXPERIENCE_COHORTS>,
    cells: Bounded<(u8, ExperienceSignalId, Cell), MAX_EXPERIENCE_CELLS>,
    streams: Bounded<(StreamKey, Stream), MAX_EXPERIENCE_STREAMS>,
}

pub(super) fn encode(model: &ExperienceDynamics) -> Result<ExperienceCheckpoint, ExperienceError> {
    let contexts: std::collections::BTreeSet<_> =
        model.cells.keys().map(|key| key.context).collect();
    let indexes: std::collections::BTreeMap<_, _> = contexts
        .iter()
        .enumerate()
        .map(|(i, context)| (*context, i as u8))
        .collect();
    let payload = serde_json::to_string(&Persisted {
        installation: model.installation,
        registry_revision: model.registry_revision,
        access: model.access,
        descriptors: Bounded(model.registry.entries.values().copied().collect()),
        contexts: Bounded(contexts.into_iter().collect()),
        cells: Bounded(
            model
                .cells
                .iter()
                .map(|(key, cell)| (indexes[&key.context], key.signal, cell.clone()))
                .collect(),
        ),
        streams: Bounded(model.streams.iter().map(|(k, v)| (*k, *v)).collect()),
    })
    .map_err(|_| ExperienceError::InvalidCheckpoint)?;
    if payload.len() > MAX_EXPERIENCE_PAYLOAD_BYTES {
        return Err(ExperienceError::OversizedCheckpoint);
    }
    let checkpoint = ExperienceCheckpoint {
        schema_version: 1,
        payload,
    };
    if serde_json::to_vec(&checkpoint)
        .map_err(|_| ExperienceError::InvalidCheckpoint)?
        .len()
        > MAX_EXPERIENCE_CHECKPOINT_BYTES
    {
        return Err(ExperienceError::OversizedCheckpoint);
    }
    Ok(checkpoint)
}

pub(super) fn decode(
    installation: InstallationId,
    checkpoint: &ExperienceCheckpoint,
) -> Result<ExperienceDynamics, ExperienceError> {
    if checkpoint.payload.len() > MAX_EXPERIENCE_PAYLOAD_BYTES {
        return Err(ExperienceError::OversizedCheckpoint);
    }
    if checkpoint.schema_version != 1 {
        return Err(ExperienceError::UnsupportedSchema);
    }
    let persisted: Persisted = serde_json::from_str(&checkpoint.payload)
        .map_err(|_| ExperienceError::InvalidCheckpoint)?;
    if !installation.is_known() || persisted.installation != installation {
        return Err(ExperienceError::UnknownOrigin);
    }
    if persisted.registry_revision == 0 {
        return Err(ExperienceError::InvalidCheckpoint);
    }
    let mut model = ExperienceDynamics::new(installation);
    model.registry = ExperienceRegistry::default();
    for descriptor in persisted.descriptors.0 {
        if model.registry.register(descriptor)? != RegistryChange::Inserted {
            return Err(ExperienceError::InvalidCheckpoint);
        }
    }
    model.registry_revision = persisted.registry_revision;
    model.access = persisted.access;
    let unique_contexts: std::collections::BTreeSet<_> =
        persisted.contexts.0.iter().copied().collect();
    if unique_contexts.len() != persisted.contexts.0.len()
        || unique_contexts.iter().any(|context| !context.valid())
    {
        return Err(ExperienceError::InvalidCheckpoint);
    }
    for (context_index, signal, cell) in persisted.cells.0 {
        let key = CellKey {
            context: *persisted
                .contexts
                .0
                .get(usize::from(context_index))
                .ok_or(ExperienceError::InvalidCheckpoint)?,
            signal,
        };
        let descriptor = model
            .registry
            .get(key.signal)
            .ok_or(ExperienceError::InvalidCheckpoint)?;
        if !key.context.valid()
            || cell.version != descriptor.version
            || cell.access == 0
            || cell.access > model.access
            || !cell.current.is_finite()
            || cell.current < descriptor.minimum
            || cell.current > descriptor.maximum
            || !cell.quality.is_finite()
            || !(0.0..=1.0).contains(&cell.quality)
            || cell.scales.iter().flatten().any(|scale| {
                !scale.mean.is_finite()
                    || scale.mean < descriptor.minimum
                    || scale.mean > descriptor.maximum
                    || !scale.mad.is_finite()
                    || scale.mad < 0.0
                    || scale.mad > descriptor.maximum - descriptor.minimum
                    || scale
                        .surprise
                        .is_some_and(|x| !x.is_finite() || !(0.0..=1.0).contains(&x))
            })
        {
            return Err(ExperienceError::InvalidCheckpoint);
        }
        if model.cells.insert(key, cell).is_some() {
            return Err(ExperienceError::InvalidCheckpoint);
        }
    }
    for (key, stream) in persisted.streams.0 {
        if stream.access == 0
            || stream.access > model.access
            || stream.sequence == 0
            || model.streams.insert(key, stream).is_some()
        {
            return Err(ExperienceError::InvalidCheckpoint);
        }
    }
    model.rebuild_indexes()?;
    Ok(model)
}
