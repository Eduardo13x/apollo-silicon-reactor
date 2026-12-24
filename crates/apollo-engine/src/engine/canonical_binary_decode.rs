//! Independently implemented typed APCB reader.
//! Distinct from the Serde writer and from the structural-only wire validator.
//! A typed round trip is compulsory before trusting a new binary commitment.
use super::canonical_binary;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde::forward_to_deserialize_any;
use std::fmt;

#[derive(Debug, Clone, Copy)]
pub struct DecodeError(&'static str);
impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for DecodeError {}
impl de::Error for DecodeError {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self("invalid typed binary evidence")
    }
}
type R<T> = Result<T, DecodeError>;
const MAGIC: &[u8] = b"APCB\0\x01";
const MAX_FIELD: usize = 65_536;
const MAX_ENTRIES: usize = 4096;

pub fn decode<T: DeserializeOwned + serde::Serialize>(original: &[u8]) -> Result<T, &'static str> {
    canonical_binary::verify(original)?;
    let mut reader = Reader {
        input: original,
        cursor: MAGIC.len(),
    };
    let value = T::deserialize(&mut reader).map_err(|e| e.0)?;
    if reader.cursor != original.len() {
        return Err("typed binary trailing data");
    }
    if canonical_binary::encode(&value)? != original {
        return Err("typed binary noncanonical representation");
    }
    Ok(value)
}

struct Reader<'de> {
    input: &'de [u8],
    cursor: usize,
}
impl<'de> Reader<'de> {
    fn bytes(&mut self, size: usize) -> R<&'de [u8]> {
        let end = self
            .cursor
            .checked_add(size)
            .ok_or(DecodeError("overflow"))?;
        let slice = self
            .input
            .get(self.cursor..end)
            .ok_or(DecodeError("truncated field"))?;
        self.cursor = end;
        Ok(slice)
    }
    fn u8(&mut self) -> R<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u32(&mut self) -> R<u32> {
        Ok(u32::from_be_bytes(
            self.bytes(4)?
                .try_into()
                .map_err(|_| DecodeError("truncated integer"))?,
        ))
    }
    fn tag(&mut self, tag: u8) -> R<()> {
        if self.u8()? == tag {
            Ok(())
        } else {
            Err(DecodeError("unexpected typed tag"))
        }
    }
    fn slice(&mut self) -> R<&'de [u8]> {
        let len = self.u32()? as usize;
        if len > MAX_FIELD {
            return Err(DecodeError("oversize field"));
        }
        self.bytes(len)
    }
    fn label(&mut self) -> R<&'de str> {
        let label =
            std::str::from_utf8(self.slice()?).map_err(|_| DecodeError("non UTF-8 label"))?;
        if label.is_empty()
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            return Err(DecodeError("noncanonical label"));
        }
        Ok(label)
    }
    fn count(&mut self) -> R<usize> {
        let n = self.u32()? as usize;
        if n > MAX_ENTRIES {
            return Err(DecodeError("too many items"));
        }
        Ok(n)
    }
    fn schema(&mut self, tag: u8, name: &str) -> R<()> {
        self.tag(tag)?;
        if self.label()? != name {
            return Err(DecodeError("wrong schema type"));
        }
        Ok(())
    }
}

struct List<'a, 'de> {
    input: &'a mut Reader<'de>,
    left: usize,
}
impl<'de> SeqAccess<'de> for List<'_, 'de> {
    type Error = DecodeError;
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> R<Option<T::Value>> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        seed.deserialize(&mut *self.input).map(Some)
    }
    fn size_hint(&self) -> Option<usize> {
        Some(self.left)
    }
}
struct Entries<'a, 'de> {
    input: &'a mut Reader<'de>,
    left: usize,
    structure: bool,
    awaiting_value: bool,
}
impl<'de> MapAccess<'de> for Entries<'_, 'de> {
    type Error = DecodeError;
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> R<Option<K::Value>> {
        if self.awaiting_value {
            return Err(DecodeError("missing map value"));
        }
        if self.left == 0 {
            return Ok(None);
        }
        self.awaiting_value = true;
        if self.structure {
            let name = self.input.label()?;
            let key = seed.deserialize(name.into_deserializer())?;
            Ok(Some(key))
        } else {
            seed.deserialize(&mut *self.input).map(Some)
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> R<V::Value> {
        if !self.awaiting_value {
            return Err(DecodeError("missing map key"));
        }
        self.awaiting_value = false;
        self.left -= 1;
        seed.deserialize(&mut *self.input)
    }
    fn size_hint(&self) -> Option<usize> {
        Some(self.left)
    }
}
struct Variant<'a, 'de> {
    input: &'a mut Reader<'de>,
    name: &'de str,
    shape: u8,
}
impl<'de> EnumAccess<'de> for Variant<'_, 'de> {
    type Error = DecodeError;
    type Variant = Self;
    fn variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> R<(T::Value, Self::Variant)> {
        let selected = seed.deserialize(self.name.into_deserializer())?;
        Ok((selected, self))
    }
}
impl<'de> VariantAccess<'de> for Variant<'_, 'de> {
    type Error = DecodeError;
    fn unit_variant(self) -> R<()> {
        if self.shape != 0 {
            return Err(DecodeError("enum variant is not unit"));
        }
        Ok(())
    }
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> R<T::Value> {
        if self.shape != 1 {
            return Err(DecodeError("enum variant is not newtype"));
        }
        seed.deserialize(self.input)
    }
    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> R<V::Value> {
        if self.shape != 2 {
            return Err(DecodeError("enum variant is not tuple"));
        }
        let count = self.input.count()?;
        if count != len {
            return Err(DecodeError("tuple length mismatch"));
        }
        visitor.visit_seq(List {
            input: self.input,
            left: count,
        })
    }
    fn struct_variant<V: Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> R<V::Value> {
        if self.shape != 3 {
            return Err(DecodeError("enum variant is not struct"));
        }
        let count = self.input.count()?;
        visitor.visit_map(Entries {
            input: self.input,
            left: count,
            structure: true,
            awaiting_value: false,
        })
    }
}
impl<'de> de::Deserializer<'de> for &mut Reader<'de> {
    type Error = DecodeError;
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        match self.u8()? {
            1 => visitor.visit_bool(false),
            2 => visitor.visit_bool(true),
            3 => visitor.visit_i8(i8::from_be_bytes([self.u8()?])),
            4 => visitor.visit_i16(i16::from_be_bytes(
                self.bytes(2)?
                    .try_into()
                    .map_err(|_| DecodeError("bad i16"))?,
            )),
            5 => visitor.visit_i32(i32::from_be_bytes(
                self.bytes(4)?
                    .try_into()
                    .map_err(|_| DecodeError("bad i32"))?,
            )),
            6 => visitor.visit_i64(i64::from_be_bytes(
                self.bytes(8)?
                    .try_into()
                    .map_err(|_| DecodeError("bad i64"))?,
            )),
            7 => visitor.visit_u8(self.u8()?),
            8 => visitor.visit_u16(u16::from_be_bytes(
                self.bytes(2)?
                    .try_into()
                    .map_err(|_| DecodeError("bad u16"))?,
            )),
            9 => visitor.visit_u32(self.u32()?),
            10 => visitor.visit_u64(u64::from_be_bytes(
                self.bytes(8)?
                    .try_into()
                    .map_err(|_| DecodeError("bad u64"))?,
            )),
            11 => visitor.visit_f32(f32::from_bits(self.u32()?)),
            12 => visitor.visit_f64(f64::from_bits(u64::from_be_bytes(
                self.bytes(8)?
                    .try_into()
                    .map_err(|_| DecodeError("bad f64"))?,
            ))),
            13 => visitor.visit_char(char::from_u32(self.u32()?).ok_or(DecodeError("bad char"))?),
            14 => visitor.visit_borrowed_str(
                std::str::from_utf8(self.slice()?).map_err(|_| DecodeError("bad utf8"))?,
            ),
            15 => visitor.visit_borrowed_bytes(self.slice()?),
            16 => visitor.visit_none(),
            17 => visitor.visit_some(self),
            18 => visitor.visit_unit(),
            19 => {
                self.label()?;
                visitor.visit_unit()
            }
            20 => {
                self.label()?;
                let variant = self.label()?;
                let shape = self.u8()?;
                visitor.visit_enum(Variant {
                    input: self,
                    name: variant,
                    shape,
                })
            }
            21 => {
                self.label()?;
                visitor.visit_newtype_struct(self)
            }
            22 | 23 => {
                let count = self.count()?;
                visitor.visit_seq(List {
                    input: self,
                    left: count,
                })
            }
            24 => {
                self.label()?;
                let count = self.count()?;
                visitor.visit_seq(List {
                    input: self,
                    left: count,
                })
            }
            25 => {
                let count = self.count()?;
                visitor.visit_map(Entries {
                    input: self,
                    left: count,
                    structure: false,
                    awaiting_value: false,
                })
            }
            26 => {
                self.label()?;
                let count = self.count()?;
                visitor.visit_map(Entries {
                    input: self,
                    left: count,
                    structure: true,
                    awaiting_value: false,
                })
            }
            _ => Err(DecodeError("unknown binary tag")),
        }
    }
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        match self.u8()? {
            16 => visitor.visit_none(),
            17 => visitor.visit_some(self),
            _ => Err(DecodeError("option binary tag mismatch")),
        }
    }
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        self.tag(22)?;
        let n = self.count()?;
        visitor.visit_seq(List {
            input: self,
            left: n,
        })
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> R<V::Value> {
        let tag = self.u8()?;
        if tag != 22 && tag != 23 {
            return Err(DecodeError("tuple binary tag mismatch"));
        }
        let n = self.count()?;
        if n != len {
            return Err(DecodeError("tuple binary length mismatch"));
        }
        visitor.visit_seq(List {
            input: self,
            left: n,
        })
    }
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> R<V::Value> {
        self.schema(24, name)?;
        let n = self.count()?;
        if n != len {
            return Err(DecodeError("tuple struct length mismatch"));
        }
        visitor.visit_seq(List {
            input: self,
            left: n,
        })
    }
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        self.tag(25)?;
        let n = self.count()?;
        visitor.visit_map(Entries {
            input: self,
            left: n,
            structure: false,
            awaiting_value: false,
        })
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> R<V::Value> {
        self.schema(26, name)?;
        let n = self.count()?;
        visitor.visit_map(Entries {
            input: self,
            left: n,
            structure: true,
            awaiting_value: false,
        })
    }
    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> R<V::Value> {
        self.schema(19, name)?;
        visitor.visit_unit()
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        visitor: V,
    ) -> R<V::Value> {
        self.schema(21, name)?;
        visitor.visit_newtype_struct(self)
    }
    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        self.tag(18)?;
        visitor.visit_unit()
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> R<V::Value> {
        self.schema(20, name)?;
        let variant = self.label()?;
        let shape = self.u8()?;
        if shape > 3 {
            return Err(DecodeError("invalid enum shape"));
        }
        visitor.visit_enum(Variant {
            input: self,
            name: variant,
            shape,
        })
    }
    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        visitor.visit_borrowed_str(self.label()?)
    }
    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> R<V::Value> {
        let verifier =
            canonical_binary::verify_ignored_at(self.input, self.cursor).map_err(DecodeError)?;
        self.cursor = verifier;
        visitor.visit_unit()
    }
    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
        byte_buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn independent_typed_decode_roundtrip_and_rejection() {
        let original = (
            Some(-0.0_f32),
            34_u64,
            vec!["one".to_string(), "two".to_string()],
        );
        let encoded = canonical_binary::encode(&original).unwrap();
        let recovered: (Option<f32>, u64, Vec<String>) = decode(&encoded).unwrap();
        assert_eq!(recovered.0.unwrap().to_bits(), (-0.0_f32).to_bits());
        assert_eq!(recovered.1, 34);
        assert_eq!(recovered.2.len(), 2);
        assert!(decode::<(Option<f32>, u64, Vec<String>)>(&encoded[..encoded.len() - 1]).is_err());
    }
}
