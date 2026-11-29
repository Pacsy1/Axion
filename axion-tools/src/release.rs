//! Release manifest and layout verification helpers.
//!
//! The helper treats a manifest as newline-separated paths relative to the
//! workspace (or packaged release) root. It checks required source, license,
//! data and plugin-example paths and rejects interpreted-language artifacts.

use std::fs;
use std::path::{Path, PathBuf};

use crate::sha256::{digest_file, hex};

/// Files that must be present in a release tree.
pub const REQUIRED_FILES: &[&str] = &[
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "NOTICE",
    "README.md",
    "data/26.3/loginPacket.json",
    "data/26.3/protocol.json",
    "examples/event-plugin/Cargo.toml",
    "examples/event-plugin/src/lib.rs",
    "examples/hello-plugin/Cargo.toml",
    "examples/hello-plugin/src/lib.rs",
    "target/release/libaxion_example_event_plugin.so",
    "target/release/libaxion_example_hello_plugin.so",
];

/// Directories that must be present in a release tree.
pub const REQUIRED_DIRS: &[&str] = &["data/26.3"];

/// Server binary expected after `cargo build --release --workspace`.
pub const RELEASE_BINARY: &str = "target/release/axion";

/// Builds the default manifest from required paths and existing build outputs.
pub fn default_manifest(root: &Path) -> Vec<String> {
    let mut entries: Vec<String> = REQUIRED_FILES
        .iter()
        .chain(REQUIRED_DIRS.iter())
        .map(|path| normalize_path(path))
        .collect();
    if root.join(RELEASE_BINARY).is_file() {
        entries.push(normalize_path(RELEASE_BINARY));
    }
    entries.sort();
    entries.dedup();
    entries
}

/// Selects files for a default `SHA256SUMS` output.
pub fn default_checksum_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = REQUIRED_FILES
        .iter()
        .map(|path| root.join(path))
        .filter(|path| path.is_file())
        .collect();
    let binary = root.join(RELEASE_BINARY);
    if binary.is_file() {
        files.push(binary);
    }
    files.sort();
    files
}

/// Reads a manifest, ignoring blank lines and `#` comments.
pub fn read_manifest(path: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let entries = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(normalize_path)
        .collect();
    Ok(entries)
}

/// Normalises a manifest path to forward slashes without a `./` prefix.
pub fn normalize_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_owned()
}

/// Whether a manifest entry names Python source or a `__pycache__` directory.
pub fn is_forbidden_path(entry: &str) -> bool {
    let path = normalize_path(entry);
    path.split('/').any(|part| part == "__pycache__")
        || path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.ends_with(".py"))
}

/// Returns all forbidden manifest entries, preserving manifest order.
pub fn forbidden_entries(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| is_forbidden_path(entry))
        .cloned()
        .collect()
}

/// Verifies required paths and manifest contents under `root`.
///
/// Returns a list of human-readable problems; an empty list means success.
pub fn verify_layout(root: &Path, manifest: &[String]) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();

    for path in REQUIRED_FILES {
        let full = root.join(path);
        if !full.is_file() {
            problems.push(format!("missing required file: {path}"));
        }
        if !manifest.iter().any(|entry| manifest_has(entry, path)) {
            problems.push(format!("manifest does not list required file: {path}"));
        }
    }
    for path in REQUIRED_DIRS {
        let full = root.join(path);
        if !full.is_dir() {
            problems.push(format!("missing required directory: {path}"));
        }
        if !manifest
            .iter()
            .any(|entry| entry == path || entry.starts_with(&format!("{path}/")))
        {
            problems.push(format!("manifest does not list required directory: {path}"));
        }
    }

    for entry in forbidden_entries(manifest) {
        problems.push(format!("forbidden path in release manifest: {entry}"));
    }
    Ok(problems)
}

/// Renders `SHA256SUMS` lines for the supplied files.
pub fn checksum_lines(root: &Path, files: &[PathBuf]) -> Result<String, String> {
    let mut lines = Vec::new();
    for path in files {
        let digest = digest_file(path)?;
        let name = relative_name(root, path);
        lines.push(format!("{}  {name}", hex(&digest)));
    }
    lines.sort_unstable();
    lines.dedup();
    if lines.is_empty() {
        return Err("no files were supplied for checksumming".to_owned());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn manifest_has(entry: &str, required: &str) -> bool {
    if entry == required {
        return true;
    }
    // Packaged layouts may move binaries into `plugins/` or `bin/`; matching
    // the file name keeps the check useful without hard-coding one layout.
    let name = Path::new(required)
        .file_name()
        .and_then(|part| part.to_str());
    name.is_some_and(|name| entry.rsplit('/').next() == Some(name))
}

fn relative_name(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let text = relative.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("axion-release-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).unwrap();
        }
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn populate_release_tree(root: &Path) {
        for file in REQUIRED_FILES {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"fixture").unwrap();
        }
        fs::create_dir_all(root.join("data/26.3")).unwrap();
    }

    #[test]
    fn detects_forbidden_python_paths() {
        let entries: Vec<String> = ["src/main.rs", "tools/gen.py", "plugins/__pycache__/mod.rs"]
            .iter()
            .map(|entry| normalize_path(entry))
            .collect();
        let forbidden = forbidden_entries(&entries);
        assert_eq!(
            forbidden,
            vec!["tools/gen.py", "plugins/__pycache__/mod.rs"]
        );
        assert!(!is_forbidden_path("README.md"));
    }

    #[test]
    fn verifies_a_complete_tree_and_reports_missing_entries() {
        let root = temp_root("layout");
        populate_release_tree(&root);
        let mut manifest = default_manifest(&root);
        assert!(verify_layout(&root, &manifest).unwrap().is_empty());

        manifest.push(normalize_path("tools/legacy.py"));
        let problems = verify_layout(&root, &manifest).unwrap();
        assert!(problems
            .iter()
            .any(|problem| problem.contains("forbidden path in release manifest")));

        fs::remove_file(root.join("NOTICE")).unwrap();
        let problems = verify_layout(&root, &manifest).unwrap();
        assert!(problems
            .iter()
            .any(|problem| problem.contains("missing required file: NOTICE")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn checksum_lines_use_sha256sums_format() {
        let root = temp_root("checksum");
        let file = root.join("sample.txt");
        fs::write(&file, b"abc").unwrap();
        let sums = checksum_lines(&root, &[file]).unwrap();
        assert_eq!(
            sums,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  sample.txt\n"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
