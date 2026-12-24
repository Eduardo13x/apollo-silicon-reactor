//! A closed, versioned structural binary serializer for authenticated cognitive evidence.
//! Serde is only used as a typed producer. The byte-level validator below is independent
//! of Serde and rejects alternate encodings, nonfinite numbers, and trailing data.
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
};
use std::fmt;

const MAGIC: &[u8] = b"APCB\0\x01";
// Includes the largest persisted learning candidate; still independently
// capped per field, collection cardinality and recursion depth.
const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_STRING: usize = 65_536;
const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 64;

#[derive(Debug)]
pub struct Error(&'static str);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Error {}
impl ser::Error for Error {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self("invalid canonical payload")
    }
}

fn sized(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    if bytes.len() > MAX_STRING {
        return Err(Error("oversize field"));
    }
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}
fn label(text: &str, out: &mut Vec<u8>) -> Result<(), Error> {
    if text.is_empty()
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error("invalid schema label"));
    }
    sized(text.as_bytes(), out)
}
fn atom(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(1 + body.len());
    result.push(tag);
    result.extend_from_slice(body);
    result
}
fn encode_value<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, Error> {
    value.serialize(Encoder)
}
/// All fields, including nested enum names and field names, are covered.
/// The wire version is deliberately incompatible with historic JSON envelopes.
pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, &'static str> {
    let mut result = MAGIC.to_vec();
    result.extend(encode_value(value).map_err(|e| e.0)?);
    if result.len() > MAX_FRAME {
        return Err("canonical frame too large");
    }
    verify(&result)?;
    Ok(result)
}
pub fn verify(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.len() > MAX_FRAME || !bytes.starts_with(MAGIC) {
        return Err("unknown canonical binary version");
    }
    let mut decoder = Decoder {
        bytes,
        at: MAGIC.len(),
    };
    decoder.value(0)?;
    if decoder.at != bytes.len() {
        return Err("trailing binary evidence");
    }
    Ok(())
}
/// Typed decoder skip support: advance across one independently validated
/// value without interpreting unknown schema fields as trusted evidence.
pub(crate) fn verify_ignored_at(bytes: &[u8], at: usize) -> Result<usize, &'static str> {
    let mut decoder = Decoder { bytes, at };
    decoder.value(0)?;
    Ok(decoder.at)
}

/// A complete, versioned original frame must be supplied; a digest by itself
/// (including a digest recomputed over forged bytes) is never evidence.
pub fn verify_original<T: Serialize + ?Sized>(
    original: &T,
    candidate: &[u8],
) -> Result<(), &'static str> {
    verify(candidate)?;
    if encode(original)?.as_slice() != candidate {
        return Err("candidate differs from original evidence");
    }
    Ok(())
}
struct Encoder;
struct Compound {
    tag: u8,
    header: Vec<u8>,
    items: Vec<Vec<u8>>,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    pending: Option<Vec<u8>>,
    map: bool,
}
impl Compound {
    fn new(tag: u8, header: Vec<u8>, map: bool) -> Self {
        Self {
            tag,
            header,
            items: Vec::new(),
            entries: Vec::new(),
            pending: None,
            map,
        }
    }
    fn field<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<(), Error> {
        if self.items.len() >= MAX_ENTRIES {
            return Err(Error("too many fields"));
        }
        let mut encoded = Vec::new();
        label(key, &mut encoded)?;
        encoded.extend(encode_value(value)?);
        self.items.push(encoded);
        Ok(())
    }
    fn item<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        if self.items.len() >= MAX_ENTRIES {
            return Err(Error("too many items"));
        }
        self.items.push(encode_value(value)?);
        Ok(())
    }
    fn finish(mut self) -> Result<Vec<u8>, Error> {
        if self.pending.is_some() {
            return Err(Error("unmatched map key"));
        }
        if self.map {
            self.entries.sort_by(|a, b| a.0.cmp(&b.0));
            if self.entries.windows(2).any(|w| w[0].0 == w[1].0) {
                return Err(Error("duplicate map key"));
            }
        } else if self.tag == 26 || (self.tag == 20 && self.header.last() == Some(&3)) {
            // Canonical schema-field order must not depend on Rust declaration order.
            self.items.sort();
            if self.items.windows(2).any(|w| {
                let left_len = u32::from_be_bytes(w[0][..4].try_into().unwrap()) as usize + 4;
                let right_len = u32::from_be_bytes(w[1][..4].try_into().unwrap()) as usize + 4;
                w[0][..left_len] == w[1][..right_len]
            }) {
                return Err(Error("duplicate struct field"));
            }
        }
        let count = if self.map {
            self.entries.len()
        } else {
            self.items.len()
        };
        if count > MAX_ENTRIES {
            return Err(Error("too many entries"));
        }
        let mut out = atom(self.tag, &self.header);
        out.extend_from_slice(&(count as u32).to_be_bytes());
        if self.map {
            for (key, val) in self.entries {
                out.extend(key);
                out.extend(val);
            }
        } else {
            for item in self.items {
                out.extend(item);
            }
        }
        Ok(out)
    }
}
impl ser::Serializer for Encoder {
    type Ok = Vec<u8>;
    type Error = Error;
    type SerializeSeq = Compound;
    type SerializeTuple = Compound;
    type SerializeTupleStruct = Compound;
    type SerializeTupleVariant = Compound;
    type SerializeMap = Compound;
    type SerializeStruct = Compound;
    type SerializeStructVariant = Compound;
    fn serialize_bool(self, v: bool) -> Result<Self::Ok, Error> {
        Ok(vec![if v { 2 } else { 1 }])
    }
    fn serialize_i8(self, v: i8) -> Result<Self::Ok, Error> {
        Ok(atom(3, &v.to_be_bytes()))
    }
    fn serialize_i16(self, v: i16) -> Result<Self::Ok, Error> {
        Ok(atom(4, &v.to_be_bytes()))
    }
    fn serialize_i32(self, v: i32) -> Result<Self::Ok, Error> {
        Ok(atom(5, &v.to_be_bytes()))
    }
    fn serialize_i64(self, v: i64) -> Result<Self::Ok, Error> {
        Ok(atom(6, &v.to_be_bytes()))
    }
    fn serialize_u8(self, v: u8) -> Result<Self::Ok, Error> {
        Ok(atom(7, &v.to_be_bytes()))
    }
    fn serialize_u16(self, v: u16) -> Result<Self::Ok, Error> {
        Ok(atom(8, &v.to_be_bytes()))
    }
    fn serialize_u32(self, v: u32) -> Result<Self::Ok, Error> {
        Ok(atom(9, &v.to_be_bytes()))
    }
    fn serialize_u64(self, v: u64) -> Result<Self::Ok, Error> {
        Ok(atom(10, &v.to_be_bytes()))
    }
    fn serialize_f32(self, v: f32) -> Result<Self::Ok, Error> {
        if !v.is_finite() {
            return Err(Error("nonfinite f32"));
        }
        Ok(atom(11, &v.to_bits().to_be_bytes()))
    }
    fn serialize_f64(self, v: f64) -> Result<Self::Ok, Error> {
        if !v.is_finite() {
            return Err(Error("nonfinite f64"));
        }
        Ok(atom(12, &v.to_bits().to_be_bytes()))
    }
    fn serialize_char(self, v: char) -> Result<Self::Ok, Error> {
        Ok(atom(13, &(v as u32).to_be_bytes()))
    }
    fn serialize_str(self, v: &str) -> Result<Self::Ok, Error> {
        let mut out = vec![14];
        sized(v.as_bytes(), &mut out)?;
        Ok(out)
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Error> {
        let mut out = vec![15];
        sized(v, &mut out)?;
        Ok(out)
    }
    fn serialize_none(self) -> Result<Self::Ok, Error> {
        Ok(vec![16])
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Self::Ok, Error> {
        Ok(atom(17, &encode_value(v)?))
    }
    fn serialize_unit(self) -> Result<Self::Ok, Error> {
        Ok(vec![18])
    }
    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Error> {
        let mut out = vec![19];
        label(name, &mut out)?;
        Ok(out)
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Error> {
        let mut out = vec![20];
        label(name, &mut out)?;
        label(variant, &mut out)?;
        out.push(0);
        Ok(out)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Error> {
        let mut out = vec![21];
        label(name, &mut out)?;
        out.extend(encode_value(value)?);
        Ok(out)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Error> {
        let mut out = vec![20];
        label(name, &mut out)?;
        label(variant, &mut out)?;
        out.push(1);
        out.extend(encode_value(value)?);
        Ok(out)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Ok(Compound::new(22, Vec::new(), false))
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Error> {
        Ok(Compound::new(23, Vec::new(), false))
    }
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        let mut header = Vec::new();
        label(name, &mut header)?;
        Ok(Compound::new(24, header, false))
    }
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        let mut header = Vec::new();
        label(name, &mut header)?;
        label(variant, &mut header)?;
        header.push(2);
        Ok(Compound::new(20, header, false))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Ok(Compound::new(25, Vec::new(), true))
    }
    fn serialize_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        let mut header = Vec::new();
        label(name, &mut header)?;
        Ok(Compound::new(26, header, false))
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        let mut header = Vec::new();
        label(name, &mut header)?;
        label(variant, &mut header)?;
        header.push(3);
        Ok(Compound::new(20, header, false))
    }
    fn collect_str<T: fmt::Display + ?Sized>(self, _: &T) -> Result<Self::Ok, Error> {
        Err(Error("display-based serialization is not canonical"))
    }
}
impl SerializeSeq for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.item(value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeTuple for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.item(value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeTupleStruct for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.item(value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeTupleVariant for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.item(value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeMap for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
        if self.pending.is_some() {
            return Err(Error("unmatched map key"));
        }
        self.pending = Some(encode_value(key)?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        let key = self.pending.take().ok_or(Error("missing map key"))?;
        if self.entries.len() >= MAX_ENTRIES {
            return Err(Error("too many map entries"));
        }
        self.entries.push((key, encode_value(value)?));
        Ok(())
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeStruct for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.field(key, value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}
impl SerializeStructVariant for Compound {
    type Ok = Vec<u8>;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.field(key, value)
    }
    fn end(self) -> Result<Self::Ok, Error> {
        self.finish()
    }
}

// Independent structural decoder. This intentionally does not call a producer's
// Serialize implementation and never trusts a caller-provided hash as validity.
struct Decoder<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let end = self.at.checked_add(n).ok_or("binary length overflow")?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or("truncated binary evidence")?;
        self.at = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, &'static str> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().map_err(|_| "invalid u32")?,
        ))
    }
    fn sized(&mut self) -> Result<&'a [u8], &'static str> {
        let size = self.u32()? as usize;
        if size > MAX_STRING {
            return Err("binary field too large");
        }
        self.take(size)
    }
    fn name(&mut self) -> Result<&'a str, &'static str> {
        let name = std::str::from_utf8(self.sized()?).map_err(|_| "invalid schema name")?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("noncanonical schema name");
        }
        Ok(name)
    }
    fn count(&mut self) -> Result<usize, &'static str> {
        let n = self.u32()? as usize;
        if n > MAX_ENTRIES {
            return Err("too many encoded entries");
        }
        Ok(n)
    }
    fn fields(&mut self, depth: usize) -> Result<(), &'static str> {
        let mut previous: Option<&[u8]> = None;
        for _ in 0..self.count()? {
            let start = self.at;
            self.name()?;
            let field_key = &self.bytes[start..self.at];
            if previous.is_some_and(|prev| prev >= field_key) {
                return Err("unordered or duplicate struct field");
            }
            previous = Some(field_key);
            self.value(depth + 1)?;
        }
        Ok(())
    }
    fn values(&mut self, depth: usize) -> Result<(), &'static str> {
        for _ in 0..self.count()? {
            self.value(depth + 1)?;
        }
        Ok(())
    }
    fn value(&mut self, depth: usize) -> Result<(), &'static str> {
        if depth > MAX_DEPTH {
            return Err("excessive binary nesting");
        }
        match self.u8()? {
            1 | 2 | 16 | 18 => {}
            3 | 7 => {
                self.take(1)?;
            }
            4 | 8 => {
                self.take(2)?;
            }
            5 | 9 => {
                self.take(4)?;
            }
            6 | 10 => {
                self.take(8)?;
            }
            11 => {
                let bits = self.u32()?;
                if !f32::from_bits(bits).is_finite() {
                    return Err("nonfinite binary f32");
                }
            }
            12 => {
                let bits = u64::from_be_bytes(self.take(8)?.try_into().map_err(|_| "invalid f64")?);
                if !f64::from_bits(bits).is_finite() {
                    return Err("nonfinite binary f64");
                }
            }
            13 => {
                if char::from_u32(self.u32()?).is_none() {
                    return Err("invalid encoded char");
                }
            }
            14 => {
                std::str::from_utf8(self.sized()?).map_err(|_| "invalid utf8")?;
            }
            15 => {
                self.sized()?;
            }
            17 => self.value(depth + 1)?,
            19 => {
                self.name()?;
            }
            20 => {
                self.name()?;
                self.name()?;
                match self.u8()? {
                    0 => {}
                    1 => self.value(depth + 1)?,
                    2 => self.values(depth)?,
                    3 => self.fields(depth)?,
                    _ => return Err("invalid enum variant shape"),
                }
            }
            21 => {
                self.name()?;
                self.value(depth + 1)?;
            }
            22 | 23 => self.values(depth)?,
            24 => {
                self.name()?;
                self.values(depth)?;
            }
            25 => {
                let mut prev: Option<&[u8]> = None;
                for _ in 0..self.count()? {
                    let start = self.at;
                    self.value(depth + 1)?;
                    let key = &self.bytes[start..self.at];
                    if prev.is_some_and(|p| p >= key) {
                        return Err("unordered or duplicate map key");
                    }
                    prev = Some(key);
                    self.value(depth + 1)?;
                }
            }
            26 => {
                self.name()?;
                self.fields(depth)?;
            }
            _ => return Err("unknown binary tag"),
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn golden_versioned_bit_exact_scalar_and_rejects_tampering() {
        let bytes = encode(&(Some(-0.0_f32), false, 0x1234_u16)).unwrap();
        assert_eq!(
            bytes,
            [
                MAGIC,
                &[23, 0, 0, 0, 3, 17, 11, 0x80, 0, 0, 0, 1, 8, 0x12, 0x34]
            ]
            .concat()
        );
        assert_ne!(bytes, encode(&(Some(0.0_f32), false, 0x1234_u16)).unwrap());
        assert!(verify(&bytes[..bytes.len() - 1]).is_err());
        let mut invalid = bytes.clone();
        invalid.push(0);
        assert!(verify(&invalid).is_err());
        invalid = bytes.clone();
        invalid[5] = 2;
        assert!(verify(&invalid).is_err());
        assert!(encode(&f32::NAN).is_err());
    }
    #[test]
    fn canonical_map_order_is_independent_of_insertion_order() {
        let first = std::collections::HashMap::from([("z", 1_u64), ("a", 2_u64)]);
        let second = std::collections::BTreeMap::from([("a", 2_u64), ("z", 1_u64)]);
        assert_eq!(encode(&first).unwrap(), encode(&second).unwrap());
    }

    #[test]
    fn recomputed_digest_cannot_replace_original_evidence() {
        let original = (41_u64, "gold", 0.625_f32);
        let mut forged = encode(&original).unwrap();
        // Replacing the original's 41 with 42 remains structurally canonical.
        let pos = forged
            .windows(8)
            .position(|w| w == 41_u64.to_be_bytes())
            .unwrap();
        forged[pos + 7] = 42;
        assert!(verify(&forged).is_ok());
        let _attacker_controlled_hash = super::super::proof_chain::sha256(&forged);
        assert!(verify_original(&original, &forged).is_err());
    }

    #[test]
    fn reordered_fields_and_duplicate_maps_are_rejected() {
        #[derive(serde::Serialize)]
        struct Sample {
            a: u8,
            b: u8,
        }
        let bytes = encode(&Sample { a: 1, b: 2 }).unwrap();
        let mut swapped = bytes.clone();
        let prefix = MAGIC.len() + 1 + 4 + "Sample".len() + 4;
        // A field is a 4-byte length, its 1-byte name, a tag and a value.
        swapped[prefix..prefix + 7].copy_from_slice(&bytes[prefix + 7..prefix + 14]);
        swapped[prefix + 7..prefix + 14].copy_from_slice(&bytes[prefix..prefix + 7]);
        assert!(verify(&swapped).is_err());
        let mut duplicate = encode(&std::collections::BTreeMap::from([
            ("a", 1_u8),
            ("b", 2_u8),
        ]))
        .unwrap();
        let needle = [14, 0, 0, 0, 1, b'b'];
        let pos = duplicate
            .windows(needle.len())
            .position(|s| s == needle)
            .unwrap();
        duplicate[pos + 5] = b'a';
        assert!(verify(&duplicate).is_err());
    }

    #[test]
    fn every_unified_intent_variant_has_distinct_exact_binary_contract() {
        use crate::engine::audit_types::DecisionReason;
        use crate::engine::cognitive_contract::*;
        let target = CognitiveProcessTarget::try_new(77, "editor".into(), 9, 17).unwrap();
        let rationale = IntentRationale {
            reason: "evidence".into(),
            decision_reason: DecisionReason::CausalInference,
        };
        let process = ProcessIntent {
            target: target.clone(),
            rationale: rationale.clone(),
        };
        let prewarm = PrewarmIntent {
            application_class: "editor".into(),
            target: Some(target.clone()),
            ttl_cycles: 3,
        };
        let qos = ThreadQosIntent {
            process: process.clone(),
            thread_id: 7,
            tier: "utility".into(),
            affinity_tag: Some(1),
        };
        let io = IoPolicyIntent {
            target: target.clone(),
            policy: IoPolicyKind::Interactive,
            ttl_cycles: 3,
        };
        let network = NetworkPolicyIntent {
            policy: NetworkPolicyKind::ProtectRealtime,
            ttl_cycles: 3,
        };
        let energy = EnergyPolicyIntent {
            policy: EnergyPolicyKind::FavorResponsiveness,
            ttl_cycles: 3,
        };
        let all = [
            UnifiedIntent::ProcessBoost(process.clone()),
            UnifiedIntent::ProcessThrottle(ThrottleIntent {
                process: process.clone(),
                aggressive: true,
            }),
            UnifiedIntent::ProcessFreeze(process.clone()),
            UnifiedIntent::ProcessUnfreeze(process.clone()),
            UnifiedIntent::ThreadQos(qos.clone()),
            UnifiedIntent::KernelTuning(KernelTuningIntent {
                key: "x".into(),
                value: "1".into(),
                rationale: rationale.clone(),
            }),
            UnifiedIntent::MemoryPolicy(MemoryPolicyIntent {
                target: Some(target.clone()),
                priority: -1,
                rationale: rationale.clone(),
            }),
            UnifiedIntent::Spotlight(SpotlightIntent {
                enabled: true,
                rationale: rationale.clone(),
            }),
            UnifiedIntent::Quarantine(QuarantineIntent {
                daemon: "bg".into(),
                active: true,
                rationale: rationale.clone(),
            }),
            UnifiedIntent::Prewarm(prewarm.clone()),
            UnifiedIntent::IoPolicy(io.clone()),
            UnifiedIntent::NetworkPolicy(network.clone()),
            UnifiedIntent::EnergyPolicy(energy.clone()),
            UnifiedIntent::Coordinated(
                CoordinatedIntent::try_new(
                    vec![
                        CoordinatedStep::Prewarm(prewarm),
                        CoordinatedStep::ThreadQos(qos),
                        CoordinatedStep::IoPolicy(io),
                        CoordinatedStep::NetworkPolicy(network),
                        CoordinatedStep::EnergyPolicy(energy),
                    ][..4]
                        .to_vec(),
                )
                .unwrap(),
            ),
        ];
        let mut distinct = std::collections::BTreeSet::new();
        for (index, intent) in all.into_iter().enumerate() {
            let frame = encode(&intent).unwrap_or_else(|err| panic!("intent {index}: {err}"));
            verify_original(&intent, &frame).unwrap();
            let independently_decoded: UnifiedIntent =
                crate::engine::canonical_binary_decode::decode(&frame)
                    .unwrap_or_else(|err| panic!("typed intent {index}: {err}"));
            assert_eq!(independently_decoded, intent);
            assert!(
                distinct.insert(frame),
                "variant {index} collided with another"
            );
        }
        assert_eq!(distinct.len(), 14);
    }

    #[test]
    fn all_nine_root_actions_have_distinct_binary_commitments() {
        use crate::engine::action_types::{RootAction, SetSysctlAction};
        use crate::engine::audit_types::DecisionReason;
        let mk = || DecisionReason::PressureContext;
        let actions = [
            RootAction::BoostProcess {
                pid: 7,
                name: "a".into(),
                reason: "r".into(),
                decision_reason: mk(),
                start_sec: 10,
                start_usec: 25,
            },
            RootAction::ThrottleProcess {
                pid: 7,
                name: "a".into(),
                aggressive: true,
                reason: "r".into(),
                decision_reason: mk(),
                start_sec: 10,
                start_usec: 25,
            },
            RootAction::FreezeProcess {
                pid: 7,
                name: "a".into(),
                reason: "r".into(),
                decision_reason: mk(),
                start_sec: 10,
                start_usec: 25,
            },
            RootAction::UnfreezeProcess {
                pid: 7,
                name: "a".into(),
                reason: "r".into(),
                decision_reason: mk(),
                start_sec: 10,
                start_usec: 25,
            },
            RootAction::SetSysctl(SetSysctlAction::new_clamped(
                "kern.maxproc",
                "1024",
                "r",
                mk(),
            )),
            RootAction::SetMemorystatus {
                pid: 7,
                priority: 3,
                reason: "r".into(),
                decision_reason: mk(),
                start_sec: 10,
                start_usec: 25,
            },
            RootAction::ToggleSpotlight {
                enabled: true,
                reason: "r".into(),
                decision_reason: mk(),
            },
            RootAction::QuarantineDaemon {
                daemon: "a".into(),
                active: true,
                reason: "r".into(),
                decision_reason: mk(),
            },
            RootAction::SetThreadQoS {
                pid: 7,
                name: "a".into(),
                thread_id: 9,
                tier: "utility".into(),
                reason: "r".into(),
                decision_reason: mk(),
                affinity_tag: Some(1),
                start_sec: 10,
                start_usec: 25,
            },
        ];
        let mut structural = std::collections::BTreeSet::new();
        let mut actuator = std::collections::BTreeSet::new();
        for (i, action) in actions.into_iter().enumerate() {
            let original = encode(&action).expect("all root action structures serializable");
            verify_original(&action, &original).unwrap();
            let independently_decoded: RootAction =
                crate::engine::canonical_binary_decode::decode(&original)
                    .unwrap_or_else(|err| panic!("typed RootAction {i}: {err}"));
            assert_eq!(
                independently_decoded.canonical_bytes(),
                action.canonical_bytes()
            );
            assert!(
                structural.insert(original),
                "duplicate structural RootAction {i}"
            );
            assert!(
                actuator.insert(action.canonical_bytes()),
                "duplicate actuator RootAction {i}"
            );
        }
        assert_eq!(actuator.len(), 9);
        assert_eq!(structural.len(), 9);
    }

    /// Reproducible local microbenchmark. These measurements are for the
    /// binary codec only, NOT daemon loop latency, RSS or physical effects.
    /// The exact input cardinality and output bytes are printed with p50/p95.
    #[test]
    fn local_canonical_codec_latency_and_encoded_size() {
        let input = std::collections::BTreeMap::from([
            (
                "learning",
                vec![(1_u64, 0.125_f32, Some("approved".to_owned())); 32],
            ),
            (
                "outcome",
                vec![(2_u64, -0.0_f32, Some("measured".to_owned())); 32],
            ),
        ]);
        let mut latencies = Vec::with_capacity(512);
        let mut bytes = 0;
        for _ in 0..512 {
            let start = std::time::Instant::now();
            let frame = encode(std::hint::black_box(&input)).unwrap();
            latencies.push(start.elapsed().as_nanos());
            bytes = frame.len();
            verify_original(&input, &frame).unwrap();
        }
        latencies.sort_unstable();
        println!(
            "APCB-v1 case=64-tuples repetitions=512 encoded_bytes={bytes} encode_p50_ns={} encode_p95_ns={}",
            latencies[latencies.len()/2], latencies[latencies.len()*95/100]
        );
    }
}
