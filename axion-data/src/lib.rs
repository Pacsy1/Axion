//! Vanilla Minecraft 26.3 data, extracted from Mojang's server jar at build time.
//!
//! See `build.rs` for how the data is obtained; nothing from Mojang is
//! committed to the repository. This crate exposes:
//!
//! - the complete block-state registry ([`BLOCKS`], [`block`], [`state`]), and
//! - the bundled worldgen JSON, tags and biome-parameter reports ([`file`],
//!   [`files_under`]), parsed with the dependency-free [`json`] reader.

use std::collections::HashMap;
use std::sync::OnceLock;

pub mod json;

/// One block in the vanilla registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockDef {
    /// Namespaced id, e.g. `minecraft:grass_block`.
    pub name: &'static str,
    /// Id of the block's first state.
    pub first_state: u32,
    /// Id of the block's default state.
    pub default_state: u32,
    /// Number of states the block has.
    pub state_count: u32,
    /// Properties in declaration order with their allowed values.
    pub properties: &'static [(&'static str, &'static [&'static str])],
}

include!(concat!(env!("OUT_DIR"), "/blocks.rs"));

static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/vanilla_files.bin"));

fn block_index() -> &'static HashMap<&'static str, &'static BlockDef> {
    static INDEX: OnceLock<HashMap<&'static str, &'static BlockDef>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map = HashMap::with_capacity(BLOCKS.len() * 2);
        for def in BLOCKS {
            map.insert(def.name, def);
            if let Some(short) = def.name.strip_prefix("minecraft:") {
                map.insert(short, def);
            }
        }
        map
    })
}

/// Looks up a block by name, with or without the `minecraft:` prefix.
pub fn block(name: &str) -> Option<&'static BlockDef> {
    block_index().get(name).copied()
}

/// The block that owns state `id`.
pub fn block_of_state(id: u32) -> Option<&'static BlockDef> {
    if id >= STATE_COUNT {
        return None;
    }
    let index = BLOCKS.partition_point(|def| def.first_state <= id) - 1;
    Some(&BLOCKS[index])
}

impl BlockDef {
    /// Whether `id` is one of this block's states.
    pub const fn owns(&self, id: u32) -> bool {
        id >= self.first_state && id < self.first_state + self.state_count
    }

    /// Value index of every property for state `id`, in declaration order.
    pub fn property_indices(&self, id: u32) -> Option<Vec<usize>> {
        if !self.owns(id) {
            return None;
        }
        let mut rest = (id - self.first_state) as usize;
        let mut indices = vec![0; self.properties.len()];
        for (slot, (_, values)) in indices.iter_mut().zip(self.properties).rev() {
            *slot = rest % values.len();
            rest /= values.len();
        }
        Some(indices)
    }

    /// Value of property `key` in state `id`.
    pub fn property(&self, id: u32, key: &str) -> Option<&'static str> {
        let indices = self.property_indices(id)?;
        self.properties
            .iter()
            .zip(indices)
            .find(|((name, _), _)| *name == key)
            .map(|((_, values), index)| values[index])
    }

    /// State `id` with property `key` set to `value`.
    pub fn with_property(&self, id: u32, key: &str, value: &str) -> Option<u32> {
        let mut indices = self.property_indices(id)?;
        let slot = self.properties.iter().position(|(name, _)| *name == key)?;
        indices[slot] = self.properties[slot].1.iter().position(|v| *v == value)?;
        Some(self.state_from_indices(&indices))
    }

    fn state_from_indices(&self, indices: &[usize]) -> u32 {
        let mut index = 0usize;
        for ((_, values), &value) in self.properties.iter().zip(indices) {
            index = index * values.len() + value;
        }
        self.first_state + index as u32
    }

    /// Canonical `name[key=value,...]` text for state `id`; plain name for the
    /// default state.
    pub fn state_key(&self, id: u32) -> Option<String> {
        let indices = self.property_indices(id)?;
        if id == self.default_state || self.properties.is_empty() {
            return Some(self.name.to_owned());
        }
        let props: Vec<String> = self
            .properties
            .iter()
            .zip(indices)
            .map(|((key, values), index)| format!("{key}={}", values[index]))
            .collect();
        Some(format!("{}[{}]", self.name, props.join(",")))
    }
}

/// Resolves `name` or `name[key=value,...]` to a state id.
///
/// Unlisted properties keep their default values, as in vanilla block-state
/// parsing. Unknown blocks, properties or values return `None`.
pub fn state(key: &str) -> Option<u32> {
    let (name, props) = match key.split_once('[') {
        Some((name, rest)) => (name, Some(rest.strip_suffix(']')?)),
        None => (key, None),
    };
    let def = block(name)?;
    let mut id = def.default_state;
    for pair in props
        .into_iter()
        .flat_map(|p| p.split(','))
        .filter(|p| !p.is_empty())
    {
        let (k, v) = pair.split_once('=')?;
        id = def.with_property(id, k.trim(), v.trim())?;
    }
    Some(id)
}

fn file_index() -> &'static HashMap<&'static str, &'static str> {
    static INDEX: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let read_u32 = |at: usize| {
            u32::from_le_bytes([BUNDLE[at], BUNDLE[at + 1], BUNDLE[at + 2], BUNDLE[at + 3]])
                as usize
        };
        let count = read_u32(0);
        let mut at = 4;
        let mut map = HashMap::with_capacity(count);
        for _ in 0..count {
            let path_len = read_u32(at);
            at += 4;
            let path = std::str::from_utf8(&BUNDLE[at..at + path_len]).expect("utf-8 path");
            at += path_len;
            let len = read_u32(at);
            at += 4;
            let text = std::str::from_utf8(&BUNDLE[at..at + len]).expect("utf-8 data file");
            at += len;
            map.insert(path, text);
        }
        map
    })
}

/// A bundled data file by generator-output path, e.g.
/// `data/minecraft/worldgen/noise_settings/overworld.json`.
pub fn file(path: &str) -> Option<&'static str> {
    file_index().get(path).copied()
}

/// All bundled files whose path starts with `prefix`, sorted by path.
pub fn files_under(prefix: &str) -> Vec<(&'static str, &'static str)> {
    let mut files: Vec<_> = file_index()
        .iter()
        .filter(|(path, _)| path.starts_with(prefix))
        .map(|(path, text)| (*path, *text))
        .collect();
    files.sort_unstable();
    files
}

/// Resolves a registry reference like `minecraft:overworld/continents` in
/// worldgen registry `kind` (e.g. `density_function`) to its parsed JSON.
pub fn worldgen(kind: &str, id: &str) -> Option<json::Json> {
    let (namespace, path) = id.split_once(':').unwrap_or(("minecraft", id));
    let text = file(&format!("data/{namespace}/worldgen/{kind}/{path}.json"))?;
    Some(json::parse(text).unwrap_or_else(|e| panic!("bundled {kind} {id}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_matches_known_vanilla_ids() {
        assert_eq!(STATE_COUNT, 35_723);
        assert_eq!(STATE_BITS, 16);
        assert_eq!(state("minecraft:air"), Some(0));
        assert_eq!(state("stone"), Some(1));
        assert_eq!(state("grass_block"), Some(9));
        assert_eq!(state("grass_block[snowy=true]"), Some(8));
        assert_eq!(state("minecraft:water"), Some(ids::WATER));
        assert_eq!(ids::WATER, 89);
        assert_eq!(state("water[level=1]"), Some(90));
        assert_eq!(state("oak_log[axis=x]"), Some(139));
        assert_eq!(state("bedrock"), Some(ids::BEDROCK));
        assert_eq!(state("nope"), None);
        assert_eq!(state("grass_block[snowy=maybe]"), None);
    }

    #[test]
    fn state_keys_roundtrip_for_every_state() {
        for id in 0..STATE_COUNT {
            let def = block_of_state(id).unwrap();
            let key = def.state_key(id).unwrap();
            assert_eq!(state(&key), Some(id), "{key}");
        }
        assert!(block_of_state(STATE_COUNT).is_none());
    }

    #[test]
    fn worldgen_files_are_bundled() {
        let settings = worldgen("noise_settings", "minecraft:overworld").unwrap();
        assert!(settings.get("noise_router").is_some());
        assert!(file("reports/biome_parameters/minecraft/overworld.json").is_some());
        assert!(!files_under("data/minecraft/worldgen/density_function/").is_empty());
    }
}
