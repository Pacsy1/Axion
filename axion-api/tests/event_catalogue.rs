//! Dependency-free drift check for the frozen plugin event catalogue.
//!
//! Reads `axion-api/src/lib.rs`, `axion-api/src/abi.rs` and the repository-root
//! `EVENT_CATALOGUE.md` with `std` only. Every public `EVENT_*` and `PK_*`
//! constant must appear in the catalogue with its numeric id, and event/packet
//! ids must be unique.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct Constant {
    name: String,
    value: u32,
}

fn read_file(relative_to_manifest: &str) -> String {
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative_to_manifest);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn leading_ident(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Scans single-line `pub const PREFIX_*: u32 = N;` declarations. Comments and
/// doc lines never begin with `pub const ` after trimming, so no lexer is
/// needed for the current source layout.
fn scan_constants(source: &str, prefix: &str) -> Vec<Constant> {
    let mut constants = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let line_number = index + 1;
        let Some(rest) = line.trim().strip_prefix("pub const ") else {
            continue;
        };
        let name = leading_ident(rest);
        if !name.starts_with(prefix) {
            continue;
        }
        assert!(
            name.len() > prefix.len(),
            "empty {prefix} constant name on line {line_number}"
        );
        let after_name = rest[name.len()..].trim_start();
        let Some(equals) = after_name.find('=') else {
            panic!("missing value for {name} on line {line_number}");
        };
        let digits: String = after_name[equals + 1..]
            .chars()
            .skip_while(|c| c.is_ascii_whitespace())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        assert!(
            !digits.is_empty(),
            "non-numeric value for {name} on line {line_number}"
        );
        let value: u32 = digits
            .parse()
            .unwrap_or_else(|_| panic!("invalid u32 for {name} on line {line_number}"));
        constants.push(Constant { name, value });
    }
    constants
}

/// Finds `#[repr(C)]` structs that are event payloads (or their borrowed
/// string/byte/header/context helpers) in `axion-api/src/abi.rs`.
fn scan_event_structs(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut repr_c = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "#[repr(C)]" {
            repr_c = true;
            continue;
        }
        if !repr_c {
            continue;
        }
        if trimmed.starts_with("#[") {
            continue;
        }
        repr_c = false;
        let Some(rest) = trimmed.strip_prefix("pub struct ") else {
            continue;
        };
        let name = leading_ident(rest);
        let is_event_struct = matches!(
            name.as_str(),
            "AxionStr" | "AxionBytes" | "AxionEventHeader" | "AxionEventContext"
        ) || name.ends_with("Event");
        if is_event_struct {
            names.push(name);
        }
    }
    names
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// True when `needle` occurs as a whole identifier, not as a prefix of another
/// constant name (`EVENT_PLAYER_JOIN` must not be satisfied by
/// `EVENT_PLAYER_JOIN_EXTRA`).
fn contains_ident(haystack: &str, needle: &str) -> bool {
    assert!(!needle.is_empty(), "empty identifier");
    let bytes = haystack.as_bytes();
    let wanted = needle.as_bytes();
    let mut offset = 0;
    while let Some(found) = haystack[offset..].find(needle) {
        let start = offset + found;
        let end = start + wanted.len();
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn has_number_token(line: &str, value: u32) -> bool {
    let wanted = value.to_string();
    let bytes = line.as_bytes();
    let digits = wanted.as_bytes();
    let mut offset = 0;
    while let Some(found) = line[offset..].find(&wanted) {
        let start = offset + found;
        let end = start + digits.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_digit();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_digit();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn documented_with_id(catalogue: &str, constant: &Constant) -> bool {
    catalogue
        .lines()
        .any(|line| contains_ident(line, &constant.name) && has_number_token(line, constant.value))
}

#[test]
fn every_public_event_and_packet_constant_is_documented() {
    let source = read_file("src/lib.rs");
    let catalogue = read_file("../EVENT_CATALOGUE.md");
    let events = scan_constants(&source, "EVENT_");
    let kinds = scan_constants(&source, "PK_");

    assert!(!events.is_empty(), "no EVENT_ constants found in lib.rs");
    assert!(!kinds.is_empty(), "no PK_ constants found in lib.rs");

    for constant in events.iter().chain(kinds.iter()) {
        assert!(
            documented_with_id(&catalogue, constant),
            "{} = {} is missing from EVENT_CATALOGUE.md",
            constant.name,
            constant.value
        );
    }
}

#[test]
fn numeric_event_and_packet_ids_are_unique() {
    let source = read_file("src/lib.rs");
    for prefix in ["EVENT_", "PK_"] {
        let constants = scan_constants(&source, prefix);
        let mut by_id: HashMap<u32, &str> = HashMap::new();
        let mut by_name: HashSet<&str> = HashSet::new();
        for constant in &constants {
            if let Some(previous) = by_id.insert(constant.value, constant.name.as_str()) {
                panic!(
                    "duplicate {prefix} id {}: {previous} and {}",
                    constant.value, constant.name
                );
            }
            assert!(
                by_name.insert(constant.name.as_str()),
                "duplicate constant name {}",
                constant.name
            );
        }
    }
}

#[test]
fn catalogue_covers_the_frozen_contract_sections() {
    let catalogue = read_file("../EVENT_CATALOGUE.md");
    let abi = read_file("src/abi.rs");

    for phrase in [
        "append-only",
        "never reused",
        "field_allowed",
        "FIELD_CHAT_MESSAGE",
        "FIELD_PLAYER_NAME",
        "FIELD_PACKET_PAYLOAD",
        "field write wins",
        "priority",
        "registration order",
        "AXION_CAP_MULTI_THREAD_DISPATCH",
    ] {
        assert!(
            catalogue.contains(phrase),
            "EVENT_CATALOGUE.md is missing required contract text: {phrase}"
        );
    }

    let structs = scan_event_structs(&abi);
    assert!(
        !structs.is_empty(),
        "no #[repr(C)] event structs found in abi.rs"
    );
    for name in structs {
        assert!(
            contains_ident(&catalogue, &name),
            "#[repr(C)] event struct {name} is missing from EVENT_CATALOGUE.md"
        );
    }
}
