//! Verification of Axion packet ids against the vendored 26.3 protocol JSON.
//!
//! [`axion_protocol::packets::PACKET_ID_MAPPINGS`] lists every packet id
//! constant declared by the protocol crate together with the name used by
//! `data/26.3/protocol.json`. This module walks the order-preserving parser's
//! output to find each state/direction mapper and reports any drift as a
//! human-readable diff.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axion_protocol::packets::PACKET_ID_MAPPINGS;

use crate::json::{self, Json};

/// Default protocol document, relative to the workspace root.
pub const DEFAULT_SOURCE: &str = "data/26.3/protocol.json";

/// Reads a protocol JSON file and verifies every Axion packet id against it.
///
/// Returns one diagnostic per drifted constant. An empty vector means all ids
/// match the vendored document.
pub fn verify_file(path: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    verify(&json::parse(&text).map_err(|error| format!("{}: {error}", path.display()))?)
}

/// Verifies every Axion packet id against an already parsed protocol document.
///
/// Each diagnostic names the state, direction, Rust constant, expected id and
/// the id/name found in the JSON, so an upstream renumbering is easy to spot.
pub fn verify(document: &Json) -> Result<Vec<String>, String> {
    let mut tables: BTreeMap<(&str, &str), BTreeMap<u32, String>> = BTreeMap::new();
    let mut diffs = Vec::new();

    for entry in PACKET_ID_MAPPINGS {
        let key = (entry.state, entry.direction);
        if !tables.contains_key(&key) {
            tables.insert(
                key,
                packet_mappings(document, entry.state, entry.direction)?,
            );
        }
        let table = &tables[&key];
        match table.get(&entry.id) {
            Some(name) if name == entry.name => {}
            Some(actual) => diffs.push(format!(
                "{} {} 0x{:02x} ({}): code expects `{}`, protocol.json has `{}`",
                entry.state, entry.direction, entry.id, entry.constant, entry.name, actual
            )),
            None => {
                let renamed = table
                    .iter()
                    .find(|(_, name)| name.as_str() == entry.name)
                    .map(|(id, _)| *id);
                match renamed {
                    Some(id) => diffs.push(format!(
                        "{} {} ({}): code uses 0x{:02x} for `{}`, protocol.json uses 0x{:02x}",
                        entry.state, entry.direction, entry.constant, entry.id, entry.name, id
                    )),
                    None => diffs.push(format!(
                        "{} {} ({}): code uses 0x{:02x} for `{}`, which is absent from protocol.json",
                        entry.state, entry.direction, entry.constant, entry.id, entry.name
                    )),
                }
            }
        }
    }
    Ok(diffs)
}

/// Extracts the id-to-name mapper for one state and direction.
fn packet_mappings(
    document: &Json,
    state: &str,
    direction: &str,
) -> Result<BTreeMap<u32, String>, String> {
    let state_json = document
        .get(state)
        .ok_or_else(|| format!("protocol.json has no `{state}` state"))?;
    let direction_json = state_json
        .get(direction)
        .ok_or_else(|| format!("protocol.json `{state}` has no `{direction}` packets"))?;
    let types = direction_json
        .get("types")
        .and_then(Json::as_object)
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` has no `types` object"))?;
    let packet = types
        .iter()
        .find(|(name, _)| name == "packet")
        .map(|(_, value)| value)
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` has no `packet` type"))?;
    let container = packet
        .as_array()
        .and_then(|parts| parts.get(1))
        .and_then(Json::as_array)
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` packet is not a container"))?;
    let name_field = container
        .iter()
        .find(|field| field.get("name").and_then(Json::as_str) == Some("name"))
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` packet has no name field"))?;
    let mapper = name_field
        .get("type")
        .and_then(Json::as_array)
        .and_then(|parts| parts.get(1))
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` name is not a mapper"))?;
    let entries = mapper
        .get("mappings")
        .and_then(Json::as_object)
        .ok_or_else(|| format!("protocol.json `{state}/{direction}` mapper has no mappings"))?;

    let mut out = BTreeMap::new();
    for (key, value) in entries {
        let id = parse_id(key).ok_or_else(|| {
            format!("protocol.json `{state}/{direction}` has invalid packet id `{key}`")
        })?;
        let name = value.as_str().ok_or_else(|| {
            format!("protocol.json `{state}/{direction}` id `{key}` has no packet name")
        })?;
        out.insert(id, name.to_owned());
    }
    Ok(out)
}

/// Parses JSON mapper keys such as `0x2a` (and plain decimal keys, if present).
fn parse_id(key: &str) -> Option<u32> {
    match key.strip_prefix("0x").or_else(|| key.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => key.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vendored_json() -> String {
        fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../data/26.3/protocol.json"
        ))
        .expect("vendored protocol JSON must be present")
    }

    #[test]
    fn vendored_json_matches_every_constant() {
        let document = json::parse(&vendored_json()).unwrap();
        let diffs = verify(&document).unwrap();
        assert!(diffs.is_empty(), "packet id drift:\n{}", diffs.join("\n"));
    }

    #[test]
    fn reports_renumbered_id_with_a_clear_diff() {
        let drifted =
            vendored_json().replace("\"0x00\": \"disconnect\"", "\"0x63\": \"disconnect\"");
        let document = json::parse(&drifted).unwrap();
        let diffs = verify(&document).unwrap();
        assert!(
            diffs.iter().any(|diff| diff.contains("login::DISCONNECT")
                && diff.contains("0x00")
                && diff.contains("0x63")),
            "expected a login::DISCONNECT diff, got:\n{}",
            diffs.join("\n")
        );
    }

    #[test]
    fn parses_hex_and_decimal_ids() {
        assert_eq!(parse_id("0x2a"), Some(42));
        assert_eq!(parse_id("0XFF"), Some(255));
        assert_eq!(parse_id("17"), Some(17));
        assert_eq!(parse_id("nope"), None);
    }
}
