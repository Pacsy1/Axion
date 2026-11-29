//! Pre-encoded vanilla 26.3 registry data, sent during configuration.
//!
//! The blob is produced by the Rust `axion-tools gen_registries` binary from the
//! captured vanilla `loginPacket.json`. Keeping it as bytes avoids a JSON parser
//! and an NBT encoder in the hot path, and lets the server send registries verbatim.

use std::sync::OnceLock;

use crate::codec::{Cursor, DecodeError, Result};

const BLOB: &[u8] = include_bytes!("../data/registries-26.3.bin");
const MAGIC: &[u8] = b"AXRG\x01";

/// One entry of a registry.
#[derive(Debug, Clone, Copy)]
pub struct RegistryEntry {
    /// Registry key, e.g. `minecraft:overworld`.
    pub key: &'static str,
    /// Serialised unnamed root NBT tag (empty if the entry has no data).
    pub nbt: &'static [u8],
}

/// A registry sent in a configuration `registry_data` packet.
#[derive(Debug, Clone)]
pub struct Registry {
    /// Namespaced registry id.
    pub id: String,
    /// Registry entries in vanilla order (the order defines holder ids).
    pub entries: Vec<RegistryEntry>,
}

static REGISTRIES: OnceLock<Vec<Registry>> = OnceLock::new();

/// Returns all 32 vanilla 26.3 registries, parsed once on first use.
pub fn registries() -> &'static [Registry] {
    REGISTRIES.get_or_init(|| parse_blob().expect("bundled registry blob is valid"))
}

/// Looks up a registry by id.
pub fn registry(id: &str) -> Option<&'static Registry> {
    registries().iter().find(|registry| registry.id == id)
}

/// Returns the index of `key` in a registry (its holder id).
pub fn registry_index(id: &str, key: &str) -> Option<usize> {
    registry(id)?
        .entries
        .iter()
        .position(|entry| entry.key == key)
}

fn parse_blob() -> Result<Vec<Registry>> {
    let mut cursor = Cursor::new(BLOB);
    if cursor.read_bytes(MAGIC.len())? != MAGIC {
        return Err(DecodeError::InvalidValue("registry magic"));
    }
    let count = cursor.read_varint()?;
    if !(1..=128).contains(&count) {
        return Err(DecodeError::TooLarge { limit: 128 });
    }
    let mut result = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let id_len = cursor.read_varint()? as usize;
        let id = std::str::from_utf8(cursor.read_bytes(id_len)?)
            .map_err(|_| DecodeError::InvalidUtf8)?
            .to_owned();
        let entry_count = cursor.read_varint()?;
        if entry_count < 0 || entry_count > 4096 {
            return Err(DecodeError::TooLarge { limit: 4096 });
        }
        let mut entries = Vec::with_capacity(entry_count as usize);
        for _ in 0..entry_count {
            let key_len = cursor.read_varint()? as usize;
            let key = std::str::from_utf8(cursor.read_bytes(key_len)?)
                .map_err(|_| DecodeError::InvalidUtf8)?;
            // Static slices are safe: the backing blob is a `static`.
            let key: &'static str = unsafe { std::mem::transmute::<&str, &'static str>(key) };
            let present = cursor.read_u8()?;
            let nbt = if present == 0 {
                &[][..]
            } else {
                let raw = cursor.read_bytes(4)?;
                let len = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
                if len > 1024 * 1024 {
                    return Err(DecodeError::TooLarge { limit: 1024 * 1024 });
                }
                let bytes = cursor.read_bytes(len)?;
                unsafe { std::mem::transmute::<&[u8], &'static [u8]>(bytes) }
            };
            entries.push(RegistryEntry { key, nbt });
        }
        result.push(Registry { id, entries });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_is_well_formed() {
        let all = registries();
        assert_eq!(all.len(), 32);
        assert_eq!(
            registry_index("minecraft:dimension_type", "minecraft:overworld"),
            Some(0)
        );
        assert!(registry("minecraft:chat_type").unwrap().entries.len() >= 7);
    }

    #[test]
    fn every_entry_has_valid_nbt() {
        for registry in registries() {
            for entry in &registry.entries {
                if !entry.nbt.is_empty() {
                    crate::nbt::Nbt::decode(entry.nbt)
                        .unwrap_or_else(|error| panic!("{} {}: {error}", registry.id, entry.key));
                }
            }
        }
    }
}
