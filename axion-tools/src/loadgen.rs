//! Dependency-free synthetic client load generator for Axion.
//!
//! This module drives real Minecraft 26.3 frames from `axion-protocol` against a
//! running Axion server. A checked-in [`LoadConfig`](crate::loadgen::LoadConfig) selects the number of
//! clients, ramp rate, chat/movement intervals, keep-alive behaviour and report
//! destination. Every run is deterministic: usernames, message text and movement
//! phases are derived from the configured seed and client index, never from
//! system entropy or wall-clock timestamps.
//!
//! Reports contain the counters used by TODO §10 (connections, packets, bytes,
//! client-loop ticks, observed server-tick spans and disconnect reasons) in both
//! human-readable and Prometheus-style form. When the target server exposes
//! `metrics-port`, its `/metrics` snapshot is appended so client-side and
//! server-side counters can be compared.

use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{Read, Write as IoWrite};
use std::net::{Shutdown, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use axion_protocol::crypto::CipherStream;
use axion_protocol::nbt::Nbt;
use axion_protocol::packets::{config, login, play};
use axion_protocol::{
    frame_packet_compressed, offline_uuid, Cursor, FrameDecoder, Writer, MAX_FRAME_LEN,
    PROTOCOL_VERSION,
};

use crate::rsa::encrypt_public_der;

/// Schema version of the checked-in load-generator configuration and reports.
pub const CONFIG_SCHEMA: u32 = 1;
/// Handshake packet id in the handshaking state.
pub const HANDSHAKE: u32 = 0x00;
/// Maximum number of synthetic clients in one run.
pub const MAX_CLIENTS: usize = 64;
/// Maximum run duration, in seconds.
pub const MAX_DURATION_SECONDS: u64 = 300;
/// Synthetic client tick interval; mirrors the server's fixed 20 TPS schedule.
pub const CLIENT_TICK: Duration = Duration::from_millis(50);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const READ_IDLE: Duration = Duration::from_millis(20);
const DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const REPORT_BYTES: usize = 1024 * 1024;
/// Serverbound configuration pong id; `config::PING` is the matching clientbound
/// i32 packet. Configuration id `0x04` is the serverbound i64 keep-alive.
const CONFIG_PONG: u32 = 0x05;
const CONFIG_CUSTOM_PAYLOAD: u32 = 0x02;
const MAX_REASON_LEN: usize = 160;
/// Maximum time allowed for both synthetic clients to observe both tab entries.
pub const TAB_VERIFY_DEADLINE: Duration = Duration::from_secs(5);
/// Maximum time allowed for a leave broadcast to reach the remaining client.
///
/// The broadcast is normally delivered in the same server tick; the bound is
/// deliberately wider so a busy test host cannot make the check flaky.
pub const PLAYER_REMOVE_DEADLINE: Duration = Duration::from_secs(2);
/// Maximum time allowed for the join-time peer sync and the later movement
/// broadcast to reach client 0 from client 1.
///
/// Both are emitted synchronously by the server's packet handler. The bound is
/// two seconds (40 server ticks) so a busy test host cannot make the check
/// flaky.
pub const PEER_MOVE_DEADLINE: Duration = Duration::from_secs(2);
/// Small finite offset added to client 1's spawn x coordinate for the wire
/// movement check. It is well below Axion's 64-block-per-tick movement bound.
pub const PEER_MOVE_OFFSET: f64 = 0.25;

/// One reproducible synthetic-client workload.
///
/// Root keys describe the target and the reporting; profile keys describe the
/// workload. The checked-in `axion-tools/configs/loadgen.toml` provides a short
/// `smoke` profile and the documented 50-client/60-second `acceptance` profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadConfig {
    /// Configuration schema version; only [`CONFIG_SCHEMA`] is accepted.
    pub schema: u32,
    /// Hostname or IP address of the target server.
    pub host: String,
    /// TCP port of the target server.
    pub port: u16,
    /// Default profile name, overridable by `--profile`.
    pub profile: String,
    /// Seed used to derive deterministic usernames, chat text and movement phases.
    pub seed: u64,
    /// Whether to perform encrypted login with a deterministic client secret.
    pub encryption: bool,
    /// Sanitized Prometheus prefix for the generated metrics block.
    pub metrics_prefix: String,
    /// Loopback metrics port of the target server; zero disables scraping.
    pub server_metrics_port: u16,
    /// Optional bearer token for the target's `/metrics` endpoint.
    pub server_metrics_token: String,
    /// Directory that receives the text and JSON reports.
    pub report_dir: PathBuf,
    /// Profile-specific report file name.
    pub report_file: String,
    /// Number of clients started during the run.
    pub clients: usize,
    /// Clients admitted per second during the ramp-up.
    pub ramp_clients_per_second: usize,
    /// Traffic duration after each client reaches play state, in seconds.
    pub duration_seconds: u64,
    /// Per-client chat interval in milliseconds; zero disables chat.
    pub chat_interval_ms: u64,
    /// Per-client movement interval in milliseconds; zero disables movement.
    pub movement_interval_ms: u64,
    /// Whether clients acknowledge server keep-alive requests.
    pub keep_alive_responses: bool,
    /// Prefix for generated usernames; a two-digit client index is appended.
    pub username_prefix: String,
}

impl Default for LoadConfig {
    fn default() -> Self {
        Self {
            schema: CONFIG_SCHEMA,
            host: "127.0.0.1".to_owned(),
            port: 25565,
            profile: "smoke".to_owned(),
            seed: 0x4158_494f_4c47_2026,
            encryption: false,
            metrics_prefix: "axion_loadgen".to_owned(),
            server_metrics_port: 0,
            server_metrics_token: String::new(),
            report_dir: PathBuf::from("loadgen/results"),
            report_file: "smoke.txt".to_owned(),
            clients: 4,
            ramp_clients_per_second: 4,
            duration_seconds: 3,
            chat_interval_ms: 1_000,
            movement_interval_ms: 500,
            keep_alive_responses: true,
            username_prefix: "LoadSmoke".to_owned(),
        }
    }
}

impl LoadConfig {
    /// Parses the small TOML subset used by the load generator.
    ///
    /// Root keys and `[profile]` sections use `key = value` pairs with integer,
    /// boolean and quoted-string values. Unknown keys, missing profiles and
    /// out-of-range values are rejected with line numbers. `profile_override`
    /// takes precedence over the file's `profile` key.
    pub fn parse(text: &str, profile_override: Option<&str>) -> Result<Self, String> {
        let mut root = Self::default();
        let mut profiles: BTreeMap<String, ProfileValues> = BTreeMap::new();
        let mut section = String::new();

        for (index, raw) in text.lines().enumerate() {
            let line_number = index + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                let name = name.trim();
                if name.is_empty() {
                    return Err(format!("line {line_number}: empty profile name"));
                }
                section.clear();
                section.push_str(name);
                profiles.entry(section.clone()).or_default();
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!("line {line_number}: expected key = value"));
            };
            let key = key.trim();
            let value = value.trim();
            if section.is_empty() {
                root.set_root(key, value, line_number)?;
            } else {
                profiles
                    .get_mut(&section)
                    .expect("sections are inserted when encountered")
                    .set(key, value, line_number)?;
            }
        }

        let profile = profile_override
            .map(str::to_owned)
            .unwrap_or_else(|| root.profile.clone());
        let values = profiles.get(&profile).ok_or_else(|| {
            format!(
                "unknown profile `{profile}`; known profiles: {}",
                profile_names(&profiles)
            )
        })?;
        let config = Self {
            profile,
            clients: values.clients.unwrap_or(root.clients),
            ramp_clients_per_second: values
                .ramp_clients_per_second
                .unwrap_or(root.ramp_clients_per_second),
            duration_seconds: values.duration_seconds.unwrap_or(root.duration_seconds),
            chat_interval_ms: values.chat_interval_ms.unwrap_or(root.chat_interval_ms),
            movement_interval_ms: values
                .movement_interval_ms
                .unwrap_or(root.movement_interval_ms),
            keep_alive_responses: values
                .keep_alive_responses
                .unwrap_or(root.keep_alive_responses),
            username_prefix: values
                .username_prefix
                .clone()
                .unwrap_or(root.username_prefix),
            report_file: values.report_file.clone().unwrap_or(root.report_file),
            ..root
        };
        config.validate()?;
        Ok(config)
    }

    /// Validates the effective configuration without parsing a file.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != CONFIG_SCHEMA {
            return Err(format!(
                "unsupported schema {}; expected {CONFIG_SCHEMA}",
                self.schema
            ));
        }
        if self.port == 0 {
            return Err("port must be 1..=65535".to_owned());
        }
        if self.host.is_empty() || self.host.len() > 253 {
            return Err("host must be a non-empty address of at most 253 bytes".to_owned());
        }
        if !(1..=MAX_CLIENTS).contains(&self.clients) {
            return Err(format!("clients must be 1..={MAX_CLIENTS}"));
        }
        if !(1..=MAX_CLIENTS).contains(&self.ramp_clients_per_second) {
            return Err(format!("ramp-clients-per-second must be 1..={MAX_CLIENTS}"));
        }
        if !(1..=MAX_DURATION_SECONDS).contains(&self.duration_seconds) {
            return Err(format!(
                "duration-seconds must be 1..={MAX_DURATION_SECONDS}"
            ));
        }
        for (name, value) in [
            ("chat-interval-ms", self.chat_interval_ms),
            ("movement-interval-ms", self.movement_interval_ms),
        ] {
            if value != 0 && !(20..=60_000).contains(&value) {
                return Err(format!("{name} must be 0 or 20..=60000"));
            }
        }
        if self.username_prefix.is_empty()
            || self.username_prefix.len() + 2 > 16
            || !self
                .username_prefix
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            return Err("username-prefix must be 1..=14 ASCII letters, digits or `_`".to_owned());
        }
        if self.report_file.is_empty()
            || !valid_relative_path(&self.report_file)
            || self
                .report_dir
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("report paths must be relative and must not contain `..`".to_owned());
        }
        self.metrics_prefix();
        Ok(())
    }

    /// Returns the sanitized metrics prefix used in the Prometheus block.
    pub fn metrics_prefix(&self) -> String {
        let mut out: String = self
            .metrics_prefix
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == ':' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        if out.is_empty() {
            out.push_str("axion_loadgen");
        }
        out
    }

    /// Path of the text report, resolved against `base`.
    pub fn report_path(&self, base: &Path) -> PathBuf {
        base.join(&self.report_dir).join(&self.report_file)
    }

    /// Deterministic username for client `index`.
    pub fn username(&self, index: usize) -> String {
        format!("{}{:02}", self.username_prefix, index)
    }

    fn set_root(&mut self, key: &str, value: &str, line: usize) -> Result<(), String> {
        match key {
            "schema" => self.schema = parse_max(key, value, line, u32::MAX as u64)? as u32,
            "host" => self.host = parse_string(value, line)?,
            "port" => self.port = parse_max(key, value, line, u16::MAX as u64)? as u16,
            "profile" => self.profile = parse_string(value, line)?,
            "seed" => self.seed = parse_u64(key, value, line)?,
            "encryption" => self.encryption = parse_bool(key, value, line)?,
            "metrics-prefix" => self.metrics_prefix = parse_string(value, line)?,
            "server-metrics-port" => {
                self.server_metrics_port = parse_max(key, value, line, u16::MAX as u64)? as u16
            }
            "server-metrics-token" => self.server_metrics_token = parse_string(value, line)?,
            "report-dir" => self.report_dir = PathBuf::from(parse_string(value, line)?),
            "report-file" => self.report_file = parse_string(value, line)?,
            other => return Err(format!("line {line}: unknown root key `{other}`")),
        }
        Ok(())
    }
}

#[derive(Default, Clone, Debug)]
struct ProfileValues {
    clients: Option<usize>,
    ramp_clients_per_second: Option<usize>,
    duration_seconds: Option<u64>,
    chat_interval_ms: Option<u64>,
    movement_interval_ms: Option<u64>,
    keep_alive_responses: Option<bool>,
    username_prefix: Option<String>,
    report_file: Option<String>,
}

impl ProfileValues {
    fn set(&mut self, key: &str, value: &str, line: usize) -> Result<(), String> {
        match key {
            "clients" => self.clients = Some(parse_u64(key, value, line)? as usize),
            "ramp-clients-per-second" => {
                self.ramp_clients_per_second = Some(parse_u64(key, value, line)? as usize)
            }
            "duration-seconds" => self.duration_seconds = Some(parse_u64(key, value, line)?),
            "chat-interval-ms" => self.chat_interval_ms = Some(parse_u64(key, value, line)?),
            "movement-interval-ms" => {
                self.movement_interval_ms = Some(parse_u64(key, value, line)?)
            }
            "keep-alive-responses" => {
                self.keep_alive_responses = Some(parse_bool(key, value, line)?)
            }
            "username-prefix" => self.username_prefix = Some(parse_string(value, line)?),
            "report-file" => self.report_file = Some(parse_string(value, line)?),
            other => return Err(format!("line {line}: unknown profile key `{other}`")),
        }
        Ok(())
    }
}

fn profile_names(profiles: &BTreeMap<String, ProfileValues>) -> String {
    profiles.keys().cloned().collect::<Vec<_>>().join(", ")
}

fn valid_relative_path(value: &str) -> bool {
    let path = Path::new(value);
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && !path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_string(value: &str, line: usize) -> Result<String, String> {
    let trimmed = value.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })
        .ok_or_else(|| format!("line {line}: expected a quoted string"))?;
    if unquoted.contains('\n') || unquoted.contains('\r') {
        return Err(format!("line {line}: string contains a line break"));
    }
    Ok(unquoted.replace("\\\"", "\"").replace("\\\\", "\\"))
}

fn parse_u64(key: &str, value: &str, line: usize) -> Result<u64, String> {
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("line {line}: {key} must be a non-negative integer"))
}

fn parse_max(key: &str, value: &str, line: usize, max: u64) -> Result<u64, String> {
    let parsed = parse_u64(key, value, line)?;
    if parsed > max {
        return Err(format!("line {line}: {key} must be 0..={max}"));
    }
    Ok(parsed)
}

fn parse_bool(key: &str, value: &str, line: usize) -> Result<bool, String> {
    match value.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("line {line}: {key} must be true or false")),
    }
}

/// Result of one load-generator run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadReport {
    /// Effective configuration, including the selected profile.
    pub config: LoadConfig,
    /// Wall-clock duration of the whole run, including ramp-up.
    pub elapsed_ms: u128,
    /// Number of clients that attempted a TCP connection.
    pub connect_attempts: u64,
    /// Number of clients that established a TCP connection.
    pub connects: u64,
    /// Number of clients that failed before establishing a TCP connection.
    pub connect_failures: u64,
    /// Number of clients that failed after connecting but before play state.
    pub login_failures: u64,
    /// Number of clients that reached play state.
    pub logins: u64,
    /// Number of clients that stayed connected for the whole traffic window.
    pub completed: u64,
    /// Disconnect/failure reasons, counted and sorted for reproducible reports.
    pub disconnect_reasons: BTreeMap<String, u64>,
    /// Disconnects that were not part of a successful run.
    pub unexpected_disconnects: u64,
    /// Synthetic client-loop ticks (20 Hz per connected client, not server ticks).
    pub ticks: u64,
    /// First server tick observed through `update_time` broadcasts.
    pub server_tick_first: Option<i64>,
    /// Last server tick observed through `update_time` broadcasts.
    pub server_tick_last: Option<i64>,
    /// Serverbound chat messages sent.
    pub chat_messages: u64,
    /// Serverbound movement packets sent.
    pub movements: u64,
    /// Keep-alive requests answered by synthetic clients.
    pub keep_alive_acks: u64,
    /// Frames received from the server.
    pub packets_in: u64,
    /// Frames sent to the server.
    pub packets_out: u64,
    /// Raw socket bytes received, including framing and encryption overhead.
    pub bytes_in: u64,
    /// Raw socket bytes written, including framing and encryption overhead.
    pub bytes_out: u64,
    /// Verbatim `/metrics` response from the target server, when enabled.
    pub server_metrics: Option<String>,
    /// Error encountered while scraping the target server's `/metrics`.
    pub server_metrics_error: Option<String>,
}

impl LoadReport {
    /// Whether every configured client completed with no unexpected disconnect.
    pub fn is_success(&self) -> bool {
        self.connect_attempts == self.config.clients as u64
            && self.connects == self.config.clients as u64
            && self.logins == self.config.clients as u64
            && self.completed == self.config.clients as u64
            && self.unexpected_disconnects == 0
    }

    /// Server ticks spanned by the observed `update_time` broadcasts.
    pub fn server_ticks_observed(&self) -> u64 {
        match (self.server_tick_first, self.server_tick_last) {
            (Some(first), Some(last)) if last >= first => (last - first + 1) as u64,
            _ => 0,
        }
    }

    /// Stable Prometheus-style rendering using the configured prefix.
    pub fn to_prometheus(&self) -> String {
        let prefix = self.config.metrics_prefix();
        let success = u8::from(self.is_success());
        let mut out = String::with_capacity(1024);
        let _ = writeln!(
            out,
            "# HELP {prefix}_connects_total Synthetic TCP connects."
        );
        let _ = writeln!(out, "# TYPE {prefix}_connects_total counter");
        let _ = writeln!(
            out,
            "# HELP {prefix}_client_ticks_total Synthetic 20 Hz client-loop ticks (not server ticks)."
        );
        let _ = writeln!(out, "# TYPE {prefix}_client_ticks_total counter");
        let _ = writeln!(
            out,
            "# HELP {prefix}_server_ticks_total Server tick ids spanned by observed update_time broadcasts."
        );
        let _ = writeln!(out, "# TYPE {prefix}_server_ticks_total counter");
        for (name, value) in [
            ("connect_attempts_total", self.connect_attempts),
            ("connects_total", self.connects),
            ("connect_failures_total", self.connect_failures),
            ("login_failures_total", self.login_failures),
            ("logins_total", self.logins),
            ("completed_clients_total", self.completed),
            ("unexpected_disconnects_total", self.unexpected_disconnects),
            ("client_ticks_total", self.ticks),
            ("server_ticks_total", self.server_ticks_observed()),
            ("chat_messages_total", self.chat_messages),
            ("movements_total", self.movements),
            ("keep_alive_acks_total", self.keep_alive_acks),
            ("packets_in_total", self.packets_in),
            ("packets_out_total", self.packets_out),
            ("bytes_in_total", self.bytes_in),
            ("bytes_out_total", self.bytes_out),
        ] {
            let _ = writeln!(out, "{prefix}_{name} {value}");
        }
        let _ = writeln!(out, "{prefix}_elapsed_ms {}", self.elapsed_ms);
        let _ = writeln!(out, "{prefix}_success {success}");
        for (reason, count) in &self.disconnect_reasons {
            let _ = writeln!(
                out,
                "{prefix}_disconnects_total{{reason=\"{}\"}} {count}",
                escape_label(reason)
            );
        }
        out
    }

    /// Human-readable report, including the Prometheus block and server metrics.
    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(2048);
        let _ = writeln!(out, "Axion loadgen report (schema {CONFIG_SCHEMA})");
        let _ = writeln!(
            out,
            "result={}",
            if self.is_success() { "PASS" } else { "FAIL" }
        );
        let _ = writeln!(
            out,
            "profile={} target={}:{} seed={} encryption={} keep-alive-responses={}",
            self.config.profile,
            self.config.host,
            self.config.port,
            self.config.seed,
            self.config.encryption,
            self.config.keep_alive_responses
        );
        let _ = writeln!(
            out,
            "clients={} ramp-clients-per-second={} duration-seconds={} chat-interval-ms={} movement-interval-ms={}",
            self.config.clients,
            self.config.ramp_clients_per_second,
            self.config.duration_seconds,
            self.config.chat_interval_ms,
            self.config.movement_interval_ms
        );
        let _ = writeln!(
            out,
            "elapsed-ms={} connect-attempts={} connects={} connect-failures={} login-failures={} logins={} completed={} unexpected-disconnects={}",
            self.elapsed_ms,
            self.connect_attempts,
            self.connects,
            self.connect_failures,
            self.login_failures,
            self.logins,
            self.completed,
            self.unexpected_disconnects
        );
        let _ = writeln!(
            out,
            "client-ticks={} server-ticks={} chat-messages={} movements={} keep-alive-acks={}",
            self.ticks,
            self.server_ticks_observed(),
            self.chat_messages,
            self.movements,
            self.keep_alive_acks
        );
        let _ = writeln!(
            out,
            "packets-in={} packets-out={} bytes-in={} bytes-out={}",
            self.packets_in, self.packets_out, self.bytes_in, self.bytes_out
        );
        let _ = writeln!(out, "disconnect-reasons:");
        if self.disconnect_reasons.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            for (reason, count) in &self.disconnect_reasons {
                let _ = writeln!(out, "  {reason}={count}");
            }
        }
        let _ = writeln!(out, "metrics:");
        out.push_str(&self.to_prometheus());
        if let Some(metrics) = &self.server_metrics {
            let _ = writeln!(
                out,
                "server-metrics (127.0.0.1:{}):",
                self.config.server_metrics_port
            );
            out.push_str(metrics);
            if !metrics.ends_with('\n') {
                out.push('\n');
            }
        } else if let Some(error) = &self.server_metrics_error {
            let _ = writeln!(out, "server-metrics-error={error}");
        }
        out
    }

    /// Machine-readable rendering with the same schema as the text report.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(2048);
        let _ = write!(
            out,
            "{{\"schema\":{CONFIG_SCHEMA},\"result\":\"{}\"",
            if self.is_success() { "PASS" } else { "FAIL" }
        );
        let _ = write!(
            out,
            ",\"profile\":{},\"target\":{},\"seed\":{},\"encryption\":{},",
            json_quote(&self.config.profile),
            json_quote(&format!("{}:{}", self.config.host, self.config.port)),
            self.config.seed,
            self.config.encryption
        );
        for (name, value) in [
            ("elapsed_ms", self.elapsed_ms),
            ("connect_attempts", u128::from(self.connect_attempts)),
            ("connects", u128::from(self.connects)),
            ("connect_failures", u128::from(self.connect_failures)),
            ("login_failures", u128::from(self.login_failures)),
            ("logins", u128::from(self.logins)),
            ("completed", u128::from(self.completed)),
            (
                "unexpected_disconnects",
                u128::from(self.unexpected_disconnects),
            ),
            ("client_ticks", u128::from(self.ticks)),
            ("server_ticks", u128::from(self.server_ticks_observed())),
            ("chat_messages", u128::from(self.chat_messages)),
            ("movements", u128::from(self.movements)),
            ("keep_alive_acks", u128::from(self.keep_alive_acks)),
            ("packets_in", u128::from(self.packets_in)),
            ("packets_out", u128::from(self.packets_out)),
            ("bytes_in", u128::from(self.bytes_in)),
            ("bytes_out", u128::from(self.bytes_out)),
        ] {
            let _ = write!(out, "\"{name}\":{value},");
        }
        out.push_str("\"disconnect_reasons\":{");
        for (index, (reason, count)) in self.disconnect_reasons.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}:{count}", json_quote(reason));
        }
        out.push_str("},\"server_metrics\":");
        match &self.server_metrics {
            Some(metrics) => out.push_str(&json_quote(metrics)),
            None => out.push_str("null"),
        }
        out.push_str(",\"server_metrics_error\":");
        match &self.server_metrics_error {
            Some(error) => out.push_str(&json_quote(error)),
            None => out.push_str("null"),
        }
        out.push('}');
        out
    }

    /// Writes the text report and its `.json` sibling, returning both paths.
    pub fn write(&self, path: &Path) -> Result<Vec<PathBuf>, String> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        let json_path = path.with_extension("json");
        fs::write(path, self.to_text())
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        fs::write(&json_path, self.to_json())
            .map_err(|error| format!("could not write {}: {error}", json_path.display()))?;
        Ok(vec![path.to_path_buf(), json_path])
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn json_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch < ' ' => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Fetches the target server's `/metrics` snapshot over loopback HTTP.
///
/// The request is a single bounded GET; the response body is capped at 1 MiB.
/// A non-empty token is sent as a bearer token and never logged by this crate.
pub fn fetch_server_metrics(port: u16, token: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|error| format!("metrics connect to 127.0.0.1:{port} failed: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| error.to_string())?;
    let mut request =
        format!("GET /metrics HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if !token.is_empty() {
        let _ = writeln!(request, "Authorization: Bearer {token}");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut response = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    while response.len() < REPORT_BYTES {
        let count = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..count]);
    }
    let divider = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "metrics response has no header terminator".to_owned())?;
    let head = String::from_utf8_lossy(&response[..divider]);
    let status = head
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default();
    if status != "200" {
        return Err(format!("metrics endpoint returned HTTP {status}"));
    }
    let body = &response[divider + 4..];
    Ok(String::from_utf8_lossy(body).into_owned())
}

/// Runs the configured workload and aggregates every client outcome.
///
/// Each client runs on a named thread with a bounded 64-client ceiling. The
/// function returns only after every spawned thread has exited, so callers never
/// need to manage background tasks. A failure to start one client is recorded as
/// a synthetic connect failure and the remaining clients still run; a missing or
/// panicked client thread is likewise recorded as a failure instead of leaving
/// detached threads behind.
pub fn run(config: &LoadConfig) -> Result<LoadReport, String> {
    config.validate()?;
    let started = Instant::now();
    let (sender, receiver) = mpsc::channel();
    let mut threads = Vec::with_capacity(config.clients);
    let mut outcomes: BTreeMap<usize, ClientOutcome> = BTreeMap::new();
    for index in 0..config.clients {
        let client_config = config.clone();
        let sender = sender.clone();
        match thread::Builder::new()
            .name(format!("axion-loadgen-{index:02}"))
            .spawn(move || {
                let outcome = drive_client(&client_config, index);
                let _ = sender.send(outcome);
            }) {
            Ok(handle) => threads.push((index, handle)),
            Err(error) => {
                let mut outcome = ClientOutcome::new(index);
                outcome.fail(
                    "connect",
                    format!("could not start client thread {index}: {error}"),
                );
                outcomes.insert(index, outcome);
            }
        }
    }
    drop(sender);
    // Outcomes arrive in completion order, so key them by the index carried
    // by each client rather than by receive order.
    for (index, _) in &threads {
        let outcome = receiver.recv().unwrap_or_else(|error| {
            let mut missing = ClientOutcome::new(*index);
            missing.fail(
                "client",
                format!("client thread {index} stopped without an outcome: {error}"),
            );
            missing
        });
        outcomes.insert(outcome.index, outcome);
    }
    for (index, handle) in threads {
        if handle.join().is_err() {
            let outcome = outcomes
                .entry(index)
                .or_insert_with(|| ClientOutcome::new(index));
            outcome.fail("client", format!("client thread {index} panicked"));
        }
    }
    for index in 0..config.clients {
        outcomes.entry(index).or_insert_with(|| {
            let mut missing = ClientOutcome::new(index);
            missing.fail(
                "client",
                format!("client thread {index} did not report an outcome"),
            );
            missing
        });
    }

    let mut report = LoadReport {
        config: config.clone(),
        elapsed_ms: started.elapsed().as_millis(),
        connect_attempts: config.clients as u64,
        ..LoadReport::empty()
    };
    for outcome in outcomes.into_values() {
        report.connects += u64::from(outcome.connected);
        report.connect_failures += u64::from(!outcome.connected);
        report.login_failures += u64::from(outcome.connected && !outcome.logged_in);
        report.logins += u64::from(outcome.logged_in);
        report.completed += u64::from(outcome.completed);
        report.unexpected_disconnects += u64::from(outcome.unexpected_disconnect);
        report.ticks += outcome.ticks;
        report.chat_messages += outcome.chat_messages;
        report.movements += outcome.movements;
        report.keep_alive_acks += outcome.keep_alive_acks;
        report.packets_in += outcome.packets_in;
        report.packets_out += outcome.packets_out;
        report.bytes_in += outcome.bytes_in;
        report.bytes_out += outcome.bytes_out;
        report.server_tick_first = match (report.server_tick_first, outcome.server_tick_first) {
            (Some(first), Some(next)) => Some(first.min(next)),
            (Some(first), None) => Some(first),
            (None, Some(next)) => Some(next),
            (None, None) => None,
        };
        report.server_tick_last = match (report.server_tick_last, outcome.server_tick_last) {
            (Some(last), Some(next)) => Some(last.max(next)),
            (Some(last), None) => Some(last),
            (None, Some(next)) => Some(next),
            (None, None) => None,
        };
        if let Some(reason) = outcome.reason {
            *report.disconnect_reasons.entry(reason).or_insert(0) += 1;
        }
    }
    if config.server_metrics_port != 0 {
        match fetch_server_metrics(config.server_metrics_port, &config.server_metrics_token) {
            Ok(metrics) => report.server_metrics = Some(metrics),
            Err(error) => report.server_metrics_error = Some(error),
        }
    }
    Ok(report)
}

/// Observed tab-list and peer-position state from a bounded two-client check.
#[derive(Clone, Debug, PartialEq)]
pub struct TabListVerification {
    /// UUID-to-username entries seen by client 0 after both clients joined.
    pub first_client_tab: BTreeMap<[u8; 16], String>,
    /// UUID-to-username entries seen by client 1 after both clients joined.
    pub second_client_tab: BTreeMap<[u8; 16], String>,
    /// Entity id assigned to client 0 in its own play login packet.
    pub first_entity_id: i32,
    /// Entity id assigned to client 1 in its own play login packet.
    pub second_entity_id: i32,
    /// Client 1's movement as observed by client 0.
    pub movement: PeerMovementVerification,
    /// UUID whose removal was broadcast when client 1 disconnected.
    pub removed_uuid: [u8; 16],
    /// Delay from client 1's disconnect to the observed `player_remove` frame.
    pub remove_latency: Duration,
}

/// One client-1 movement broadcast observed by client 0.
///
/// 26.3 `sync_entity_position` (0x23) carries an entity id, not a UUID. The UUID
/// is taken from the tab entries both clients saw, and Axion's `login` path
/// allocates the entity id for that same UUID before play state begins.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerMovementVerification {
    /// Entity id from client 1's own play login packet.
    pub sender_entity_id: i32,
    /// Entity id carried by the broadcast received by client 0.
    pub observed_entity_id: i32,
    /// Client 1's offline UUID from the verified tab entries.
    pub uuid: [u8; 16],
    /// Position sent by client 1 in serverbound `position` (0x1e).
    pub sent_position: (f64, f64, f64),
    /// Position decoded from client 0's `sync_entity_position` (0x23).
    pub observed_position: (f64, f64, f64),
    /// Time from sending 0x1e to observing the matching 0x23.
    pub latency: Duration,
}

/// Fields retained from each client's play handshake.
#[derive(Clone, Debug, PartialEq)]
struct LoginObservation {
    /// First `player_info` body, used as the tab-list seed.
    player_info: Vec<u8>,
    /// Entity id from clientbound `login` (0x32).
    entity_id: i32,
    /// Spawn position from clientbound `position` (0x49).
    spawn_position: (f64, f64, f64),
}

/// One decoded linear `sync_entity_position` packet.
#[derive(Clone, Debug, PartialEq)]
struct SyncObservation {
    entity_id: i32,
    position: (f64, f64, f64),
    yaw: f32,
    pitch: f32,
    on_ground: bool,
}

/// One decoded `player_info` add-player entry.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TabObservation {
    uuid: [u8; 16],
    username: String,
}

// Action bit ids from the vendored 26.3 `ClientboundPlayerInfoUpdatePacket`:
// ADD_PLAYER(0), INITIALIZE_CHAT(1), UPDATE_GAME_MODE(2), UPDATE_LISTED(3),
// UPDATE_LATENCY(4), UPDATE_DISPLAY_NAME(5), UPDATE_LIST_ORDER(6), UPDATE_HAT(7).
const PLAYER_INFO_ADD: u8 = 1 << 0;
const PLAYER_INFO_GAME_MODE: u8 = 1 << 2;
const PLAYER_INFO_LISTED: u8 = 1 << 3;
const PLAYER_INFO_LATENCY: u8 = 1 << 4;
const PLAYER_INFO_KNOWN: u8 =
    PLAYER_INFO_ADD | PLAYER_INFO_GAME_MODE | PLAYER_INFO_LISTED | PLAYER_INFO_LATENCY;

/// Decodes the `player_info` fields Axion emits, returning only add-player entries.
///
/// The layout follows the decompiled 26.3 `ClientboundPlayerInfoUpdatePacket`:
/// a one-byte `EnumSet<Action>` mask, a VarInt entry count, then for each entry
/// a UUID followed by the selected actions' fields in action-id order. Axion's
/// builder selects ADD_PLAYER, UPDATE_GAME_MODE, UPDATE_LISTED and
/// UPDATE_LATENCY; any other action bit is rejected instead of guessed.
fn decode_player_info(body: &[u8]) -> Result<(u8, Vec<TabObservation>), String> {
    let mut cursor = Cursor::new(body);
    let actions = cursor.read_u8().map_err(|error| error.to_string())?;
    let unsupported = actions & !PLAYER_INFO_KNOWN;
    if unsupported != 0 {
        return Err(format!(
            "unsupported player_info action bits 0x{unsupported:02x}"
        ));
    }
    let count = cursor.read_varint().map_err(|error| error.to_string())?;
    if !(0..=64).contains(&count) {
        return Err(format!("invalid player_info entry count {count}"));
    }
    let mut entries = Vec::new();
    for _ in 0..count {
        let uuid = cursor.read_uuid().map_err(|error| error.to_string())?;
        let mut username = None;
        if actions & PLAYER_INFO_ADD != 0 {
            // ADD_PLAYER: player name, then a VarInt-counted property map where
            // each property has a name, value and nullable signature.
            username = Some(cursor.read_string().map_err(|error| error.to_string())?);
            let properties = cursor.read_varint().map_err(|error| error.to_string())?;
            if !(0..=16).contains(&properties) {
                return Err(format!("invalid player_info property count {properties}"));
            }
            for _ in 0..properties {
                let _name = cursor.read_string().map_err(|error| error.to_string())?;
                let _value = cursor.read_string().map_err(|error| error.to_string())?;
                let _signature = cursor
                    .read_option(|cursor| cursor.read_string())
                    .map_err(|error| error.to_string())?;
            }
        }
        if actions & PLAYER_INFO_GAME_MODE != 0 {
            let _game_mode = cursor.read_varint().map_err(|error| error.to_string())?;
        }
        if actions & PLAYER_INFO_LISTED != 0 {
            let _listed = cursor.read_bool().map_err(|error| error.to_string())?;
        }
        if actions & PLAYER_INFO_LATENCY != 0 {
            let _latency = cursor.read_varint().map_err(|error| error.to_string())?;
        }
        if let Some(username) = username {
            entries.push(TabObservation { uuid, username });
        }
    }
    if !cursor.is_empty() {
        return Err(format!(
            "player_info has {} trailing bytes",
            cursor.remaining()
        ));
    }
    Ok((actions, entries))
}

/// Decodes a `player_remove` body: a VarInt count followed by that many UUIDs.
fn decode_player_remove(body: &[u8]) -> Result<Vec<[u8; 16]>, String> {
    let mut cursor = Cursor::new(body);
    let count = cursor.read_varint().map_err(|error| error.to_string())?;
    if !(0..=64).contains(&count) {
        return Err(format!("invalid player_remove entry count {count}"));
    }
    let mut uuids = Vec::with_capacity(count as usize);
    for _ in 0..count {
        uuids.push(cursor.read_uuid().map_err(|error| error.to_string())?);
    }
    if !cursor.is_empty() {
        return Err(format!(
            "player_remove has {} trailing bytes",
            cursor.remaining()
        ));
    }
    Ok(uuids)
}

/// Decodes one linear `sync_entity_position` (0x23) body.
///
/// The decompiled 26.3 `ClientboundEntityPositionSyncPacket` writes a VarInt
/// entity id, a VarInt `PositionPath` discriminator (0 = linear), three f64
/// coordinates, f32 yaw/pitch and one boolean. The vendored protocol JSON gives
/// the same layout; stepped paths (discriminator 1) are deliberately rejected
/// instead of guessed.
fn decode_sync_entity_position(body: &[u8]) -> Result<SyncObservation, String> {
    let mut cursor = Cursor::new(body);
    let entity_id = cursor.read_varint().map_err(|error| error.to_string())?;
    let path = cursor.read_varint().map_err(|error| error.to_string())?;
    if path != 0 {
        return Err(format!("unsupported sync_entity_position path {path}"));
    }
    let x = cursor.read_f64().map_err(|error| error.to_string())?;
    let y = cursor.read_f64().map_err(|error| error.to_string())?;
    let z = cursor.read_f64().map_err(|error| error.to_string())?;
    let yaw = cursor.read_f32().map_err(|error| error.to_string())?;
    let pitch = cursor.read_f32().map_err(|error| error.to_string())?;
    let on_ground = cursor.read_bool().map_err(|error| error.to_string())?;
    if !cursor.is_empty() {
        return Err(format!(
            "sync_entity_position has {} trailing bytes",
            cursor.remaining()
        ));
    }
    if !finite_position((x, y, z)) || !yaw.is_finite() || !pitch.is_finite() {
        return Err("sync_entity_position contained a non-finite value".to_owned());
    }
    Ok(SyncObservation {
        entity_id,
        position: (x, y, z),
        yaw,
        pitch,
        on_ground,
    })
}

fn finite_position(position: (f64, f64, f64)) -> bool {
    position.0.is_finite() && position.1.is_finite() && position.2.is_finite()
}

/// Builds a serverbound `position` (0x1e) body at `spawn + (offset, 0, 0)`.
///
/// The decompiled 26.3 `ServerboundMovePlayerPacket.Pos` writes three f64
/// coordinates followed by one movement-flags byte. Zero clears `onGround` and
/// `hasHorizontalCollision`; Axion's validation only uses the coordinates.
fn peer_move_body(spawn: (f64, f64, f64), offset: f64) -> Vec<u8> {
    let (x, y, z) = spawn;
    let mut out = Writer::with_capacity(32);
    out.write_f64(x + offset)
        .write_f64(y)
        .write_f64(z)
        .write_u8(0);
    out.into_inner()
}

/// Connects one client and completes login, configuration and the play join.
fn connect_and_login(
    config: &LoadConfig,
    index: usize,
) -> Result<(WireClient, ClientOutcome, LoginObservation), String> {
    let stream = TcpStream::connect((config.host.as_str(), config.port))
        .map_err(|error| format!("client {index} connect failed: {error}"))?;
    let mut wire = WireClient::new(stream);
    let mut outcome = ClientOutcome::new(index);
    let username = config.username(index);
    match login(&mut wire, config, &username, &mut outcome) {
        Ok(player_info) => Ok((wire, outcome, player_info)),
        Err(error) => {
            wire.close_gracefully();
            Err(format!("client {index} login failed: {error}"))
        }
    }
}

/// Accumulates tab-list entries until both expected users are visible.
fn wait_for_tab_entries(
    wire: &mut WireClient,
    config: &LoadConfig,
    outcome: &mut ClientOutcome,
    seed: &[u8],
    expected: &[(String, [u8; 16])],
) -> Result<BTreeMap<[u8; 16], String>, String> {
    let deadline = Instant::now() + TAB_VERIFY_DEADLINE;
    wire.deadline = deadline;
    let (_, seeded) = decode_player_info(seed)?;
    let mut tab: BTreeMap<[u8; 16], String> = BTreeMap::new();
    for entry in seeded {
        tab.insert(entry.uuid, entry.username);
    }
    loop {
        if expected
            .iter()
            .all(|(name, uuid)| tab.get(uuid).is_some_and(|seen| seen == name))
        {
            return Ok(tab);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for both tab entries; observed {tab:?}"
            ));
        }
        let (id, body) = wire.read_play_frame(config, outcome)?;
        if id == play::PLAYER_INFO {
            let (_, entries) = decode_player_info(&body)?;
            for entry in entries {
                tab.insert(entry.uuid, entry.username);
            }
        }
    }
}

/// Waits for a `player_remove` entry for `uuid` and returns its arrival time.
fn wait_for_player_remove(
    wire: &mut WireClient,
    config: &LoadConfig,
    outcome: &mut ClientOutcome,
    uuid: [u8; 16],
) -> Result<Instant, String> {
    let deadline = Instant::now() + PLAYER_REMOVE_DEADLINE;
    wire.deadline = deadline;
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "player_remove for {:02x?} did not arrive within {:?}",
                uuid, PLAYER_REMOVE_DEADLINE
            ));
        }
        let (id, body) = wire.read_play_frame(config, outcome)?;
        if id == play::PLAYER_REMOVE {
            let removed = decode_player_remove(&body)?;
            if removed.contains(&uuid) {
                return Ok(Instant::now());
            }
        }
    }
}

/// Consumes client 0's join-time `sync_entity_position` for the other player.
///
/// Axion sends this frame immediately after the two-entry `player_info` broadcast
/// when client 1 enters play. It carries no UUID, so the id is correlated with
/// client 1's own play login and tab entry by the caller. Any frame carrying
/// client 0's own id is skipped.
fn wait_for_peer_join_sync(
    wire: &mut WireClient,
    config: &LoadConfig,
    outcome: &mut ClientOutcome,
    own_entity_id: i32,
) -> Result<SyncObservation, String> {
    let deadline = Instant::now() + PEER_MOVE_DEADLINE;
    wire.deadline = deadline;
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "join-time sync_entity_position for a peer did not arrive within {PEER_MOVE_DEADLINE:?}"
            ));
        }
        let (id, body) = wire.read_play_frame(config, outcome)?;
        if id != play::SYNC_ENTITY_POSITION {
            continue;
        }
        let sync = decode_sync_entity_position(&body)?;
        if sync.entity_id != own_entity_id {
            return Ok(sync);
        }
    }
}

/// Waits for client 0 to receive the `sync_entity_position` caused by client 1's
/// serverbound movement.
///
/// The join-time sync is consumed first, so a frame only matches when both its
/// entity id and its position are the newly sent ones.
fn wait_for_peer_movement(
    wire: &mut WireClient,
    config: &LoadConfig,
    outcome: &mut ClientOutcome,
    entity_id: i32,
    expected_position: (f64, f64, f64),
    sent_at: Instant,
) -> Result<(SyncObservation, Instant), String> {
    let deadline = sent_at + PEER_MOVE_DEADLINE;
    wire.deadline = deadline;
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "peer sync_entity_position for entity {entity_id} at {expected_position:?} did not arrive within {PEER_MOVE_DEADLINE:?}"
            ));
        }
        let (id, body) = wire.read_play_frame(config, outcome)?;
        if id != play::SYNC_ENTITY_POSITION {
            continue;
        }
        let sync = decode_sync_entity_position(&body)?;
        if sync.entity_id == entity_id && sync.position == expected_position {
            return Ok((sync, Instant::now()));
        }
    }
}

/// Verifies the TODO §7.1 two-client join, movement and leave flow over the wire.
///
/// Two synthetic clients use indices 0 and 1 of `config` (at least two clients
/// must be configured). Both complete configuration and the play join, then
/// each must observe both usernames and their offline UUIDs in `PLAYER_INFO`
/// tab entries. Client 0 must also see client 1's join-time
/// `SYNC_ENTITY_POSITION` (0x23). Client 1 then sends a normal serverbound
/// `position` (0x1e) at [`PEER_MOVE_OFFSET`] from its spawn position, and client
/// 0 must receive the matching peer broadcast within [`PEER_MOVE_DEADLINE`]
/// with the same entity id and new position. Finally client 1 disconnects and
/// its UUID must appear in a `PLAYER_REMOVE` (0x46) frame within
/// [`PLAYER_REMOVE_DEADLINE`]. The ordinary [`run`] workload is untouched; this
/// helper is a bounded, standalone check.
pub fn verify_two_client_tab_list(config: &LoadConfig) -> Result<TabListVerification, String> {
    config.validate()?;
    if config.clients < 2 {
        return Err("two-client verification requires at least two configured clients".to_owned());
    }
    let (mut first, mut first_outcome, first_login) = connect_and_login(config, 0)?;
    let (mut second, mut second_outcome, second_login) = match connect_and_login(config, 1) {
        Ok(connected) => connected,
        Err(error) => {
            first.close_gracefully();
            return Err(error);
        }
    };

    let expected = [
        (config.username(0), offline_uuid(&config.username(0))),
        (config.username(1), offline_uuid(&config.username(1))),
    ];
    let verification = (|| {
        let first_tab = wait_for_tab_entries(
            &mut first,
            config,
            &mut first_outcome,
            &first_login.player_info,
            &expected,
        )
        .map_err(|error| format!("client 0 tab list: {error}"))?;
        let second_tab = wait_for_tab_entries(
            &mut second,
            config,
            &mut second_outcome,
            &second_login.player_info,
            &expected,
        )
        .map_err(|error| format!("client 1 tab list: {error}"))?;

        let join_sync = wait_for_peer_join_sync(
            &mut first,
            config,
            &mut first_outcome,
            first_login.entity_id,
        )
        .map_err(|error| format!("client 0 join-time peer sync: {error}"))?;
        let sent_position = (
            second_login.spawn_position.0 + PEER_MOVE_OFFSET,
            second_login.spawn_position.1,
            second_login.spawn_position.2,
        );
        let sent_at = Instant::now();
        second.send(
            play::POSITION_IN,
            &peer_move_body(second_login.spawn_position, PEER_MOVE_OFFSET),
        )?;
        second_outcome.movements += 1;
        let (moved, received_at) = wait_for_peer_movement(
            &mut first,
            config,
            &mut first_outcome,
            join_sync.entity_id,
            sent_position,
            sent_at,
        )
        .map_err(|error| format!("client 0 peer movement: {error}"))?;
        let movement = PeerMovementVerification {
            sender_entity_id: second_login.entity_id,
            observed_entity_id: moved.entity_id,
            uuid: expected[1].1,
            sent_position,
            observed_position: moved.position,
            latency: received_at.saturating_duration_since(sent_at),
        };

        let removed_uuid = expected[1].1;
        let disconnect_at = Instant::now();
        second.close_gracefully();
        let removed_at =
            wait_for_player_remove(&mut first, config, &mut first_outcome, removed_uuid)
                .map_err(|error| format!("client 0 player_remove: {error}"))?;
        Ok(TabListVerification {
            first_client_tab: first_tab,
            second_client_tab: second_tab,
            first_entity_id: first_login.entity_id,
            second_entity_id: second_login.entity_id,
            movement,
            removed_uuid,
            remove_latency: removed_at.saturating_duration_since(disconnect_at),
        })
    })();
    first.close_gracefully();
    verification
}

impl LoadReport {
    fn empty() -> Self {
        Self {
            config: LoadConfig::default(),
            elapsed_ms: 0,
            connect_attempts: 0,
            connects: 0,
            connect_failures: 0,
            login_failures: 0,
            logins: 0,
            completed: 0,
            disconnect_reasons: BTreeMap::new(),
            unexpected_disconnects: 0,
            ticks: 0,
            server_tick_first: None,
            server_tick_last: None,
            chat_messages: 0,
            movements: 0,
            keep_alive_acks: 0,
            packets_in: 0,
            packets_out: 0,
            bytes_in: 0,
            bytes_out: 0,
            server_metrics: None,
            server_metrics_error: None,
        }
    }
}

#[derive(Debug)]
struct ClientOutcome {
    index: usize,
    connected: bool,
    logged_in: bool,
    completed: bool,
    reason: Option<String>,
    unexpected_disconnect: bool,
    ticks: u64,
    chat_messages: u64,
    movements: u64,
    keep_alive_acks: u64,
    packets_in: u64,
    packets_out: u64,
    bytes_in: u64,
    bytes_out: u64,
    server_tick_first: Option<i64>,
    server_tick_last: Option<i64>,
}

impl ClientOutcome {
    fn new(index: usize) -> Self {
        Self {
            index,
            connected: false,
            logged_in: false,
            completed: false,
            reason: None,
            unexpected_disconnect: false,
            ticks: 0,
            chat_messages: 0,
            movements: 0,
            keep_alive_acks: 0,
            packets_in: 0,
            packets_out: 0,
            bytes_in: 0,
            bytes_out: 0,
            server_tick_first: None,
            server_tick_last: None,
        }
    }

    fn fail(&mut self, stage: &str, error: String) {
        let reason = format!("{stage}: {}", bound_reason(&error));
        if self.reason.is_none() {
            self.reason = Some(reason);
        }
        self.unexpected_disconnect = true;
    }
}

fn bound_reason(reason: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= MAX_REASON_LEN {
        trimmed.to_owned()
    } else {
        let mut end = MAX_REASON_LEN;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    }
}

fn drive_client(config: &LoadConfig, index: usize) -> ClientOutcome {
    let mut outcome = ClientOutcome::new(index);
    let ramp = Duration::from_millis((1000 * index / config.ramp_clients_per_second) as u64);
    if !ramp.is_zero() {
        thread::sleep(ramp);
    }
    let username = config.username(index);
    let stream = match TcpStream::connect((config.host.as_str(), config.port)) {
        Ok(stream) => stream,
        Err(error) => {
            outcome.fail("connect", error.to_string());
            return outcome;
        }
    };
    outcome.connected = true;
    let mut wire = WireClient::new(stream);
    let result = (|| {
        login(&mut wire, config, &username, &mut outcome)?;
        outcome.logged_in = true;
        traffic(&mut wire, config, index, &mut outcome)?;
        outcome.completed = true;
        Ok::<(), String>(())
    })();
    wire.close_gracefully();
    wire.copy_counters(&mut outcome);
    if let Err(error) = result {
        outcome.fail("client", error);
    }
    outcome
}

struct WireClient {
    stream: TcpStream,
    decoder: FrameDecoder,
    cipher: Option<CipherStream>,
    threshold: i32,
    deadline: Instant,
    packets_in: u64,
    packets_out: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl WireClient {
    fn new(stream: TcpStream) -> Self {
        let _ = stream.set_read_timeout(Some(READ_IDLE));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        Self {
            stream,
            decoder: FrameDecoder::new(MAX_FRAME_LEN),
            cipher: None,
            threshold: -1,
            deadline: Instant::now() + LOGIN_TIMEOUT,
            packets_in: 0,
            packets_out: 0,
            bytes_in: 0,
            bytes_out: 0,
        }
    }

    fn send(&mut self, id: u32, body: &[u8]) -> Result<(), String> {
        let mut frame = frame_packet_compressed(id, body, self.threshold);
        if let Some(cipher) = self.cipher.as_mut() {
            cipher
                .encrypt(&mut frame)
                .map_err(|error| format!("encryption failed: {error}"))?;
        }
        self.stream
            .write_all(&frame)
            .map_err(|error| format!("socket write failed: {error}"))?;
        self.bytes_out += frame.len() as u64;
        self.packets_out += 1;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<(u32, Vec<u8>), String> {
        loop {
            if let Some(frame) = self
                .decoder
                .next_frame()
                .map_err(|error| format!("frame decode failed: {error}"))?
            {
                self.packets_in += 1;
                return Ok(frame);
            }
            if Instant::now() >= self.deadline {
                return Err("timed out waiting for a packet".to_owned());
            }
            // Read at most one frame's worth of bytes: this avoids consuming
            // bytes that belong to a frame decoded under different compression
            // or encryption settings.
            let want = self.decoder.needed_bytes().min(8 * 1024);
            let mut chunk = [0u8; 8 * 1024];
            match self.stream.read(&mut chunk[..want]) {
                Ok(0) => return Err("server closed the connection".to_owned()),
                Ok(count) => {
                    if let Some(cipher) = self.cipher.as_mut() {
                        cipher
                            .decrypt(&mut chunk[..count])
                            .map_err(|error| format!("decryption failed: {error}"))?;
                    }
                    self.bytes_in += count as u64;
                    self.decoder.push(&chunk[..count]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    let now = Instant::now();
                    if now < self.deadline {
                        thread::sleep(Duration::from_millis(2).min(self.deadline - now));
                    }
                }
                Err(error) => return Err(format!("socket read failed: {error}")),
            }
        }
    }

    fn expect(&mut self, id: u32) -> Result<Vec<u8>, String> {
        let (received, body) = self.read_frame()?;
        if received != id {
            return Err(format!(
                "expected packet 0x{id:02x}, received 0x{received:02x}"
            ));
        }
        Ok(body)
    }

    fn set_compression(&mut self, threshold: i32) {
        self.threshold = threshold;
        self.decoder.set_compression_threshold(threshold);
    }

    fn enable_encryption(&mut self, secret: &[u8]) -> Result<(), String> {
        self.cipher = Some(CipherStream::new(secret)?);
        Ok(())
    }

    /// Sends FIN and drains buffered server frames until the deadline so a
    /// normal end of traffic does not look like a reset to the server's client
    /// task. The socket read timeout is capped by the remaining drain time, so
    /// no read can outlive the deadline.
    fn close_gracefully(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Write);
        self.deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < self.deadline {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = self.stream.set_read_timeout(Some(remaining));
            if self.read_frame().is_err() {
                break;
            }
        }
    }

    fn copy_counters(&self, outcome: &mut ClientOutcome) {
        outcome.packets_in = self.packets_in;
        outcome.packets_out = self.packets_out;
        outcome.bytes_in = self.bytes_in;
        outcome.bytes_out = self.bytes_out;
    }

    /// Reads one play frame while keeping the client alive in the verification
    /// loops: keep-alives are acknowledged and an explicit kick is an error.
    fn read_play_frame(
        &mut self,
        config: &LoadConfig,
        outcome: &mut ClientOutcome,
    ) -> Result<(u32, Vec<u8>), String> {
        let (id, body) = self.read_frame()?;
        match id {
            play::KEEP_ALIVE if config.keep_alive_responses => {
                ack_play_keepalive(self, &body, outcome)?;
            }
            play::DISCONNECT => return Err(disconnect_reason(id, &body)),
            _ => {}
        }
        Ok((id, body))
    }
}

fn handshake(host: &str, port: u16) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_varint(PROTOCOL_VERSION)
        .write_string(host)
        .write_u16(port)
        .write_varint(2);
    out.into_inner()
}

fn login_start(username: &str) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(username).write_uuid(&[0xaa; 16]);
    out.into_inner()
}

fn disconnect_reason(id: u32, body: &[u8]) -> String {
    if id == login::DISCONNECT {
        let raw = Cursor::new(body)
            .read_string()
            .unwrap_or_else(|_| "invalid login disconnect".to_owned());
        return text_component_text(&raw).unwrap_or(raw);
    }
    match Nbt::decode(body) {
        Ok(Nbt::String(text)) => text,
        Ok(other) => format!("unexpected disconnect tag: {other:?}"),
        Err(error) => format!("invalid disconnect body: {error}"),
    }
}

/// Extracts the `text` value from a 26.3 login-disconnect JSON component.
///
/// Axion writes `{"text":"..."}`; older/plain servers may send the reason
/// directly. Malformed or nested components fall back to the caller's raw text.
fn text_component_text(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut pos = skip_json_space(bytes, 0)?;
    if bytes.get(pos) != Some(&b'{') {
        return None;
    }
    pos += 1;
    loop {
        pos = skip_json_space(bytes, pos)?;
        match bytes.get(pos) {
            Some(b'}') => return None,
            Some(b',') => {
                pos += 1;
                continue;
            }
            _ => {}
        }
        let (key, after_key) = parse_json_string(bytes, pos)?;
        pos = skip_json_space(bytes, after_key)?;
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_json_space(bytes, pos + 1)?;
        if key == "text" {
            let (value, _) = parse_json_string(bytes, pos)?;
            return Some(value);
        }
        pos = skip_json_value(bytes, pos)?;
    }
}

fn skip_json_space(bytes: &[u8], mut pos: usize) -> Option<usize> {
    while bytes
        .get(pos)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        pos += 1;
    }
    Some(pos)
}

fn parse_json_string(bytes: &[u8], mut pos: usize) -> Option<(String, usize)> {
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    pos += 1;
    let mut out = Vec::new();
    while let Some(&byte) = bytes.get(pos) {
        pos += 1;
        match byte {
            b'"' => return String::from_utf8(out).ok().map(|text| (text, pos)),
            b'\\' => {
                let escaped = *bytes.get(pos)?;
                pos += 1;
                match escaped {
                    b'"' | b'\\' | b'/' => out.push(escaped),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        let mut code = parse_hex4(bytes, pos)?;
                        pos += 4;
                        if (0xd800..=0xdbff).contains(&code) {
                            if bytes.get(pos..pos + 2) != Some(&[b'\\', b'u'][..]) {
                                return None;
                            }
                            let low = parse_hex4(bytes, pos + 2)?;
                            if !(0xdc00..=0xdfff).contains(&low) {
                                return None;
                            }
                            pos += 6;
                            code = 0x1_0000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                        }
                        let ch = char::from_u32(code)?;
                        let mut buffer = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
                    }
                    _ => return None,
                }
            }
            byte if byte < 0x20 => return None,
            byte => out.push(byte),
        }
    }
    None
}

fn parse_hex4(bytes: &[u8], pos: usize) -> Option<u32> {
    let digits = bytes.get(pos..pos + 4)?;
    let mut value = 0u32;
    for &digit in digits {
        value = value << 4
            | match digit {
                b'0'..=b'9' => u32::from(digit - b'0'),
                b'a'..=b'f' => u32::from(digit - b'a') + 10,
                b'A'..=b'F' => u32::from(digit - b'A') + 10,
                _ => return None,
            };
    }
    Some(value)
}

fn skip_json_value(bytes: &[u8], mut pos: usize) -> Option<usize> {
    pos = skip_json_space(bytes, pos)?;
    match bytes.get(pos)? {
        b'"' => return parse_json_string(bytes, pos).map(|(_, next)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut quoted = false;
            let mut escaped = false;
            while let Some(&byte) = bytes.get(pos) {
                if quoted {
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        quoted = false;
                    }
                } else {
                    match byte {
                        b'"' => quoted = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            if depth == 0 {
                                return Some(pos + 1);
                            }
                        }
                        _ => {}
                    }
                }
                pos += 1;
            }
            return None;
        }
        _ => {
            while let Some(&byte) = bytes.get(pos) {
                if byte.is_ascii_whitespace() || matches!(byte, b',' | b'}' | b']') {
                    break;
                }
                pos += 1;
            }
            return Some(pos);
        }
    }
}

/// Completes login, configuration and the play join.
///
/// The returned observation keeps the first `PLAYER_INFO` body (used as the
/// two-client tab-list seed), the play-login entity id and the spawn position.
/// The ordinary traffic loop ignores the observation beyond its thread-local
/// movement base.
fn login(
    wire: &mut WireClient,
    config: &LoadConfig,
    username: &str,
    outcome: &mut ClientOutcome,
) -> Result<LoginObservation, String> {
    wire.send(HANDSHAKE, &handshake(&config.host, config.port))?;
    wire.send(login::START, &login_start(username))?;
    if config.encryption {
        let body = wire.expect(login::ENCRYPTION_BEGIN)?;
        let mut cursor = Cursor::new(&body);
        let _server_id = cursor.read_string().map_err(|error| error.to_string())?;
        let public_der = cursor
            .read_byte_array()
            .map_err(|error| error.to_string())?;
        let token = cursor
            .read_byte_array()
            .map_err(|error| error.to_string())?;
        let authenticate = cursor.read_bool().map_err(|error| error.to_string())?;
        if authenticate {
            return Err("offline server unexpectedly requested Mojang auth".to_owned());
        }
        let secret = deterministic_secret(config.seed, outcome.index);
        let mut response = Writer::new();
        response
            .write_byte_array(&encrypt_public_der(&public_der, &secret)?)
            .write_byte_array(&encrypt_public_der(&public_der, &token)?);
        wire.send(login::ENCRYPTION_BEGIN, response.as_slice())?;
        wire.enable_encryption(&secret)?;
    }

    loop {
        let (id, body) = wire.read_frame()?;
        match id {
            login::COMPRESS => {
                let threshold = Cursor::new(&body)
                    .read_varint()
                    .map_err(|error| error.to_string())?;
                wire.set_compression(threshold);
            }
            login::SUCCESS => {
                let mut cursor = Cursor::new(&body);
                let uuid = cursor.read_uuid().map_err(|error| error.to_string())?;
                if uuid != offline_uuid(username) {
                    return Err("login success returned an unexpected uuid".to_owned());
                }
                break;
            }
            login::DISCONNECT => return Err(disconnect_reason(id, &body)),
            other => return Err(format!("unexpected login packet 0x{other:02x}")),
        }
    }
    wire.send(login::ACKNOWLEDGED, &[])?;

    let mut answered_packs = false;
    loop {
        let (id, body) = wire.read_frame()?;
        match id {
            config::REGISTRY_DATA | config::FEATURE_FLAGS | config::TAGS => {}
            config::KNOWN_PACKS => {
                if !answered_packs {
                    wire.send(
                        config::SELECT_KNOWN_PACKS,
                        &axion_protocol::packets::config_select_known_packs(),
                    )?;
                    answered_packs = true;
                }
            }
            config::PING => {
                if config.keep_alive_responses {
                    ack_config_ping(wire, &body, outcome)?;
                }
            }
            config::FINISH => break,
            config::DISCONNECT => return Err(disconnect_reason(id, &body)),
            other => return Err(format!("unexpected configuration packet 0x{other:02x}")),
        }
    }
    let mut brand = Writer::new();
    brand
        .write_string("minecraft:brand")
        .write_bytes(b"vanilla");
    wire.send(CONFIG_CUSTOM_PAYLOAD, &brand.into_inner())?;
    wire.send(config::FINISH, &[])?;

    let body = wire.expect(play::LOGIN)?;
    // The vendored 26.3 `packet_login` schema declares `entityId` as a fixed
    // i32, followed by the hardcore boolean.
    let entity_id = Cursor::new(&body)
        .read_i32()
        .map_err(|error| format!("invalid play login packet: {error}"))?;
    let mut base = (0.5f64, 64.0f64, 0.5f64);
    let mut player_info = None;
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    while player_info.is_none() && Instant::now() < deadline {
        let (id, body) = wire.read_frame()?;
        match id {
            play::POSITION => base = parse_base_position(&body)?,
            play::PLAYER_INFO => player_info = Some(body),
            play::KEEP_ALIVE => {
                if config.keep_alive_responses {
                    ack_play_keepalive(wire, &body, outcome)?;
                }
            }
            play::UPDATE_TIME => observe_tick(&body, outcome),
            play::DISCONNECT => return Err(disconnect_reason(id, &body)),
            _ => {}
        }
    }
    let Some(player_info) = player_info else {
        return Err("play handshake did not reach player_info".to_owned());
    };
    wire.send(play::PLAYER_LOADED, &[])?;
    // Each client owns its thread; the movement base stays thread-local.
    BASE_POSITION.with(|cell| cell.set(base));
    Ok(LoginObservation {
        player_info,
        entity_id,
        spawn_position: base,
    })
}

thread_local! {
    static BASE_POSITION: std::cell::Cell<(f64, f64, f64)> =
        const { std::cell::Cell::new((0.5, 64.0, 0.5)) };
}

fn deterministic_secret(seed: u64, index: usize) -> [u8; 16] {
    let mut x = seed ^ (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut secret = [0u8; 16];
    for chunk in secret.chunks_mut(8) {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        chunk.copy_from_slice(&x.wrapping_mul(0x2545_4914_f6cd_d1d).to_be_bytes());
    }
    secret
}

/// Handles Axion's configuration ping (0x05) by echoing its i32 id as a pong.
fn ack_config_ping(
    wire: &mut WireClient,
    body: &[u8],
    outcome: &mut ClientOutcome,
) -> Result<(), String> {
    let id = config_ping_id(body)?;
    let mut pong = Writer::new();
    pong.write_i32(id);
    wire.send(CONFIG_PONG, &pong.into_inner())?;
    outcome.keep_alive_acks += 1;
    Ok(())
}

fn config_ping_id(body: &[u8]) -> Result<i32, String> {
    Cursor::new(body)
        .read_i32()
        .map_err(|error| format!("invalid configuration ping: {error}"))
}

fn ack_play_keepalive(
    wire: &mut WireClient,
    body: &[u8],
    outcome: &mut ClientOutcome,
) -> Result<(), String> {
    let id = Cursor::new(body)
        .read_i64()
        .map_err(|error| error.to_string())?;
    let mut ack = Writer::new();
    ack.write_i64(id);
    wire.send(play::KEEP_ALIVE_IN, &ack.into_inner())?;
    outcome.keep_alive_acks += 1;
    Ok(())
}

fn parse_base_position(body: &[u8]) -> Result<(f64, f64, f64), String> {
    let mut cursor = Cursor::new(body);
    let _teleport_id = cursor.read_varint().map_err(|error| error.to_string())?;
    let x = cursor.read_f64().map_err(|error| error.to_string())?;
    let y = cursor.read_f64().map_err(|error| error.to_string())?;
    let z = cursor.read_f64().map_err(|error| error.to_string())?;
    Ok((x, y, z))
}

fn observe_tick(body: &[u8], outcome: &mut ClientOutcome) {
    let Ok(tick) = Cursor::new(body).read_i64() else {
        return;
    };
    outcome.server_tick_first = Some(match outcome.server_tick_first {
        Some(first) => first.min(tick),
        None => tick,
    });
    outcome.server_tick_last = Some(match outcome.server_tick_last {
        Some(last) => last.max(tick),
        None => tick,
    });
}

fn chat_body(username: &str, sequence: u64) -> Vec<u8> {
    let message = format!("{username} synthetic chat {sequence}");
    let mut out = Writer::new();
    out.write_string(&message)
        .write_i64(0)
        .write_i64(0)
        .write_bool(false)
        .write_varint(0)
        .write_bytes(&[0, 0, 0])
        .write_u8(0);
    out.into_inner()
}

fn movement_body(index: usize, sequence: u64, config: &LoadConfig) -> Vec<u8> {
    let (base_x, base_y, base_z) = BASE_POSITION.with(std::cell::Cell::get);
    let phase = (config.seed.wrapping_add(index as u64) % 4096) as f64 / 4096.0;
    let angle = phase + sequence as f64 * 0.05;
    let mut out = Writer::with_capacity(32);
    out.write_f64(base_x + angle.sin() * 0.25)
        .write_f64(base_y)
        .write_f64(base_z + angle.cos() * 0.25)
        .write_u8(0);
    out.into_inner()
}

fn next_deadline(started: Instant, interval: Option<Duration>, sequence: u64) -> Option<Instant> {
    let interval = interval?;
    let offset = interval.checked_mul(u32::try_from(sequence).ok()?)?;
    started.checked_add(offset)
}

fn traffic(
    wire: &mut WireClient,
    config: &LoadConfig,
    index: usize,
    outcome: &mut ClientOutcome,
) -> Result<(), String> {
    wire.deadline = Instant::now() + Duration::from_secs(config.duration_seconds) + LOGIN_TIMEOUT;
    let started = Instant::now();
    let end = started + Duration::from_secs(config.duration_seconds);
    let chat_interval =
        (config.chat_interval_ms != 0).then(|| Duration::from_millis(config.chat_interval_ms));
    let movement_interval = (config.movement_interval_ms != 0)
        .then(|| Duration::from_millis(config.movement_interval_ms));
    let mut chat_sequence = 0u64;
    let mut move_sequence = 0u64;
    let username = config.username(index);

    while Instant::now() < end {
        let now = Instant::now();
        // Client-loop ticks are derived from elapsed time, so a slow read
        // cannot make the reported rate drift. Chat/movement deadlines are
        // derived from the sequence number for the same reason.
        let elapsed = now.saturating_duration_since(started);
        outcome.ticks = (elapsed.as_millis() / u128::from(CLIENT_TICK.as_millis())) as u64;
        if next_deadline(started, chat_interval, chat_sequence)
            .is_some_and(|deadline| now >= deadline)
        {
            wire.send(play::CHAT_MESSAGE, &chat_body(&username, chat_sequence))?;
            chat_sequence += 1;
            outcome.chat_messages += 1;
        }
        if next_deadline(started, movement_interval, move_sequence)
            .is_some_and(|deadline| now >= deadline)
        {
            wire.send(
                play::POSITION_IN,
                &movement_body(index, move_sequence, config),
            )?;
            move_sequence += 1;
            outcome.movements += 1;
        }
        let (id, body) = wire.read_frame()?;
        match id {
            play::KEEP_ALIVE => {
                if config.keep_alive_responses {
                    ack_play_keepalive(wire, &body, outcome)?;
                }
            }
            play::UPDATE_TIME => observe_tick(&body, outcome),
            play::POSITION => {
                let base = parse_base_position(&body)?;
                BASE_POSITION.with(|cell| cell.set(base));
            }
            play::DISCONNECT => return Err(disconnect_reason(id, &body)),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMOKE_CONFIG: &str = "\
schema = 1\n\
host = \"127.0.0.1\"\n\
port = 25565\n\
profile = \"smoke\"\n\
seed = 12345\n\
encryption = false\n\
metrics-prefix = \"axion loadgen\"\n\
server-metrics-port = 0\n\
report-dir = \"loadgen/results\"\n\
\n\
[smoke]\n\
clients = 4\n\
ramp-clients-per-second = 4\n\
duration-seconds = 3\n\
chat-interval-ms = 1000\n\
movement-interval-ms = 500\n\
keep-alive-responses = true\n\
username-prefix = \"LoadSmoke\"\n\
report-file = \"smoke.txt\"\n\
\n\
[acceptance]\n\
clients = 50\n\
ramp-clients-per-second = 10\n\
duration-seconds = 60\n\
chat-interval-ms = 1000\n\
movement-interval-ms = 500\n\
keep-alive-responses = true\n\
username-prefix = \"LoadAcc\"\n\
report-file = \"acceptance.txt\"\n";

    #[test]
    fn parses_both_checked_in_profiles() {
        let smoke = LoadConfig::parse(SMOKE_CONFIG, None).unwrap();
        assert_eq!(smoke.clients, 4);
        assert_eq!(smoke.duration_seconds, 3);
        assert_eq!(
            smoke.report_path(Path::new("/root")),
            Path::new("/root/loadgen/results/smoke.txt")
        );
        let acceptance = LoadConfig::parse(SMOKE_CONFIG, Some("acceptance")).unwrap();
        assert_eq!(acceptance.clients, 50);
        assert_eq!(acceptance.duration_seconds, 60);
        assert_eq!(acceptance.username(49), "LoadAcc49");
        assert_eq!(acceptance.metrics_prefix(), "axion_loadgen");
    }

    #[test]
    fn rejects_invalid_configuration() {
        assert!(LoadConfig::parse("schema = 2\n", None).is_err());
        assert!(LoadConfig::parse("port = 0\n", None).is_err());
        assert!(LoadConfig::parse("unknown = 1\n", None).is_err());
        assert!(LoadConfig::parse("[smoke]\nclients = 65\n", None).is_err());
        assert!(LoadConfig::parse("[smoke]\nchat-interval-ms = 1\n", None).is_err());
        assert!(LoadConfig::parse(SMOKE_CONFIG, Some("missing")).is_err());
        let mut config = LoadConfig::default();
        config.report_dir = PathBuf::from("../escape");
        assert!(config.validate().is_err());
    }

    #[test]
    fn report_renders_stable_metrics_and_json() {
        let mut report = LoadReport {
            config: LoadConfig::parse(SMOKE_CONFIG, None).unwrap(),
            ..LoadReport::empty()
        };
        report.connect_attempts = 4;
        report.connects = 4;
        report.logins = 4;
        report.completed = 4;
        report.ticks = 240;
        report.bytes_in = 4096;
        report.bytes_out = 2048;
        report.server_tick_first = Some(100);
        report.server_tick_last = Some(200);
        report.unexpected_disconnects = 1;
        report.disconnect_reasons.insert("eof".to_owned(), 1);
        assert!(!report.is_success());
        let text = report.to_text();
        assert!(text.contains("axion_loadgen_connects_total 4"));
        assert!(text.contains("client-ticks=240"));
        assert!(text.contains("axion_loadgen_client_ticks_total 240"));
        assert!(text.contains("axion_loadgen_server_ticks_total 101"));
        assert!(text.contains("axion_loadgen_disconnects_total{reason=\"eof\"} 1"));
        assert!(text.contains("result=FAIL"));

        report.server_metrics_error = Some("metrics endpoint unavailable".to_owned());
        let text = report.to_text();
        assert!(text.contains("server-metrics-error=metrics endpoint unavailable"));
        let json = report.to_json();
        assert!(json.contains("\"schema\":1"));
        assert!(json.contains("\"client_ticks\":240"));
        assert!(json.contains("\"server_ticks\":101"));
        assert!(json.contains("\"server_metrics_error\":\"metrics endpoint unavailable\""));
    }

    #[test]
    fn handshake_uses_configured_host() {
        let body = handshake("axion.example", 25599);
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_varint().unwrap(), PROTOCOL_VERSION);
        assert_eq!(cursor.read_string().unwrap(), "axion.example");
        assert_eq!(cursor.read_u16().unwrap(), 25599);
        assert_eq!(cursor.read_varint().unwrap(), 2);
    }

    #[test]
    fn login_disconnect_extracts_json_text_or_plain_string() {
        assert_eq!(
            text_component_text(r#"{"text":"hello \"world\"\n"}"#),
            Some("hello \"world\"\n".to_owned())
        );
        assert_eq!(
            text_component_text(r#"{"extra":[{"text":"nested"}],"text":"outer"}"#),
            Some("outer".to_owned())
        );
        assert_eq!(text_component_text("plain reason"), None);
        let mut writer = Writer::new();
        writer.write_string(r#"{"text":"connection rate limit"}"#);
        assert_eq!(
            disconnect_reason(login::DISCONNECT, writer.as_slice()),
            "connection rate limit"
        );
    }

    #[test]
    fn config_ping_id_is_not_truncated() {
        let id = -2_000_000_000i32;
        let mut ping = Writer::new();
        ping.write_i32(id);
        let echoed = config_ping_id(ping.as_slice()).unwrap();
        assert_eq!(echoed, id);
        let mut pong = Writer::new();
        pong.write_i32(echoed);
        assert_eq!(Cursor::new(pong.as_slice()).read_i32().unwrap(), id);
    }

    #[test]
    fn deterministic_secrets_and_messages_are_bounded() {
        assert_eq!(deterministic_secret(42, 3), deterministic_secret(42, 3));
        assert_ne!(deterministic_secret(42, 3), deterministic_secret(42, 4));
        let body = chat_body("LoadSmoke00", 7);
        assert_eq!(
            Cursor::new(&body).read_string().unwrap(),
            "LoadSmoke00 synthetic chat 7"
        );
        assert_eq!(bound_reason("a\tb"), "a b");
        assert!(bound_reason(&"x".repeat(200)).len() <= MAX_REASON_LEN + 3);
    }

    #[test]
    fn player_info_and_remove_bodies_decode_with_26_3_layout() {
        let first = [1u8; 16];
        let second = [2u8; 16];
        let entries = [
            axion_protocol::packets::TabEntry {
                uuid: &first,
                name: "LoadPair00",
                gamemode: 0,
                latency: 0,
            },
            axion_protocol::packets::TabEntry {
                uuid: &second,
                name: "LoadPair01",
                gamemode: 0,
                latency: 0,
            },
        ];
        let (actions, decoded) =
            decode_player_info(&axion_protocol::packets::play_player_info_add(&entries)).unwrap();
        assert_eq!(actions, 0x1d);
        assert_eq!(
            decoded,
            vec![
                TabObservation {
                    uuid: first,
                    username: "LoadPair00".to_owned(),
                },
                TabObservation {
                    uuid: second,
                    username: "LoadPair01".to_owned(),
                },
            ]
        );
        let body = axion_protocol::packets::play_player_remove(&[&second]);
        assert_eq!(decode_player_remove(&body).unwrap(), vec![second]);

        let mut truncated = axion_protocol::packets::play_player_info_add(&entries);
        truncated.pop();
        assert!(decode_player_info(&truncated).is_err());
        assert!(decode_player_remove(&[0x7f]).is_err());
        // INITIALIZE_CHAT is deliberately not guessed by this decoder.
        let mut unknown_action = vec![0x02u8, 1];
        unknown_action.extend_from_slice(&first);
        assert!(decode_player_info(&unknown_action).is_err());
    }

    #[test]
    fn sync_entity_position_and_peer_move_bodies_use_26_3_layout() {
        let sync = axion_protocol::packets::play_sync_entity_position(
            7, 1.25, 64.0, -2.5, 30.0, -10.0, true,
        );
        assert_eq!(
            decode_sync_entity_position(&sync).unwrap(),
            SyncObservation {
                entity_id: 7,
                position: (1.25, 64.0, -2.5),
                yaw: 30.0,
                pitch: -10.0,
                on_ground: true,
            }
        );
        let mut stepped = Writer::new();
        stepped.write_varint(7).write_varint(1);
        assert!(decode_sync_entity_position(stepped.as_slice()).is_err());
        let mut truncated = sync;
        truncated.pop();
        assert!(decode_sync_entity_position(&truncated).is_err());

        let body = peer_move_body((0.5, 64.0, 0.5), PEER_MOVE_OFFSET);
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_f64().unwrap(), 0.5 + PEER_MOVE_OFFSET);
        assert_eq!(cursor.read_f64().unwrap(), 64.0);
        assert_eq!(cursor.read_f64().unwrap(), 0.5);
        assert_eq!(cursor.read_u8().unwrap(), 0);
        assert!(cursor.is_empty());
        assert_eq!(
            axion_protocol::packets::parse_position(&body, false),
            Some((0.75, 64.0, 0.5, 0.0, 0.0))
        );
    }

    #[test]
    fn play_login_entity_id_is_a_fixed_i32() {
        let mut body = Writer::new();
        body.write_i32(200).write_bool(false);
        assert_eq!(body.as_slice(), &[0, 0, 0, 200, 0]);
        assert_eq!(Cursor::new(body.as_slice()).read_i32().unwrap(), 200);
    }
}
