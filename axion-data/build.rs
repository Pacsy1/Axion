//! Extracts vanilla 26.3 data from Mojang's official server jar and embeds it.
//!
//! Nothing from Mojang is committed to the repository. On the first build this
//! script downloads the 26.3 `server.jar` from Mojang's CDN (SHA-1 pinned),
//! runs its built-in data generator (`net.minecraft.data.Main --reports
//! --server`) with the system `java`, and caches the output under
//! `target/vanilla-26.3/`. Later builds reuse the cache.
//!
//! Overrides (useful offline or in CI):
//! - `AXION_VANILLA_DATA=<dir>`: an existing generator output directory (the one
//!   containing `reports/` and `data/`); nothing is downloaded or run.
//! - `AXION_VANILLA_JAR=<file>`: a local copy of the 26.3 `server.jar`; its SHA-1
//!   is still verified.
//! - `AXION_JAVA=<path>`: the `java` executable (Java 25+), default `java`.
//!
//! Outputs in `OUT_DIR`:
//! - `blocks.rs`: the complete block-state registry (names, properties, ids).
//! - `vanilla_files.bin`: worldgen JSON, worldgen-relevant tags and biome
//!   parameter reports, in a simple length-prefixed bundle.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[allow(dead_code)]
#[path = "src/json.rs"]
mod json;

use json::Json;

const VERSION: &str = "26.3";
const JAR_URL: &str =
    "https://piston-data.mojang.com/v1/objects/33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c/server.jar";
const JAR_SHA1: &str = "33680f5f2ac32864d6d7cf5e56a705fdb3e05f4c";
/// Marker written after a complete, successful generator run.
const COMPLETE_MARKER: &str = ".axion-complete";

/// Generator output subtrees embedded in the binary.
const BUNDLED_DIRS: &[&str] = &[
    "data/minecraft/worldgen",
    "data/minecraft/tags/block",
    "data/minecraft/tags/fluid",
    "data/minecraft/tags/worldgen",
    "reports/biome_parameters",
];

/// Blocks exposed as named constants in `ids`.
const NAMED_BLOCKS: &[&str] = &[
    "air",
    "stone",
    "grass_block",
    "dirt",
    "bedrock",
    "water",
    "lava",
    "sand",
    "gravel",
    "deepslate",
    "cave_air",
    "void_air",
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/json.rs");
    for var in ["AXION_VANILLA_DATA", "AXION_VANILLA_JAR", "AXION_JAVA"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let generated = match env::var_os("AXION_VANILLA_DATA") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let cache = cache_dir();
            if let Err(error) = ensure_extracted(&cache) {
                panic!(
                    "\n\naxion-data: could not prepare vanilla {VERSION} data in {}:\n  {error}\n\n\
                     Axion generates vanilla-exact worlds from Mojang's own data, which is\n\
                     extracted from the official {VERSION} server.jar at build time (nothing\n\
                     from Mojang is committed). This needs `curl` and Java 25+ on PATH and\n\
                     network access on the first build. Alternatively set\n\
                     AXION_VANILLA_JAR=<server.jar> or AXION_VANILLA_DATA=<generator output>.\n\n",
                    cache.display()
                );
            }
            cache.join("generated")
        }
    };
    println!(
        "cargo:rerun-if-changed={}",
        generated.join("reports/blocks.json").display()
    );

    let blocks_json = fs::read_to_string(generated.join("reports/blocks.json"))
        .unwrap_or_else(|error| panic!("axion-data: reading blocks.json: {error}"));
    let blocks = json::parse(&blocks_json).expect("axion-data: blocks.json is not valid JSON");
    fs::write(out_dir.join("blocks.rs"), generate_blocks(&blocks))
        .expect("axion-data: writing blocks.rs");

    let bundle = bundle_files(&generated);
    fs::write(out_dir.join("vanilla_files.bin"), bundle)
        .expect("axion-data: writing vanilla_files.bin");
}

/// `target/vanilla-26.3`, next to the workspace's build artefacts.
fn cache_dir() -> PathBuf {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let target = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("..").join("target"));
    target.join(format!("vanilla-{VERSION}"))
}

fn ensure_extracted(cache: &Path) -> Result<(), String> {
    let generated = cache.join("generated");
    if generated.join(COMPLETE_MARKER).is_file() {
        return Ok(());
    }
    fs::create_dir_all(cache).map_err(|e| format!("creating cache dir: {e}"))?;
    let jar = match env::var_os("AXION_VANILLA_JAR") {
        Some(path) => PathBuf::from(path),
        None => {
            let jar = cache.join("server.jar");
            if !jar.is_file() || verify_sha1(&jar).is_err() {
                download(JAR_URL, &jar)?;
            }
            jar
        }
    };
    verify_sha1(&jar)?;

    // The bundler unpacks libraries into the working directory.
    let work = cache.join("work");
    fs::create_dir_all(&work).map_err(|e| format!("creating work dir: {e}"))?;
    let _ = fs::remove_dir_all(&generated);
    let java = env::var_os("AXION_JAVA").unwrap_or_else(|| "java".into());
    let jar = fs::canonicalize(&jar).map_err(|e| format!("resolving jar path: {e}"))?;
    let status = Command::new(&java)
        .current_dir(&work)
        .arg("-DbundlerMainClass=net.minecraft.data.Main")
        .arg("-jar")
        .arg(&jar)
        .args(["--reports", "--server", "--output"])
        .arg(&generated)
        .status()
        .map_err(|e| format!("running {}: {e}", Path::new(&java).display()))?;
    if !status.success() {
        return Err(format!("vanilla data generator failed ({status})"));
    }
    if !generated.join("reports/blocks.json").is_file() {
        return Err("data generator did not write reports/blocks.json".to_owned());
    }
    fs::write(generated.join(COMPLETE_MARKER), JAR_SHA1)
        .map_err(|e| format!("writing completion marker: {e}"))
}

fn download(url: &str, dest: &Path) -> Result<(), String> {
    let partial = dest.with_extension("jar.part");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&partial)
        .arg(url)
        .status()
        .map_err(|e| format!("running curl: {e}"))?;
    if !status.success() {
        return Err(format!("downloading {url} failed ({status})"));
    }
    fs::rename(&partial, dest).map_err(|e| format!("moving download into place: {e}"))
}

fn verify_sha1(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let digest = sha1_hex(&bytes);
    if digest == JAR_SHA1 {
        Ok(())
    } else {
        Err(format!(
            "{} has SHA-1 {digest}, expected {JAR_SHA1} (vanilla {VERSION} server.jar)",
            path.display()
        ))
    }
}

/// Minimal SHA-1 (FIPS 180-4), used only to pin the downloaded jar.
fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    h.iter().fold(String::new(), |mut out, word| {
        let _ = write!(out, "{word:08x}");
        out
    })
}

/// Emits the block registry, verifying vanilla's state-id layout as it goes.
///
/// Vanilla numbers a block's states as the cartesian product of its properties
/// sorted by property name (`StateDefinition` keeps them in a sorted map), with
/// the last property varying fastest. The report lists properties in
/// declaration order, so they are sorted here; the runtime relies on this
/// layout to compute ids, so any deviation fails the build.
fn generate_blocks(blocks: &Json) -> String {
    let entries = blocks.as_object().expect("blocks.json root object");
    let mut out = String::new();
    out.push_str("// @generated by axion-data/build.rs from the vanilla 26.3 blocks report.\n\n");
    let mut rows = Vec::new();
    for (name, block) in entries {
        let mut props: Vec<(&str, Vec<&str>)> = block
            .get("properties")
            .and_then(Json::as_object)
            .map(|fields| {
                fields
                    .iter()
                    .map(|(key, values)| {
                        let values = values
                            .as_array()
                            .expect("property values")
                            .iter()
                            .map(|v| v.as_str().expect("property value"))
                            .collect();
                        (key.as_str(), values)
                    })
                    .collect()
            })
            .unwrap_or_default();
        props.sort_by_key(|(key, _)| *key);
        let states = block
            .get("states")
            .and_then(Json::as_array)
            .expect("states");
        let first = states
            .iter()
            .map(|s| s.get("id").and_then(Json::as_i64).expect("state id"))
            .min()
            .expect("at least one state") as u32;
        let mut default = None;
        for state in states {
            let id = state.get("id").and_then(Json::as_i64).expect("state id") as u32;
            let mut index = 0u32;
            for (key, values) in &props {
                let value = state
                    .get("properties")
                    .and_then(|p| p.get(key))
                    .and_then(Json::as_str)
                    .expect("state property");
                let position = values
                    .iter()
                    .position(|v| *v == value)
                    .expect("known value");
                index = index * values.len() as u32 + position as u32;
            }
            assert_eq!(
                id,
                first + index,
                "{name}: state layout differs from vanilla's cartesian ordering"
            );
            if state.get("default").and_then(Json::as_bool) == Some(true) {
                default = Some(id);
            }
        }
        let count = states.len() as u32;
        let default = default.expect("default state");
        rows.push((first, default, count, name.as_str(), props));
    }
    // blocks.json is sorted by name; the registry (and state ids) are not.
    rows.sort_by_key(|row| row.0);
    let mut total = 0u32;
    let mut named = BTreeMap::new();
    let mut defs = String::new();
    for (first, default, count, name, props) in rows {
        assert_eq!(first, total, "{name}: state ids are not contiguous");
        total += count;
        let short = name.strip_prefix("minecraft:").unwrap_or(name);
        if NAMED_BLOCKS.contains(&short) {
            named.insert(short.to_ascii_uppercase(), (first, default, count));
        }
        let _ = write!(
            defs,
            "    BlockDef {{ name: {name:?}, first_state: {first}, default_state: {default}, state_count: {count}, properties: &["
        );
        for (key, values) in &props {
            let _ = write!(defs, "({key:?}, &{values:?}), ");
        }
        defs.push_str("] },\n");
    }
    let bits = 32 - (total - 1).leading_zeros();
    let _ = writeln!(out, "/// Number of block states in vanilla {VERSION}.");
    let _ = writeln!(out, "pub const STATE_COUNT: u32 = {total};");
    let _ = writeln!(
        out,
        "/// Bits per id in the global block-state palette: `ceil(log2(STATE_COUNT))`."
    );
    let _ = writeln!(out, "pub const STATE_BITS: u8 = {bits};\n");
    out.push_str(
        "/// Default state ids (and state ranges) of commonly used blocks.\npub mod ids {\n",
    );
    for (name, (first, default, count)) in &named {
        let _ = writeln!(
            out,
            "    /// Default state of `minecraft:{}`.",
            name.to_ascii_lowercase()
        );
        let _ = writeln!(out, "    pub const {name}: u32 = {default};");
        let _ = writeln!(
            out,
            "    /// First state id of `minecraft:{}`.",
            name.to_ascii_lowercase()
        );
        let _ = writeln!(out, "    pub const {name}_FIRST: u32 = {first};");
        let _ = writeln!(
            out,
            "    /// Number of states of `minecraft:{}`.",
            name.to_ascii_lowercase()
        );
        let _ = writeln!(out, "    pub const {name}_COUNT: u32 = {count};");
    }
    out.push_str("}\n\n");
    out.push_str("/// Every block in registry order.\npub static BLOCKS: &[BlockDef] = &[\n");
    out.push_str(&defs);
    out.push_str("];\n");
    out
}

/// Packs the bundled subtrees into `u32 count, (u32 len, path, u32 len, bytes)*`.
fn bundle_files(generated: &Path) -> Vec<u8> {
    let mut files = BTreeMap::new();
    for dir in BUNDLED_DIRS {
        let root = generated.join(dir);
        collect(&root, &root, dir, &mut files);
    }
    assert!(
        files
            .keys()
            .any(|path| path.ends_with("noise_settings/overworld.json")),
        "axion-data: generator output is missing worldgen data"
    );
    let mut out = Vec::new();
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for (path, bytes) in files {
        out.extend_from_slice(&(path.len() as u32).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    out
}

fn collect(root: &Path, dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, prefix, files);
        } else if path.extension().is_some_and(|ext| ext == "json") {
            let relative = path
                .strip_prefix(root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&path).expect("readable data file");
            files.insert(format!("{prefix}/{relative}"), bytes);
        }
    }
}
