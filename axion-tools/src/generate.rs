//! Regenerates the pre-encoded 26.3 configuration registry blob.
//!
//! The output format is the same as the retired Python generator:
//!
//! ```text
//! magic "AXRG\x01"
//! varint registry_count
//! for each registry:
//!     varint id_len + id bytes
//!     varint entry_count
//!     for each entry:
//!         varint key_len + key bytes
//!         u8 1 (NBT present) or 0
//!         if present: u32 little-endian length + raw unnamed-root NBT
//! ```
//!
//! NBT strings use a big-endian `u16` length and all numeric payloads are
//! big-endian, matching Minecraft's network ("big") NBT variant.

use std::fs;
use std::path::Path;

use axion_protocol::Writer;

use crate::json::Json;

/// Default captured login packet, relative to the workspace root.
pub const DEFAULT_SOURCE: &str = "data/26.3/loginPacket.json";
/// Default committed registry blob, relative to the workspace root.
pub const DEFAULT_OUTPUT: &str = "axion-protocol/data/registries-26.3.bin";

/// Summary of one generation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Number of bytes written to the blob.
    pub bytes: usize,
    /// Number of registries encoded.
    pub registries: usize,
    /// Number of registry entries encoded.
    pub entries: usize,
}

const TAG_END: u8 = 0;
const TAG_BYTE: u8 = 1;
const TAG_SHORT: u8 = 2;
const TAG_INT: u8 = 3;
const TAG_LONG: u8 = 4;
const TAG_FLOAT: u8 = 5;
const TAG_DOUBLE: u8 = 6;
const TAG_BYTE_ARRAY: u8 = 7;
const TAG_STRING: u8 = 8;
const TAG_LIST: u8 = 9;
const TAG_COMPOUND: u8 = 10;
const TAG_INT_ARRAY: u8 = 11;
const TAG_LONG_ARRAY: u8 = 12;

/// Encodes `source` into `target`, returning byte and entry counts.
pub fn generate(source: &Path, target: &Path) -> Result<Stats, String> {
    let text = fs::read_to_string(source)
        .map_err(|error| format!("could not read {}: {error}", source.display()))?;
    let document =
        crate::json::parse(&text).map_err(|error| format!("{}: {error}", source.display()))?;
    let registries = document
        .get("dimensionCodec")
        .and_then(Json::as_object)
        .ok_or_else(|| "loginPacket.json has no dimensionCodec object".to_owned())?;

    let mut out = Writer::with_capacity(256 * 1024);
    out.write_bytes(b"AXRG\x01")
        .write_varint(registries.len() as i32);

    let mut entries_total = 0usize;
    for (registry_id, registry) in registries {
        out.write_varint(registry_id.len() as i32)
            .write_bytes(registry_id.as_bytes());
        let entries = registry
            .get("entries")
            .and_then(Json::as_array)
            .ok_or_else(|| format!("registry {registry_id} has no entries array"))?;
        out.write_varint(entries.len() as i32);
        entries_total += entries.len();
        for entry in entries {
            let key = entry
                .get("key")
                .and_then(Json::as_str)
                .ok_or_else(|| format!("registry {registry_id} has an entry without a key"))?;
            out.write_varint(key.len() as i32)
                .write_bytes(key.as_bytes());
            let value = entry
                .get("value")
                .ok_or_else(|| format!("entry {key} has no value"))?;
            if value.is_null() {
                out.write_u8(0);
                continue;
            }
            out.write_u8(1);
            let nbt = root(value)?;
            // The blob's NBT lengths are little-endian; NBT payloads are big-endian.
            out.write_bytes(&(nbt.len() as u32).to_le_bytes());
            out.write_bytes(&nbt);
        }
    }

    let bytes = out.len();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    fs::write(target, out.as_slice())
        .map_err(|error| format!("could not write {}: {error}", target.display()))?;
    Ok(Stats {
        bytes,
        registries: registries.len(),
        entries: entries_total,
    })
}

fn tag_id(name: &str) -> Result<u8, String> {
    Ok(match name {
        "end" => TAG_END,
        "byte" => TAG_BYTE,
        "short" => TAG_SHORT,
        "int" => TAG_INT,
        "long" => TAG_LONG,
        "float" => TAG_FLOAT,
        "double" => TAG_DOUBLE,
        "byteArray" => TAG_BYTE_ARRAY,
        "string" => TAG_STRING,
        "list" => TAG_LIST,
        "compound" => TAG_COMPOUND,
        "intArray" => TAG_INT_ARRAY,
        "longArray" => TAG_LONG_ARRAY,
        other => return Err(format!("unsupported NBT tag type: {other}")),
    })
}

fn number(value: &Json) -> Result<f64, String> {
    let text = value
        .number_text()
        .ok_or_else(|| format!("expected a JSON number, found {value:?}"))?;
    text.parse::<f64>()
        .map_err(|error| format!("invalid number {text}: {error}"))
}

fn integer(value: &Json) -> Result<i64, String> {
    let text = value
        .number_text()
        .ok_or_else(|| format!("expected an integer, found {value:?}"))?;
    match text.parse::<i64>() {
        Ok(number) => Ok(number),
        Err(_) => {
            // Python's `int(float)` truncates toward zero; keep that behaviour
            // for captures that encode an integer as a JSON decimal.
            let float = text
                .parse::<f64>()
                .map_err(|error| format!("invalid integer {text}: {error}"))?;
            if !float.is_finite() {
                return Err(format!("non-finite integer {text}"));
            }
            Ok(float as i64)
        }
    }
}

/// Decodes plain integers and minecraft-data's `[high, low]` long form.
fn long_value(value: &Json) -> Result<i64, String> {
    if let Some(parts) = value.as_array() {
        if parts.len() != 2 {
            return Err("long pair must contain exactly two integers".to_owned());
        }
        let high = integer(&parts[0])? as u64;
        let low = integer(&parts[1])? as u64;
        return Ok(((high << 32) | (low & 0xffff_ffff)) as i64);
    }
    integer(value)
}

fn nbt_string(out: &mut Writer, value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    let len = u16::try_from(bytes.len())
        .map_err(|_| format!("NBT string too long ({} bytes)", bytes.len()))?;
    out.write_u16(len).write_bytes(bytes);
    Ok(())
}

fn payload(tag_type: u8, value: &Json, out: &mut Writer) -> Result<(), String> {
    match tag_type {
        TAG_END => Ok(()),
        TAG_BYTE => {
            let number = i8::try_from(integer(value)?)
                .map_err(|_| format!("byte value out of range: {value:?}"))?;
            out.write_u8(number as u8);
            Ok(())
        }
        TAG_SHORT => {
            let number = i16::try_from(integer(value)?)
                .map_err(|_| format!("short value out of range: {value:?}"))?;
            out.write_u16(number as u16);
            Ok(())
        }
        TAG_INT => {
            let number = i32::try_from(integer(value)?)
                .map_err(|_| format!("int value out of range: {value:?}"))?;
            out.write_i32(number);
            Ok(())
        }
        TAG_LONG => {
            out.write_i64(long_value(value)?);
            Ok(())
        }
        TAG_FLOAT => {
            out.write_f32(number(value)? as f32);
            Ok(())
        }
        TAG_DOUBLE => {
            out.write_f64(number(value)?);
            Ok(())
        }
        TAG_BYTE_ARRAY => {
            let values = value
                .as_array()
                .ok_or_else(|| "byteArray value must be an array".to_owned())?;
            out.write_i32(values.len() as i32);
            for item in values {
                // The Python generator masks each value with 0xff.
                out.write_u8(integer(item)? as u8);
            }
            Ok(())
        }
        TAG_STRING => {
            let text = value
                .as_str()
                .ok_or_else(|| format!("string value must be text, found {value:?}"))?;
            nbt_string(out, text)
        }
        TAG_LIST => {
            let inner = value
                .get("type")
                .and_then(Json::as_str)
                .ok_or_else(|| "list has no inner type".to_owned())?;
            let inner_id = tag_id(inner)?;
            let items = value
                .get("value")
                .and_then(Json::as_array)
                .ok_or_else(|| "list has no value array".to_owned())?;
            out.write_u8(inner_id).write_i32(items.len() as i32);
            for item in items {
                payload(inner_id, item, out)?;
            }
            Ok(())
        }
        TAG_COMPOUND => {
            let fields = value
                .as_object()
                .ok_or_else(|| "compound value must be an object".to_owned())?;
            for (name, typed) in fields {
                let child_type = typed
                    .get("type")
                    .and_then(Json::as_str)
                    .ok_or_else(|| format!("compound field {name} has no type"))?;
                let child_id = tag_id(child_type)?;
                let child_value = typed
                    .get("value")
                    .ok_or_else(|| format!("compound field {name} has no value"))?;
                out.write_u8(child_id);
                nbt_string(out, name)?;
                payload(child_id, child_value, out)?;
            }
            out.write_u8(TAG_END);
            Ok(())
        }
        TAG_INT_ARRAY => {
            let values = value
                .as_array()
                .ok_or_else(|| "intArray value must be an array".to_owned())?;
            out.write_i32(values.len() as i32);
            for item in values {
                let number = i32::try_from(integer(item)?)
                    .map_err(|_| format!("intArray value out of range: {item:?}"))?;
                out.write_i32(number);
            }
            Ok(())
        }
        TAG_LONG_ARRAY => {
            let values = value
                .as_array()
                .ok_or_else(|| "longArray value must be an array".to_owned())?;
            out.write_i32(values.len() as i32);
            for item in values {
                out.write_i64(long_value(item)?);
            }
            Ok(())
        }
        other => Err(format!("unsupported NBT tag type: {other}")),
    }
}

fn root(typed: &Json) -> Result<Vec<u8>, String> {
    let name = typed
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| "NBT root has no type".to_owned())?;
    let id = tag_id(name)?;
    let value = typed
        .get("value")
        .ok_or_else(|| "NBT root has no value".to_owned())?;
    let mut out = Writer::with_capacity(64);
    out.write_u8(id);
    payload(id, value, &mut out)?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    #[test]
    fn long_pairs_match_minecraft_data() {
        assert_eq!(long_value(&parse("[0,2345]").unwrap()).unwrap(), 2345);
        assert_eq!(long_value(&parse("[-1,-1]").unwrap()).unwrap(), -1);
        assert_eq!(
            long_value(&parse("[-671803356,-856742542]").unwrap()).unwrap(),
            -2_885_373_439_924_820_622
        );
    }

    #[test]
    fn root_tag_writes_network_nbt() {
        let typed =
            parse("{\"type\":\"compound\",\"value\":{\"n\":{\"type\":\"int\",\"value\":7}}}")
                .unwrap();
        assert_eq!(
            root(&typed).unwrap(),
            vec![10, 3, 0, 1, b'n', 0, 0, 0, 7, 0]
        );
    }

    #[test]
    fn tagged_list_uses_declared_inner_type() {
        let typed =
            parse("{\"type\":\"list\",\"value\":{\"type\":\"string\",\"value\":[\"a\"]}}").unwrap();
        let mut out = Writer::new();
        payload(
            TAG_LIST,
            &parse("{\"type\":\"string\",\"value\":[\"a\"]}").unwrap(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out.as_slice(), &[TAG_STRING, 0, 0, 0, 1, 0, 1, b'a']);
        assert_eq!(
            root(&typed).unwrap(),
            vec![TAG_LIST, TAG_STRING, 0, 0, 0, 1, 0, 1, b'a']
        );
    }
}
