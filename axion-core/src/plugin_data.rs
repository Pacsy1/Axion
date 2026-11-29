//! Host-side isolation for per-plugin data files.
//!
//! Plugin names come from untrusted descriptors, so they are reduced to one
//! safe path component before any directory is created. Every file access is
//! resolved under the server data root and rejects absolute paths, `..`,
//! backslashes and symlinked components. Writes use the same atomic, private
//! file helper as the rest of the server.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::config::{atomic_write, ServerConfig};

/// Directory below the data root that holds plugin state.
pub const PLUGINS_DIR: &str = "plugins";
/// Longest accepted plugin identifier.
pub const MAX_NAME_LEN: usize = 64;
/// Longest accepted plugin-relative file path.
pub const MAX_RELATIVE_LEN: usize = 256;
/// Largest file a plugin may write through this helper.
pub const MAX_FILE_BYTES: usize = 1024 * 1024;

/// Reduces a descriptor name to a single safe directory component.
pub fn validate_plugin_name(name: &str) -> Result<String, String> {
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || name.starts_with('.')
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || !name.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-' | '.')
        })
    {
        return Err(format!("invalid plugin data id `{name}`"));
    }
    Ok(name.to_owned())
}

/// Creates and returns the private data directory for one plugin.
pub fn prepare_plugin_data_dir(config: &ServerConfig, name: &str) -> Result<PathBuf, String> {
    let segment = validate_plugin_name(name)?;
    let relative = Path::new(PLUGINS_DIR).join(segment);
    let root = config.resolve_data_path(&relative)?;
    reject_symlinks(&root)?;
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!("plugin data path {} is a symlink", root.display()));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!(
                "plugin data path {} is not a directory",
                root.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&root).map_err(|error| {
                format!(
                    "could not create plugin data path {}: {error}",
                    root.display()
                )
            })?;
        }
        Err(error) => return Err(format!("could not inspect {}: {error}", root.display())),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not set mode on {}: {error}", root.display()))?;
    }
    Ok(root)
}

/// Resolves a plugin-relative file path inside one plugin's data directory.
pub fn resolve_plugin_file(root: &Path, relative: &str) -> Result<PathBuf, String> {
    if relative.is_empty()
        || relative.len() > MAX_RELATIVE_LEN
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.chars().any(char::is_control)
    {
        return Err(format!("unsafe plugin data path `{relative}`"));
    }
    let path = Path::new(relative);
    if !path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(format!("unsafe plugin data path `{relative}`"));
    }
    let resolved = root.join(path);
    if !resolved.starts_with(root) {
        return Err(format!("plugin data path `{relative}` escapes its root"));
    }
    reject_symlinks(&resolved)?;
    Ok(resolved)
}

/// Reads a bounded plugin-owned file.
pub fn read_plugin_file(root: &Path, relative: &str) -> Result<Vec<u8>, String> {
    let path = resolve_plugin_file(root, relative)?;
    let bytes = fs::read(&path)
        .map_err(|error| format!("could not read plugin file {}: {error}", path.display()))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "plugin file {} exceeds {MAX_FILE_BYTES} bytes",
            path.display()
        ));
    }
    Ok(bytes)
}

/// Atomically writes a bounded plugin-owned file, creating parent directories.
pub fn write_plugin_file(root: &Path, relative: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!("plugin file exceeds {MAX_FILE_BYTES} bytes"));
    }
    let path = resolve_plugin_file(root, relative)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "could not create plugin data parent {}: {error}",
                parent.display()
            )
        })?;
        reject_symlinks(parent)?;
    }
    atomic_write(&path, bytes)
        .map_err(|error| format!("could not write plugin file {}: {error}", path.display()))
}

fn reject_symlinks(path: &Path) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                return Err(format!("plugin data path {} contains `..`", path.display()));
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                prefix.push(component.as_os_str());
                if let Ok(metadata) = fs::symlink_metadata(&prefix) {
                    if metadata.file_type().is_symlink() {
                        return Err(format!(
                            "plugin data path {} traverses a symlink",
                            path.display()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn config(tag: &str) -> (ServerConfig, PathBuf) {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let nonce = SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let root = PathBuf::from(format!(
            "target/plugin-data-test-{tag}-{}-{nonce}",
            std::process::id()
        ));
        let mut config = ServerConfig::default();
        config.data_root = root.clone();
        (config, root)
    }

    #[test]
    fn plugin_names_are_reduced_to_one_component() {
        assert_eq!(
            validate_plugin_name("hello-plugin").unwrap(),
            "hello-plugin"
        );
        for name in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "Upper",
            "with space",
            "x..y",
            ".hidden",
        ] {
            assert!(
                validate_plugin_name(name).is_err(),
                "{name} should be rejected"
            );
        }
        assert!(validate_plugin_name(&"a".repeat(MAX_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn plugin_files_are_private_and_survive_atomic_replacement() {
        let (config, root) = config("write");
        let dir = prepare_plugin_data_dir(&config, "state-plugin").unwrap();
        write_plugin_file(&dir, "nested/state.txt", b"first").unwrap();
        assert_eq!(
            read_plugin_file(&dir, "nested/state.txt").unwrap(),
            b"first"
        );
        write_plugin_file(&dir, "nested/state.txt", b"second").unwrap();
        assert_eq!(
            read_plugin_file(&dir, "nested/state.txt").unwrap(),
            b"second"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            let file_mode = fs::metadata(dir.join("nested/state.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plugin_file_paths_reject_escapes_and_symlinks() {
        let (config, root) = config("escape");
        let dir = prepare_plugin_data_dir(&config, "guard-plugin").unwrap();
        for path in ["../secret", "/etc/passwd", "a/../b", "a\\b", ""] {
            assert!(
                resolve_plugin_file(&dir, path).is_err(),
                "{path} should be rejected"
            );
        }
        assert!(write_plugin_file(&dir, "x", &[0; MAX_FILE_BYTES + 1]).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = root.join("outside");
            fs::write(&outside, b"secret").unwrap();
            symlink(&outside, dir.join("link")).unwrap();
            assert!(read_plugin_file(&dir, "link").is_err());
            assert!(write_plugin_file(&dir, "link/nested", b"x").is_err());
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
