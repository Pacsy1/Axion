//! Unnamed ("network") NBT used by Minecraft 26.3 packets.
//!
//! Since 1.20.2 the root tag has no name. Strings use a `u16` byte length and numeric
//! values are big-endian; array/list lengths are signed 32-bit big-endian integers.

use crate::codec::{Cursor, DecodeError, Result, Writer};

/// NBT tag ids.
pub mod tag {
    /// End of a compound.
    pub const END: u8 = 0;
    /// Signed byte.
    pub const BYTE: u8 = 1;
    /// Signed short.
    pub const SHORT: u8 = 2;
    /// Signed int.
    pub const INT: u8 = 3;
    /// Signed long.
    pub const LONG: u8 = 4;
    /// IEEE 754 single precision.
    pub const FLOAT: u8 = 5;
    /// IEEE 754 double precision.
    pub const DOUBLE: u8 = 6;
    /// Byte array.
    pub const BYTE_ARRAY: u8 = 7;
    /// UTF-8 string.
    pub const STRING: u8 = 8;
    /// Homogeneous list.
    pub const LIST: u8 = 9;
    /// Named compound.
    pub const COMPOUND: u8 = 10;
    /// Int array.
    pub const INT_ARRAY: u8 = 11;
    /// Long array.
    pub const LONG_ARRAY: u8 = 12;
}

/// A parsed NBT value.
#[derive(Debug, Clone, PartialEq)]
pub enum Nbt {
    /// TAG_Byte.
    Byte(i8),
    /// TAG_Short.
    Short(i16),
    /// TAG_Int.
    Int(i32),
    /// TAG_Long.
    Long(i64),
    /// TAG_Float.
    Float(f32),
    /// TAG_Double.
    Double(f64),
    /// TAG_Byte_Array.
    ByteArray(Vec<u8>),
    /// TAG_String.
    String(String),
    /// TAG_List.
    List(Vec<Nbt>),
    /// TAG_Compound.
    Compound(Vec<(String, Nbt)>),
    /// TAG_Int_Array.
    IntArray(Vec<i32>),
    /// TAG_Long_Array.
    LongArray(Vec<i64>),
}

impl Nbt {
    /// Returns this tag's numeric type id.
    pub fn type_id(&self) -> u8 {
        match self {
            Self::Byte(_) => tag::BYTE,
            Self::Short(_) => tag::SHORT,
            Self::Int(_) => tag::INT,
            Self::Long(_) => tag::LONG,
            Self::Float(_) => tag::FLOAT,
            Self::Double(_) => tag::DOUBLE,
            Self::ByteArray(_) => tag::BYTE_ARRAY,
            Self::String(_) => tag::STRING,
            Self::List(_) => tag::LIST,
            Self::Compound(_) => tag::COMPOUND,
            Self::IntArray(_) => tag::INT_ARRAY,
            Self::LongArray(_) => tag::LONG_ARRAY,
        }
    }

    /// Serialises an unnamed root tag.
    pub fn encode<'a>(&self, out: &'a mut Writer) -> &'a mut Writer {
        out.write_u8(self.type_id());
        self.encode_payload(out);
        out
    }

    /// Serialises an unnamed root tag into a fresh buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Writer::with_capacity(64);
        self.encode(&mut out);
        out.into_inner()
    }

    fn encode_payload(&self, out: &mut Writer) {
        match self {
            Self::Byte(v) => {
                out.write_u8(*v as u8);
            }
            Self::Short(v) => {
                out.write_u16(*v as u16);
            }
            Self::Int(v) => {
                out.write_i32(*v);
            }
            Self::Long(v) => {
                out.write_i64(*v);
            }
            Self::Float(v) => {
                out.write_f32(*v);
            }
            Self::Double(v) => {
                out.write_f64(*v);
            }
            Self::ByteArray(values) => {
                out.write_i32(values.len() as i32).write_bytes(values);
            }

            Self::String(value) => {
                let bytes = value.as_bytes();
                out.write_u16(bytes.len() as u16).write_bytes(bytes);
            }
            Self::List(values) => {
                let element_type = values.first().map_or(tag::END, Nbt::type_id);
                out.write_u8(element_type).write_i32(values.len() as i32);
                for value in values {
                    value.encode_payload(out);
                }
            }
            Self::Compound(fields) => {
                for (name, value) in fields {
                    out.write_u8(value.type_id());
                    let bytes = name.as_bytes();
                    out.write_u16(bytes.len() as u16).write_bytes(bytes);
                    value.encode_payload(out);
                }
                out.write_u8(tag::END);
            }
            Self::IntArray(values) => {
                out.write_i32(values.len() as i32);
                for value in values {
                    out.write_i32(*value);
                }
            }
            Self::LongArray(values) => {
                out.write_i32(values.len() as i32);
                for value in values {
                    out.write_i64(*value);
                }
            }
        }
    }

    /// Parses one unnamed NBT root from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = Cursor::new(bytes);
        let ty = cursor.read_u8()?;
        if ty == tag::END {
            return Err(DecodeError::InvalidTag(ty));
        }
        let value = read_payload(&mut cursor, ty, 0)?;
        if !cursor.is_empty() {
            return Err(DecodeError::TooLarge { limit: bytes.len() });
        }
        Ok(value)
    }

    /// Returns the plain text of a text component (bare string, `text`, or `translate`).
    pub fn plain_text(&self) -> String {
        match self {
            Self::String(text) => text.clone(),
            Self::List(values) => values.iter().map(Nbt::plain_text).collect(),
            Self::Compound(fields) => {
                let mut out = String::new();
                if let Some(value) = field(fields, "text") {
                    out.push_str(&value.plain_text());
                }
                if let Some(Self::String(key)) = field(fields, "translate") {
                    out.push_str(key);
                    if let Some(Self::List(args)) = field(fields, "with") {
                        for arg in args {
                            out.push(' ');
                            out.push_str(&arg.plain_text());
                        }
                    }
                }
                if let Some(value) = field(fields, "extra") {
                    out.push_str(&value.plain_text());
                }
                out
            }
            _ => String::new(),
        }
    }
}

fn field<'a>(fields: &'a [(String, Nbt)], name: &str) -> Option<&'a Nbt> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

fn read_payload(cursor: &mut Cursor<'_>, ty: u8, depth: usize) -> Result<Nbt> {
    if depth > 512 {
        return Err(DecodeError::TooLarge { limit: 512 });
    }
    match ty {
        tag::BYTE => Ok(Nbt::Byte(cursor.read_i8()?)),
        tag::SHORT => Ok(Nbt::Short(cursor.read_u16()? as i16)),
        tag::INT => Ok(Nbt::Int(cursor.read_i32()?)),
        tag::LONG => Ok(Nbt::Long(cursor.read_i64()?)),
        tag::FLOAT => Ok(Nbt::Float(cursor.read_f32()?)),
        tag::DOUBLE => Ok(Nbt::Double(cursor.read_f64()?)),
        tag::BYTE_ARRAY => {
            let len = cursor.read_i32()?;
            if len < 0 {
                return Err(DecodeError::InvalidValue("NBT byte array length"));
            }
            Ok(Nbt::ByteArray(cursor.read_bytes(len as usize)?.to_vec()))
        }
        tag::STRING => {
            let len = cursor.read_u16()? as usize;
            let bytes = cursor.read_bytes(len)?;
            std::str::from_utf8(bytes)
                .map(|value| Nbt::String(value.to_owned()))
                .map_err(|_| DecodeError::InvalidUtf8)
        }
        tag::LIST => {
            let element_type = cursor.read_u8()?;
            let len = cursor.read_i32()?;
            if len < 0 {
                return Err(DecodeError::InvalidValue("NBT list length"));
            }
            let mut values = Vec::with_capacity((len as usize).min(1024));
            for _ in 0..len {
                values.push(read_payload(cursor, element_type, depth + 1)?);
            }
            Ok(Nbt::List(values))
        }
        tag::COMPOUND => {
            let mut fields = Vec::new();
            loop {
                let child_type = cursor.read_u8()?;
                if child_type == tag::END {
                    break;
                }
                let name_len = cursor.read_u16()? as usize;
                let name_bytes = cursor.read_bytes(name_len)?;
                let name = std::str::from_utf8(name_bytes)
                    .map_err(|_| DecodeError::InvalidUtf8)?
                    .to_owned();
                let value = read_payload(cursor, child_type, depth + 1)?;
                fields.push((name, value));
            }
            Ok(Nbt::Compound(fields))
        }
        tag::INT_ARRAY => {
            let len = cursor.read_i32()?;
            if len < 0 {
                return Err(DecodeError::InvalidValue("NBT int array length"));
            }
            let mut values = Vec::with_capacity((len as usize).min(1024));
            for _ in 0..len {
                values.push(cursor.read_i32()?);
            }
            Ok(Nbt::IntArray(values))
        }
        tag::LONG_ARRAY => {
            let len = cursor.read_i32()?;
            if len < 0 {
                return Err(DecodeError::InvalidValue("NBT long array length"));
            }
            let mut values = Vec::with_capacity((len as usize).min(1024));
            for _ in 0..len {
                values.push(cursor.read_i64()?);
            }
            Ok(Nbt::LongArray(values))
        }
        other => Err(DecodeError::InvalidTag(other)),
    }
}

/// Builds a plain text component as an unnamed NBT string tag.
pub fn text(message: impl Into<String>) -> Nbt {
    Nbt::String(message.into())
}

/// Builds a text component as a compound with a `text` field.
pub fn text_component(message: impl Into<String>) -> Nbt {
    Nbt::Compound(vec![("text".to_owned(), Nbt::String(message.into()))])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_compound() {
        let value = Nbt::Compound(vec![
            ("text".into(), Nbt::String("hello".into())),
            ("count".into(), Nbt::Int(42)),
            (
                "items".into(),
                Nbt::List(vec![Nbt::String("a".into()), Nbt::String("b".into())]),
            ),
        ]);
        let bytes = value.to_bytes();
        assert_eq!(Nbt::decode(&bytes).unwrap(), value);
        assert_eq!(value.plain_text(), "hello");
    }

    #[test]
    fn bare_string_is_a_component() {
        let value = text("Axion");
        assert_eq!(
            Nbt::decode(&value.to_bytes()).unwrap().plain_text(),
            "Axion"
        );
    }
}
