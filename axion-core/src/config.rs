//! Minimal hand-written configuration parser (no TOML dependency).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

/// Runtime configuration for an Axion server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address the listener binds to.
    pub bind: IpAddr,
    /// Listening port.
    pub port: u16,
    /// Server list message.
    pub motd: String,
    /// Maximum number of players shown in the server list.
    pub max_players: usize,
    /// View distance sent in the join-game packet.
    pub view_distance: i32,
    /// Simulation distance sent in the join-game packet.
    pub simulation_distance: i32,
    /// Directory scanned for dynamic plugins.
    pub plugins_dir: PathBuf,
    /// Whether Mojang session verification is enabled.
    pub online_mode: bool,
    /// Whether the login session is encrypted with AES-128-CFB8.
    ///
    /// Online mode always enables encryption, even when this is `false`.
    pub encryption: bool,
    /// Packet compression threshold in bytes; negative disables compression.
    pub compression_threshold: i32,
    /// Number of chunk columns sent around the spawn on join (radius).
    pub spawn_chunk_radius: i32,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 25565,
            motd: "Axion 26.3 — fast, lightweight, extensible".to_owned(),
            max_players: 20,
            view_distance: 8,
            simulation_distance: 8,
            plugins_dir: PathBuf::from("plugins"),
            online_mode: false,
            encryption: false,
            compression_threshold: 256,
            spawn_chunk_radius: 2,
        }
    }
}

impl ServerConfig {
    /// Socket address to bind.
    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    /// Parses a `key = value` file. Unknown keys are ignored with a warning.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut config = Self::default();
        let mut warnings = Vec::new();
        for (index, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                warnings.push(format!("server.toml:{}: expected key = value", index + 1));
                continue;
            };
            let key = key.trim();
            let value = value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned();
            match key {
                "bind" | "address" => match value.parse() {
                    Ok(bind) => config.bind = bind,
                    Err(_) => {
                        warnings.push(format!("server.toml:{}: invalid bind address", index + 1))
                    }
                },
                "port" => match value.parse() {
                    Ok(port) => config.port = port,
                    Err(_) => warnings.push(format!("server.toml:{}: invalid port", index + 1)),
                },
                "motd" => config.motd = value,
                "max-players" => match value.parse() {
                    Ok(max) => config.max_players = max,
                    Err(_) => {
                        warnings.push(format!("server.toml:{}: invalid max-players", index + 1))
                    }
                },
                "view-distance" => match value.parse() {
                    Ok(distance) => config.view_distance = distance,
                    Err(_) => {
                        warnings.push(format!("server.toml:{}: invalid view-distance", index + 1))
                    }
                },
                "simulation-distance" => match value.parse() {
                    Ok(distance) => config.simulation_distance = distance,
                    Err(_) => warnings.push(format!(
                        "server.toml:{}: invalid simulation-distance",
                        index + 1
                    )),
                },
                "plugins-dir" => config.plugins_dir = PathBuf::from(value),
                "online-mode" => match value.parse() {
                    Ok(online) => config.online_mode = online,
                    Err(_) => {
                        warnings.push(format!("server.toml:{}: invalid online-mode", index + 1))
                    }
                },
                "encryption" => match value.parse() {
                    Ok(enabled) => config.encryption = enabled,
                    Err(_) => {
                        warnings.push(format!("server.toml:{}: invalid encryption", index + 1))
                    }
                },
                "compression-threshold" => match value.parse() {
                    Ok(threshold) => config.compression_threshold = threshold,
                    Err(_) => warnings.push(format!(
                        "server.toml:{}: invalid compression-threshold",
                        index + 1
                    )),
                },
                "spawn-chunk-radius" => match value.parse::<i32>() {
                    Ok(radius) => config.spawn_chunk_radius = radius.clamp(0, 8),
                    Err(_) => warnings.push(format!(
                        "server.toml:{}: invalid spawn-chunk-radius",
                        index + 1
                    )),
                },
                other => warnings.push(format!("server.toml:{}: unknown key `{other}`", index + 1)),
            }
        }
        (config, warnings)
    }

    /// Loads a configuration file, returning defaults and a warning if it does not exist.
    pub fn load(path: &Path) -> (Self, Vec<String>) {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                Self::default(),
                vec![format!("{} not found, using defaults", path.display())],
            ),
            Err(error) => (
                Self::default(),
                vec![format!("could not read {}: {error}", path.display())],
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_overrides() {
        let (config, warnings) = ServerConfig::parse(
            "# Axion\nport = 25570\nmotd = \"Hello, world\"\nmax-players = 4\n",
        );
        assert!(warnings.is_empty());
        assert_eq!(config.port, 25570);
        assert_eq!(config.motd, "Hello, world");
        assert_eq!(config.max_players, 4);
        assert_eq!(config.bind, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }

    #[test]
    fn reports_unknown_keys() {
        let (_, warnings) = ServerConfig::parse("nonsense = 1\n");
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn parses_security_options() {
        assert_eq!(ServerConfig::default().compression_threshold, 256);
        let (config, warnings) = ServerConfig::parse(
            "online-mode = true\nencryption = false\ncompression-threshold = -1\n",
        );
        assert!(warnings.is_empty());
        assert!(config.online_mode);
        assert!(!config.encryption);
        assert_eq!(config.compression_threshold, -1);
    }
}
