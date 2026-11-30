//! Minimal hand-written configuration parser and atomic file writer (no TOML dependency).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::auth::parse_player_uuid;
use crate::observability::{
    ColorMode, LogDestination, LogFormat, LogLevel, DEFAULT_LOG_KEEP, DEFAULT_LOG_MAX_BYTES,
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const MAX_COMPRESSION_THRESHOLD: i32 = 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes bytes to `path` atomically with mode `0600` on Unix.
///
/// The temp file is created in the same directory, flushed with `sync_all`,
/// renamed over the destination, and the parent directory is flushed so the
/// rename survives a crash. On any error the temp file is removed.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "config".into());
    temp_name.push(format!(".tmp-{}-{nonce}", std::process::id()));
    let temp_path = parent.join(temp_name);

    let write_result = (|| -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// Runtime configuration for an Axion server.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    /// Configuration schema version; version-less files are treated as `1`.
    pub config_version: u32,
    /// Root for all mutable server data; relative paths stay inside this directory.
    pub data_root: PathBuf,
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
    /// World seed text; integers are used directly, other text is hashed like
    /// vanilla (`String.hashCode`), and an empty value means seed `0`.
    pub level_seed: String,
    /// Ticks between automatic player-data saves; zero disables periodic saves.
    pub autosave_ticks: u64,
    /// Tick heartbeat staleness that triggers the watchdog, in milliseconds.
    ///
    /// Zero disables the watchdog; otherwise the value must be at least 100.
    pub tick_watchdog_ms: u64,
    /// Whether connected player data is saved during graceful shutdown.
    pub save_on_stop: bool,
    /// Number of backup manifests/snapshots to retain.
    pub backup_keep: usize,
    /// Minimum log level emitted by the shared sink.
    pub log_level: LogLevel,
    /// Wire format used by the shared log sink.
    pub log_format: LogFormat,
    /// Number of recent log records retained for crash reports.
    pub log_history: usize,
    /// Where log lines are written.
    pub log_destination: LogDestination,
    /// Log file used when `log-destination = file`.
    pub log_file: PathBuf,
    /// Rotate the log file after this many bytes.
    pub log_max_bytes: u64,
    /// Number of rotated log files to retain.
    pub log_keep: usize,
    /// ANSI color policy for terminal output.
    pub color: ColorMode,
    /// Prefix used for Prometheus-style metric names.
    pub metrics_prefix: String,
    /// Loopback port for the metrics/health HTTP endpoint; `0` disables it.
    pub metrics_port: u16,
    /// Optional bearer token required by the metrics endpoint.
    pub metrics_token: String,
    /// Sliding window for login attempts, in seconds.
    pub login_window_seconds: u64,
    /// Maximum login attempts per IP inside the sliding window.
    pub login_max_attempts: usize,
    /// Failed authentications that trigger a login backoff.
    pub login_max_failures: usize,
    /// Failed-login backoff, in seconds; zero disables timed blocking.
    pub login_backoff_seconds: u64,
    /// Maximum number of IPs retained by the login throttle.
    pub security_max_tracked_ips: usize,
    /// Maximum simultaneous connections from one IP.
    pub max_connections_per_ip: usize,
    /// Sliding window for raw TCP connection admissions, in seconds.
    pub connection_rate_window_seconds: u64,
    /// Maximum TCP connections admitted from one IP inside the window.
    pub connection_rate_per_ip: usize,
    /// Comma-separated allowed player UUIDs; empty allows every UUID.
    pub allowlist_uuids: String,
    /// Comma-separated allowed usernames; empty allows every name.
    pub allowlist_usernames: String,
    /// Comma-separated denied player UUIDs.
    pub denylist_uuids: String,
    /// Comma-separated denied usernames.
    pub denylist_usernames: String,
    /// Whether privileged actions are appended to `logs/audit.jsonl`.
    pub audit_log: bool,
    /// Whether to log decoded packet ids and bounded body hex in both directions.
    pub debug_mode: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            config_version: 1,
            data_root: PathBuf::from("."),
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
            level_seed: String::new(),
            autosave_ticks: 6000,
            tick_watchdog_ms: 1000,
            save_on_stop: true,
            backup_keep: 3,
            log_level: LogLevel::Info,
            log_format: LogFormat::Text,
            log_history: 100,
            log_destination: LogDestination::Stdout,
            log_file: PathBuf::from("logs/axion.log"),
            log_max_bytes: DEFAULT_LOG_MAX_BYTES,
            log_keep: DEFAULT_LOG_KEEP,
            color: ColorMode::Auto,
            metrics_prefix: "axion".to_owned(),
            metrics_port: 0,
            metrics_token: String::new(),
            login_window_seconds: 60,
            login_max_attempts: 5,
            login_max_failures: 3,
            login_backoff_seconds: 30,
            security_max_tracked_ips: 4096,
            max_connections_per_ip: 8,
            connection_rate_window_seconds: 1,
            connection_rate_per_ip: 32,
            allowlist_uuids: String::new(),
            allowlist_usernames: String::new(),
            denylist_uuids: String::new(),
            denylist_usernames: String::new(),
            audit_log: true,
            debug_mode: false,
        }
    }
}

impl ServerConfig {
    /// Socket address to bind.
    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }

    /// Resolves a configured relative path under the data root.
    ///
    /// Absolute paths and `..` components are rejected so configuration cannot
    /// escape the data directory.
    pub fn resolve_data_path(&self, path: &Path) -> Result<PathBuf, String> {
        if path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(format!(
                "path {} must be relative and stay inside the data root",
                path.display()
            ));
        }
        Ok(self.data_root.join(path))
    }

    /// Resolves the configured plugin directory under the data root.
    pub fn plugins_path(&self) -> Result<PathBuf, String> {
        self.resolve_data_path(&self.plugins_dir)
    }

    /// Parses a `key = value` file. Unknown keys and invalid values are warnings.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let (config, mut warnings, errors) = Self::parse_inner(text);
        warnings.extend(errors.into_iter().map(|error| format!("error: {error}")));
        (config, warnings)
    }

    /// Parses and validates a file, failing on any invalid value or unknown schema version.
    pub fn parse_strict(text: &str) -> Result<(Self, Vec<String>), Vec<String>> {
        let (config, warnings, mut errors) = Self::parse_inner(text);
        errors.extend(config.validate());
        if errors.is_empty() {
            Ok((config, warnings))
        } else {
            Err(errors)
        }
    }

    /// Returns validation errors for out-of-range values or unsafe paths.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.config_version > 1 {
            errors.push(format!(
                "unsupported config-version {}; expected 1",
                self.config_version
            ));
        }
        if self.port == 0 {
            errors.push("port must be 1..=65535".to_owned());
        }
        if !(1..=32).contains(&self.view_distance) {
            errors.push(format!(
                "view-distance {} is outside 1..=32",
                self.view_distance
            ));
        }
        if !(1..=32).contains(&self.simulation_distance) {
            errors.push(format!(
                "simulation-distance {} is outside 1..=32",
                self.simulation_distance
            ));
        }
        if !(1..=1000).contains(&self.max_players) {
            errors.push(format!(
                "max-players {} is outside 1..=1000",
                self.max_players
            ));
        }
        if self.compression_threshold < -1 || self.compression_threshold > MAX_COMPRESSION_THRESHOLD
        {
            errors.push(format!(
                "compression-threshold {} is outside -1..={}",
                self.compression_threshold, MAX_COMPRESSION_THRESHOLD
            ));
        }
        if !(0..=8).contains(&self.spawn_chunk_radius) {
            errors.push(format!(
                "spawn-chunk-radius {} is outside 0..=8",
                self.spawn_chunk_radius
            ));
        }
        if self.autosave_ticks != 0 && !(20..=1_000_000).contains(&self.autosave_ticks) {
            errors.push(format!(
                "autosave-ticks {} must be 0 or within 20..=1000000",
                self.autosave_ticks
            ));
        }
        if self.tick_watchdog_ms != 0 && !(100..=600_000).contains(&self.tick_watchdog_ms) {
            errors.push(format!(
                "tick-watchdog-ms {} must be 0 or within 100..=600000",
                self.tick_watchdog_ms
            ));
        }
        if self.backup_keep > 100 {
            errors.push(format!(
                "backup-keep {} is outside 0..=100",
                self.backup_keep
            ));
        }
        if self.log_history > 10_000 {
            errors.push(format!(
                "log-history {} is outside 0..=10000",
                self.log_history
            ));
        }
        if self.log_file.as_os_str().is_empty()
            || self.log_file.is_absolute()
            || self
                .log_file
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || self.log_file.to_string_lossy().len() > 512
        {
            errors.push("log-file must be a relative path inside the data root".to_owned());
        }
        if !(1..=1024 * 1024 * 1024).contains(&self.log_max_bytes) {
            errors.push(format!(
                "log-max-bytes {} is outside 1..=1073741824",
                self.log_max_bytes
            ));
        }
        if !(1..=32).contains(&self.log_keep) {
            errors.push(format!("log-keep {} is outside 1..=32", self.log_keep));
        }
        if self.metrics_prefix.is_empty()
            || self.metrics_prefix.len() > 64
            || self.metrics_prefix.chars().any(char::is_control)
        {
            errors.push("metrics-prefix must be 1..=64 printable characters".to_owned());
        }
        if self.metrics_token.len() > 256
            || !self.metrics_token.is_ascii()
            || self.metrics_token.chars().any(char::is_control)
        {
            errors.push("metrics-token must be at most 256 printable ASCII characters".to_owned());
        }
        if !(1..=86_400).contains(&self.login_window_seconds) {
            errors.push(format!(
                "login-window-seconds {} is outside 1..=86400",
                self.login_window_seconds
            ));
        }
        if !(1..=1_000).contains(&self.login_max_attempts) {
            errors.push(format!(
                "login-max-attempts {} is outside 1..=1000",
                self.login_max_attempts
            ));
        }
        if !(1..=1_000).contains(&self.login_max_failures) {
            errors.push(format!(
                "login-max-failures {} is outside 1..=1000",
                self.login_max_failures
            ));
        }
        if self.login_backoff_seconds > 86_400 {
            errors.push(format!(
                "login-backoff-seconds {} is outside 0..=86400",
                self.login_backoff_seconds
            ));
        }
        if !(1..=1_000_000).contains(&self.security_max_tracked_ips) {
            errors.push(format!(
                "security-max-tracked-ips {} is outside 1..=1000000",
                self.security_max_tracked_ips
            ));
        }
        if !(1..=1_000).contains(&self.max_connections_per_ip) {
            errors.push(format!(
                "max-connections-per-ip {} is outside 1..=1000",
                self.max_connections_per_ip
            ));
        }
        if !(1..=3_600).contains(&self.connection_rate_window_seconds) {
            errors.push(format!(
                "connection-rate-window-seconds {} is outside 1..=3600",
                self.connection_rate_window_seconds
            ));
        }
        if !(1..=1_000).contains(&self.connection_rate_per_ip) {
            errors.push(format!(
                "connection-rate-per-ip {} is outside 1..=1000",
                self.connection_rate_per_ip
            ));
        }
        validate_identity_list(&mut errors, "allowlist-uuids", &self.allowlist_uuids, true);
        validate_identity_list(
            &mut errors,
            "allowlist-usernames",
            &self.allowlist_usernames,
            false,
        );
        validate_identity_list(&mut errors, "denylist-uuids", &self.denylist_uuids, true);
        validate_identity_list(
            &mut errors,
            "denylist-usernames",
            &self.denylist_usernames,
            false,
        );
        if self.data_root.is_absolute()
            || self
                .data_root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            errors.push("data-root must be relative and must not contain `..`".to_owned());
        }
        if self.plugins_dir.is_absolute()
            || self
                .plugins_dir
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            errors.push("plugins-dir must be relative and stay inside the data root".to_owned());
        }
        errors
    }

    fn parse_inner(text: &str) -> (Self, Vec<String>, Vec<String>) {
        let mut config = Self::default();
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        for (index, raw_line) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                errors.push(format!("server.toml:{line_number}: expected key = value"));
                continue;
            };
            let key = key.trim();
            let value = value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_owned();
            match key {
                "data-root" => config.data_root = PathBuf::from(value),
                "config-version" => match value.parse::<u32>() {
                    Ok(0) => warnings.push(format!(
                        "server.toml:{line_number}: migrating version-less config to version 1"
                    )),
                    Ok(version) => config.config_version = version,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid config-version"))
                    }
                },
                "bind" | "address" => match value.parse() {
                    Ok(bind) => config.bind = bind,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid bind address"))
                    }
                },
                "port" => match value.parse() {
                    Ok(port) => config.port = port,
                    Err(_) => errors.push(format!("server.toml:{line_number}: invalid port")),
                },
                "motd" => config.motd = value,
                "level-seed" => config.level_seed = value,
                "max-players" => match value.parse() {
                    Ok(max) => config.max_players = max,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid max-players"))
                    }
                },
                "view-distance" => match value.parse() {
                    Ok(distance) => config.view_distance = distance,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid view-distance"))
                    }
                },
                "simulation-distance" => match value.parse() {
                    Ok(distance) => config.simulation_distance = distance,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid simulation-distance"
                    )),
                },
                "plugins-dir" => config.plugins_dir = PathBuf::from(value),
                "online-mode" => match value.parse() {
                    Ok(online) => config.online_mode = online,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid online-mode"))
                    }
                },
                "encryption" => match value.parse() {
                    Ok(enabled) => config.encryption = enabled,
                    Err(_) => errors.push(format!("server.toml:{line_number}: invalid encryption")),
                },
                "compression-threshold" => match value.parse() {
                    Ok(threshold) => config.compression_threshold = threshold,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid compression-threshold"
                    )),
                },
                "spawn-chunk-radius" => match value.parse::<i32>() {
                    Ok(radius) => config.spawn_chunk_radius = radius,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid spawn-chunk-radius"
                    )),
                },
                "autosave-ticks" => match value.parse::<u64>() {
                    Ok(ticks) => config.autosave_ticks = ticks,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid autosave-ticks"))
                    }
                },
                "tick-watchdog-ms" => match value.parse::<u64>() {
                    Ok(ms) => config.tick_watchdog_ms = ms,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid tick-watchdog-ms"
                    )),
                },
                "save-on-stop" => match value.parse() {
                    Ok(enabled) => config.save_on_stop = enabled,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid save-on-stop"))
                    }
                },
                "backup-keep" => match value.parse::<usize>() {
                    Ok(keep) => config.backup_keep = keep,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid backup-keep"))
                    }
                },
                "log-level" => match LogLevel::parse(&value) {
                    Some(level) => config.log_level = level,
                    None => errors.push(format!("server.toml:{line_number}: invalid log-level")),
                },
                "log-format" => match LogFormat::parse(&value) {
                    Some(format) => config.log_format = format,
                    None => errors.push(format!("server.toml:{line_number}: invalid log-format")),
                },
                "log-history" => match value.parse::<usize>() {
                    Ok(history) => config.log_history = history,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid log-history"))
                    }
                },
                "log-destination" => match LogDestination::parse(&value) {
                    Some(destination) => config.log_destination = destination,
                    None => errors.push(format!(
                        "server.toml:{line_number}: invalid log-destination"
                    )),
                },
                "log-file" => config.log_file = PathBuf::from(value),
                "log-max-bytes" => match value.parse::<u64>() {
                    Ok(max_bytes) => config.log_max_bytes = max_bytes,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid log-max-bytes"))
                    }
                },
                "log-keep" => match value.parse::<usize>() {
                    Ok(keep) => config.log_keep = keep,
                    Err(_) => errors.push(format!("server.toml:{line_number}: invalid log-keep")),
                },
                "color" => match ColorMode::parse(&value) {
                    Some(mode) => config.color = mode,
                    None => errors.push(format!("server.toml:{line_number}: invalid color")),
                },
                "metrics-prefix" => config.metrics_prefix = value,
                "metrics-port" => match value.parse::<u16>() {
                    Ok(port) => config.metrics_port = port,
                    Err(_) => {
                        errors.push(format!("server.toml:{line_number}: invalid metrics-port"))
                    }
                },
                "metrics-token" => {
                    if value.len() > 256 || !value.is_ascii() || value.chars().any(char::is_control)
                    {
                        errors.push(format!(
                            "server.toml:{line_number}: metrics-token must be 0..=256 printable ASCII characters"
                        ));
                    } else {
                        config.metrics_token = value;
                    }
                }
                "login-window-seconds" => match value.parse::<u64>() {
                    Ok(seconds) => config.login_window_seconds = seconds,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid login-window-seconds"
                    )),
                },
                "login-max-attempts" => match value.parse::<usize>() {
                    Ok(attempts) => config.login_max_attempts = attempts,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid login-max-attempts"
                    )),
                },
                "login-max-failures" => match value.parse::<usize>() {
                    Ok(failures) => config.login_max_failures = failures,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid login-max-failures"
                    )),
                },
                "login-backoff-seconds" => match value.parse::<u64>() {
                    Ok(seconds) => config.login_backoff_seconds = seconds,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid login-backoff-seconds"
                    )),
                },
                "security-max-tracked-ips" => match value.parse::<usize>() {
                    Ok(limit) => config.security_max_tracked_ips = limit,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid security-max-tracked-ips"
                    )),
                },
                "max-connections-per-ip" => match value.parse::<usize>() {
                    Ok(limit) => config.max_connections_per_ip = limit,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid max-connections-per-ip"
                    )),
                },
                "connection-rate-window-seconds" => match value.parse::<u64>() {
                    Ok(seconds) => config.connection_rate_window_seconds = seconds,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid connection-rate-window-seconds"
                    )),
                },
                "connection-rate-per-ip" => match value.parse::<usize>() {
                    Ok(limit) => config.connection_rate_per_ip = limit,
                    Err(_) => errors.push(format!(
                        "server.toml:{line_number}: invalid connection-rate-per-ip"
                    )),
                },
                "allowlist-uuids" => config.allowlist_uuids = value,
                "allowlist-usernames" => config.allowlist_usernames = value,
                "denylist-uuids" => config.denylist_uuids = value,
                "denylist-usernames" => config.denylist_usernames = value,
                "audit-log" => match value.parse() {
                    Ok(enabled) => config.audit_log = enabled,
                    Err(_) => errors.push(format!("server.toml:{line_number}: invalid audit-log")),
                },
                "debug-mode" => match value.parse() {
                    Ok(enabled) => config.debug_mode = enabled,
                    Err(_) => errors.push(format!("server.toml:{line_number}: invalid debug-mode")),
                },
                other => warnings.push(format!("server.toml:{line_number}: unknown key `{other}`")),
            }
        }
        (config, warnings, errors)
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

    /// Loads and strictly validates a configuration file.
    ///
    /// Version-less files, and files that still declare `config-version = 0`,
    /// are parsed as schema version 1 and then atomically rewritten once so
    /// the migration is not repeated on the next start.
    pub fn load_strict(path: &Path) -> Result<(Self, Vec<String>), Vec<String>> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let (config, mut warnings) = Self::parse_strict(&text)?;
                if let Some(migrated) = migrated_config_text(&text) {
                    match atomic_write(path, migrated.as_bytes()) {
                        Ok(()) => warnings.push(format!(
                            "atomically rewrote {} with config-version = 1",
                            path.display()
                        )),
                        Err(error) => warnings.push(format!(
                            "could not rewrite {} with config-version = 1: {error}",
                            path.display()
                        )),
                    }
                }
                Ok((config, warnings))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
                Self::default(),
                vec![format!("{} not found, using defaults", path.display())],
            )),
            Err(error) => Err(vec![format!("could not read {}: {error}", path.display())]),
        }
    }
}

/// Returns normalized text when a valid config still needs a schema rewrite.
fn migrated_config_text(text: &str) -> Option<String> {
    let mut saw_version = false;
    let mut has_zero = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "config-version" {
            saw_version = true;
            let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
            if value.parse::<u32>() == Ok(0) {
                has_zero = true;
            }
        }
    }
    if !saw_version {
        return Some(format!("config-version = 1\n{text}"));
    }
    if !has_zero {
        return None;
    }
    let mut migrated = String::with_capacity(text.len());
    for raw_line in text.split_inclusive('\n') {
        let without_newline = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = without_newline.trim();
        let is_active = !line.is_empty() && !line.starts_with('#') && !line.starts_with(';');
        let is_zero = is_active
            && line
                .split_once('=')
                .filter(|(key, _)| key.trim() == "config-version")
                .is_some_and(|(_, value)| {
                    value
                        .trim()
                        .trim_matches(|ch| ch == '"' || ch == '\'')
                        .parse::<u32>()
                        == Ok(0)
                });
        if is_zero {
            let indent_len = without_newline.len() - without_newline.trim_start().len();
            migrated.push_str(&" ".repeat(indent_len));
            migrated.push_str("config-version = 1");
        } else {
            migrated.push_str(without_newline);
        }
        if raw_line.ends_with('\n') {
            migrated.push('\n');
        }
    }
    Some(migrated)
}

fn validate_identity_list(errors: &mut Vec<String>, key: &str, value: &str, uuids: bool) {
    if value.len() > 4096 {
        errors.push(format!("{key} is longer than 4096 characters"));
        return;
    }
    for entry in value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        if uuids {
            if parse_player_uuid(entry).is_none() {
                errors.push(format!("{key} contains an invalid UUID: `{entry}`"));
            }
        } else if entry.chars().count() > 16 || entry.chars().any(char::is_control) {
            errors.push(format!("{key} contains an invalid username: `{entry}`"));
        }
    }
}

/// The four configuration values that may change without a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadableConfig {
    /// Server list message shown on the next status ping.
    pub motd: String,
    /// Minimum log level emitted by the shared sink.
    pub log_level: LogLevel,
    /// Wire format used by the shared log sink.
    pub log_format: LogFormat,
    /// Number of backup snapshots to retain.
    pub backup_keep: usize,
}

/// Result of a successful safe configuration reload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadReport {
    /// Values applied to the running server.
    pub applied: ReloadableConfig,
    /// Configuration keys that changed but require a restart.
    pub restart_required: Vec<&'static str>,
    /// Warnings emitted by strict parsing.
    pub warnings: Vec<String>,
}

impl ReloadReport {
    /// Renders a compact one-line summary for logs and console output.
    pub fn summary(&self) -> String {
        if self.restart_required.is_empty() {
            "configuration reloaded".to_owned()
        } else {
            format!(
                "configuration reloaded; restart required for {}",
                self.restart_required.join(", ")
            )
        }
    }
}

impl ServerConfig {
    /// Extracts the runtime-mutable subset of this configuration.
    pub fn reloadable(&self) -> ReloadableConfig {
        ReloadableConfig {
            motd: self.motd.clone(),
            log_level: self.log_level,
            log_format: self.log_format,
            backup_keep: self.backup_keep,
        }
    }
}

/// Validates a replacement config and plans a safe reload.
///
/// The returned [`ServerConfig`] is the parsed candidate, not the active
/// runtime state. Unsafe changes are only reported in
/// [`ReloadReport::restart_required`]; callers must not replace their baseline
/// configuration with the candidate.
pub fn plan_reload(
    current: &ServerConfig,
    text: &str,
) -> Result<(ServerConfig, ReloadReport), String> {
    let (candidate, warnings) =
        ServerConfig::parse_strict(text).map_err(|errors| errors.join("; ").replace('\n', " "))?;
    let report = ReloadReport {
        applied: candidate.reloadable(),
        restart_required: restart_required_changes(current, &candidate),
        warnings,
    };
    Ok((candidate, report))
}

fn restart_required_changes(current: &ServerConfig, next: &ServerConfig) -> Vec<&'static str> {
    let mut changed = Vec::new();
    for (key, differs) in [
        (
            "config-version",
            current.config_version != next.config_version,
        ),
        ("data-root", current.data_root != next.data_root),
        ("bind", current.bind != next.bind),
        ("port", current.port != next.port),
        ("level-seed", current.level_seed != next.level_seed),
        ("max-players", current.max_players != next.max_players),
        ("view-distance", current.view_distance != next.view_distance),
        (
            "simulation-distance",
            current.simulation_distance != next.simulation_distance,
        ),
        ("plugins-dir", current.plugins_dir != next.plugins_dir),
        ("online-mode", current.online_mode != next.online_mode),
        ("encryption", current.encryption != next.encryption),
        (
            "compression-threshold",
            current.compression_threshold != next.compression_threshold,
        ),
        (
            "spawn-chunk-radius",
            current.spawn_chunk_radius != next.spawn_chunk_radius,
        ),
        (
            "autosave-ticks",
            current.autosave_ticks != next.autosave_ticks,
        ),
        (
            "tick-watchdog-ms",
            current.tick_watchdog_ms != next.tick_watchdog_ms,
        ),
        ("save-on-stop", current.save_on_stop != next.save_on_stop),
        ("log-history", current.log_history != next.log_history),
        (
            "log-destination",
            current.log_destination != next.log_destination,
        ),
        ("log-file", current.log_file != next.log_file),
        ("log-max-bytes", current.log_max_bytes != next.log_max_bytes),
        ("log-keep", current.log_keep != next.log_keep),
        ("color", current.color != next.color),
        (
            "metrics-prefix",
            current.metrics_prefix != next.metrics_prefix,
        ),
        ("metrics-port", current.metrics_port != next.metrics_port),
        ("metrics-token", current.metrics_token != next.metrics_token),
        (
            "login-window-seconds",
            current.login_window_seconds != next.login_window_seconds,
        ),
        (
            "login-max-attempts",
            current.login_max_attempts != next.login_max_attempts,
        ),
        (
            "login-max-failures",
            current.login_max_failures != next.login_max_failures,
        ),
        (
            "login-backoff-seconds",
            current.login_backoff_seconds != next.login_backoff_seconds,
        ),
        (
            "security-max-tracked-ips",
            current.security_max_tracked_ips != next.security_max_tracked_ips,
        ),
        (
            "max-connections-per-ip",
            current.max_connections_per_ip != next.max_connections_per_ip,
        ),
        (
            "connection-rate-window-seconds",
            current.connection_rate_window_seconds != next.connection_rate_window_seconds,
        ),
        (
            "connection-rate-per-ip",
            current.connection_rate_per_ip != next.connection_rate_per_ip,
        ),
        (
            "allowlist-uuids",
            current.allowlist_uuids != next.allowlist_uuids,
        ),
        (
            "allowlist-usernames",
            current.allowlist_usernames != next.allowlist_usernames,
        ),
        (
            "denylist-uuids",
            current.denylist_uuids != next.denylist_uuids,
        ),
        (
            "denylist-usernames",
            current.denylist_usernames != next.denylist_usernames,
        ),
        ("audit-log", current.audit_log != next.audit_log),
        ("debug-mode", current.debug_mode != next.debug_mode),
    ] {
        if differs {
            changed.push(key);
        }
    }
    changed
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
    fn parses_and_validates_tick_watchdog_threshold() {
        assert_eq!(ServerConfig::default().tick_watchdog_ms, 1000);
        let (config, warnings) = ServerConfig::parse("tick-watchdog-ms = 250\n");
        assert!(warnings.is_empty());
        assert_eq!(config.tick_watchdog_ms, 250);
        assert!(config.validate().is_empty());

        let (disabled, _) = ServerConfig::parse("tick-watchdog-ms = 0\n");
        assert_eq!(disabled.tick_watchdog_ms, 0);
        assert!(disabled.validate().is_empty());

        let (too_low, _) = ServerConfig::parse("tick-watchdog-ms = 10\n");
        assert!(too_low
            .validate()
            .iter()
            .any(|error| error.contains("tick-watchdog-ms")));
        let (invalid, warnings) = ServerConfig::parse("tick-watchdog-ms = fast\n");
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("invalid tick-watchdog-ms")));
        assert!(invalid.validate().is_empty());

        let mut next = ServerConfig::default();
        next.tick_watchdog_ms = 250;
        assert!(
            restart_required_changes(&ServerConfig::default(), &next).contains(&"tick-watchdog-ms")
        );
    }

    #[test]
    fn parses_metrics_endpoint_options() {
        let (config, warnings) =
            ServerConfig::parse("metrics-port = 9090\nmetrics-token = \"local-token\"\n");
        assert!(warnings.is_empty());
        assert_eq!(config.metrics_port, 9090);
        assert_eq!(config.metrics_token, "local-token");
    }

    #[test]
    fn parses_persistence_options() {
        let (config, warnings) =
            ServerConfig::parse("autosave-ticks = 1200\nsave-on-stop = false\nbackup-keep = 5\n");
        assert!(warnings.is_empty());
        assert_eq!(config.autosave_ticks, 1200);
        assert!(!config.save_on_stop);
        assert_eq!(config.backup_keep, 5);
    }

    #[test]
    fn parses_observability_options() {
        let (config, warnings) = ServerConfig::parse(
            "log-level = debug\nlog-format = json\nlog-history = 25\nmetrics-prefix = axion_test\n",
        );
        assert!(warnings.is_empty());
        assert_eq!(config.log_level, LogLevel::Debug);
        assert_eq!(config.log_format, LogFormat::Json);
        assert_eq!(config.log_history, 25);
        assert_eq!(config.metrics_prefix, "axion_test");
    }

    #[test]
    fn parses_login_security_options() {
        let (config, warnings) = ServerConfig::parse(
            "login-window-seconds = 30\nlogin-max-attempts = 4\nlogin-max-failures = 2\n\
             login-backoff-seconds = 15\nsecurity-max-tracked-ips = 128\nmax-connections-per-ip = 3\n\
             connection-rate-window-seconds = 2\nconnection-rate-per-ip = 16\n\
             allowlist-uuids = f84c6a7957954618b8a5c6f838b1f0d8\nallowlist-usernames = Notch\n",
        );
        assert!(warnings.is_empty());
        assert_eq!(config.login_window_seconds, 30);
        assert_eq!(config.login_max_attempts, 4);
        assert_eq!(config.login_max_failures, 2);
        assert_eq!(config.login_backoff_seconds, 15);
        assert_eq!(config.security_max_tracked_ips, 128);
        assert_eq!(config.max_connections_per_ip, 3);
        assert_eq!(config.connection_rate_window_seconds, 2);
        assert_eq!(config.connection_rate_per_ip, 16);
        assert_eq!(config.allowlist_uuids, "f84c6a7957954618b8a5c6f838b1f0d8");
        assert_eq!(config.allowlist_usernames, "Notch");
    }

    #[test]
    fn parses_audit_switch() {
        let (config, warnings) = ServerConfig::parse("audit-log = false\n");
        assert!(warnings.is_empty());
        assert!(!config.audit_log);
        let errors = ServerConfig::parse_strict("audit-log = maybe\n").unwrap_err();
        assert!(errors.iter().any(|error| error.contains("audit-log")));
    }

    #[test]
    fn parses_debug_mode_switch() {
        let (config, warnings) = ServerConfig::parse("debug-mode = true\n");
        assert!(warnings.is_empty());
        assert!(config.debug_mode);
        let errors = ServerConfig::parse_strict("debug-mode = maybe\n").unwrap_err();
        assert!(errors.iter().any(|error| error.contains("debug-mode")));
    }

    #[test]
    fn parses_log_destination_and_color_options() {
        let (config, warnings) = ServerConfig::parse_strict(
            "log-destination = file\n\
             log-file = \"logs/custom.log\"\n\
             log-max-bytes = 4096\n\
             log-keep = 2\n\
             color = never\n",
        )
        .unwrap();
        assert!(warnings.is_empty());
        assert_eq!(config.log_destination, LogDestination::File);
        assert_eq!(config.log_file, PathBuf::from("logs/custom.log"));
        assert_eq!(config.log_max_bytes, 4096);
        assert_eq!(config.log_keep, 2);
        assert_eq!(config.color, ColorMode::Never);

        let errors = ServerConfig::parse_strict(
            "log-destination = socket\nlog-file = \"../escape.log\"\ncolor = rainbow\n",
        )
        .unwrap_err();
        assert!(errors.iter().any(|error| error.contains("log-destination")));
        assert!(errors.iter().any(|error| error.contains("log-file")));
        assert!(errors.iter().any(|error| error.contains("color")));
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

    #[test]
    fn strict_parse_accepts_migrated_version_and_rejects_bad_ranges() {
        let (config, _) = ServerConfig::parse_strict("config-version = 0\nport = 25570\n")
            .expect("version-less config should migrate");
        assert_eq!(config.config_version, 1);
        assert_eq!(config.port, 25570);

        let errors = ServerConfig::parse_strict(
            "config-version = 2\nport = 0\nview-distance = 33\nmax-players = 0\n\
             compression-threshold = -2\nspawn-chunk-radius = 9\nplugins-dir = ../escape\n\
             autosave-ticks = 19\nbackup-keep = 101\nlog-history = 10001\nmetrics-prefix = \"\"\n\
             metrics-port = 70000\nmetrics-token = \"bad\u{1}token\"\n\
             login-window-seconds = 0\nlogin-max-attempts = 0\nlogin-max-failures = 0\n\
             login-backoff-seconds = 90000\nsecurity-max-tracked-ips = 0\nmax-connections-per-ip = 0\n\
             connection-rate-window-seconds = 0\nconnection-rate-per-ip = 0\n\
             allowlist-uuids = nonsense\n",
        )
        .expect_err("invalid values must fail strict parsing");
        assert!(errors.iter().any(|e| e.contains("config-version")));
        assert!(errors.iter().any(|e| e.contains("port")));
        assert!(errors.iter().any(|e| e.contains("view-distance")));
        assert!(errors.iter().any(|e| e.contains("max-players")));
        assert!(errors.iter().any(|e| e.contains("compression-threshold")));
        assert!(errors.iter().any(|e| e.contains("spawn-chunk-radius")));
        assert!(errors.iter().any(|e| e.contains("plugins-dir")));
        assert!(errors.iter().any(|e| e.contains("autosave-ticks")));
        assert!(errors.iter().any(|e| e.contains("backup-keep")));
        assert!(errors.iter().any(|e| e.contains("log-history")));
        assert!(errors.iter().any(|e| e.contains("metrics-prefix")));
        assert!(errors.iter().any(|e| e.contains("metrics-port")));
        assert!(errors.iter().any(|e| e.contains("metrics-token")));
        assert!(errors.iter().any(|e| e.contains("login-window-seconds")));
        assert!(errors.iter().any(|e| e.contains("login-max-attempts")));
        assert!(errors.iter().any(|e| e.contains("login-max-failures")));
        assert!(errors.iter().any(|e| e.contains("login-backoff-seconds")));
        assert!(errors
            .iter()
            .any(|e| e.contains("security-max-tracked-ips")));
        assert!(errors.iter().any(|e| e.contains("max-connections-per-ip")));
        assert!(errors
            .iter()
            .any(|e| e.contains("connection-rate-window-seconds")));
        assert!(errors.iter().any(|e| e.contains("connection-rate-per-ip")));
        assert!(errors.iter().any(|e| e.contains("allowlist-uuids")));
    }

    fn example_config(name: &str) -> ServerConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../configs")
            .join(name);
        let (config, warnings) = ServerConfig::load_strict(&path)
            .unwrap_or_else(|errors| panic!("{}: {}", path.display(), errors.join("; ")));
        assert!(warnings.is_empty(), "{}: {warnings:?}", path.display());
        assert_eq!(config.config_version, 1);
        config
    }

    #[test]
    fn example_configs_pass_strict_validation() {
        let offline = example_config("offline.toml");
        assert!(!offline.online_mode);
        assert!(!offline.encryption);

        let online = example_config("online.toml");
        assert!(online.online_mode);
        assert!(online.encryption);

        let dev = example_config("dev.toml");
        assert!(!dev.online_mode);
        assert_eq!(dev.compression_threshold, -1);
        assert!(dev.debug_mode);
    }

    #[test]
    fn resolves_data_paths_under_the_data_root() {
        let (config, warnings) = ServerConfig::parse("data-root = state\nplugins-dir = plugins\n");
        assert!(warnings.is_empty());
        assert_eq!(config.data_root, PathBuf::from("state"));
        assert_eq!(
            config.plugins_path().unwrap(),
            PathBuf::from("state/plugins")
        );

        let (escaping, _) = ServerConfig::parse("data-root = ../outside\n");
        assert!(!escaping.validate().is_empty());
        assert!(config.resolve_data_path(Path::new("../escape")).is_err());
        assert!(config.resolve_data_path(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn atomic_write_replaces_file_without_leaving_temp_files() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("axion-atomic-write-{}-{nonce}", std::process::id()));
        let path = dir.join("server.toml");
        fs::create_dir_all(&dir).unwrap();
        atomic_write(&path, b"first\n").unwrap();
        atomic_write(&path, b"second\n").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"second\n");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_plan_exposes_safe_values_only() {
        let current = ServerConfig::default();
        let (candidate, report) = plan_reload(
            &current,
            "motd = \"Reloaded\"\nlog-level = \"debug\"\nlog-format = \"json\"\nbackup-keep = 9\n",
        )
        .unwrap();
        assert_eq!(report.applied.motd, "Reloaded");
        assert_eq!(report.applied.log_level, LogLevel::Debug);
        assert_eq!(report.applied.log_format, LogFormat::Json);
        assert_eq!(report.applied.backup_keep, 9);
        assert!(report.restart_required.is_empty());
        assert_eq!(candidate.port, current.port);
    }

    #[test]
    fn load_strict_atomically_rewrites_versionless_config_once() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "axion-config-migration-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.toml");
        fs::write(&path, "# keep this comment\nport = 25570\n").unwrap();

        let (config, warnings) = ServerConfig::load_strict(&path).unwrap();
        assert_eq!(config.config_version, 1);
        assert_eq!(config.port, 25570);
        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.starts_with("config-version = 1\n# keep this comment\n"));
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("atomically rewrote")));

        let (second, second_warnings) = ServerConfig::load_strict(&path).unwrap();
        assert_eq!(second.config_version, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), migrated);
        assert!(!second_warnings
            .iter()
            .any(|warning| warning.contains("atomically rewrote")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_strict_rewrites_explicit_zero_schema() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("axion-config-zero-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.toml");
        fs::write(&path, "config-version = 0\nport = 25571\n").unwrap();

        let (config, warnings) = ServerConfig::load_strict(&path).unwrap();
        assert_eq!(config.config_version, 1);
        assert_eq!(config.port, 25571);
        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("config-version = 1"));
        assert!(!migrated.contains("config-version = 0"));
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("atomically rewrote")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reload_plan_reports_unsafe_changes_without_applying_them() {
        let current = ServerConfig::default();
        let (_candidate, report) = plan_reload(
            &current,
            "motd = \"Reloaded\"\nport = 25566\nplugins-dir = \"other\"\nonline-mode = true\n",
        )
        .unwrap();
        assert_eq!(report.applied.motd, "Reloaded");
        for key in ["port", "plugins-dir", "online-mode"] {
            assert!(report.restart_required.contains(&key), "missing {key}");
        }
        assert!(plan_reload(&current, "port = 70000\n").is_err());
    }
}
