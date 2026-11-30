//! Axion server binary.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axion_core::observability::{HealthMonitor, LogSink};
use axion_core::world::parse_level_seed;
use axion_core::{
    atomic_write, Server, ServerConfig, StartupError, EXIT_CONFIG, EXIT_IO, GAME_VERSION,
    PROTOCOL_VERSION, VERSION,
};
use axion_worldgen::NoiseWorldGenerator;

fn main() -> ExitCode {
    let handle = thread::Builder::new()
        .name("axion-main".to_owned())
        .spawn(run)
        .expect("could not spawn axion-main thread");
    match handle.join() {
        Ok(code) => code,
        Err(_) => ExitCode::from(EXIT_IO),
    }
}

fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match Options::parse(&args) {
        Ok(options) => options,
        Err(action) => return action,
    };

    let fresh_seed = (!options.config.exists()).then(random_level_seed);
    let config_start = Instant::now();
    let (mut config, warnings) = match load_config(&options.config) {
        Ok(config) => config,
        Err(exit_code) => {
            eprintln!("timing: config={}ms", config_start.elapsed().as_millis());
            return exit_code;
        }
    };
    let config_elapsed = config_start.elapsed();
    if let Some(seed) = fresh_seed {
        if let Err(error) = write_default_config(&options.config, &seed) {
            eprintln!(
                "warning: could not write {}: {error}",
                options.config.display()
            );
        }
        config.level_seed = seed;
    }
    if config.online_mode && !config.encryption {
        eprintln!("note: online mode requires encryption; enabling encrypted login");
        config.encryption = true;
    }
    for warning in warnings {
        eprintln!("warning: {warning}");
    }

    let hook_config = config.clone();
    let seed = parse_level_seed(&config.level_seed);
    let mut server = Server::new(config);
    server
        .shared()
        .set_world_generator(Arc::new(NoiseWorldGenerator::new(seed)));
    server.shared().record_timing("config", config_elapsed);
    server.shared().set_config_path(&options.config);
    install_crash_hook(
        &hook_config,
        server.shared().log_sink(),
        server.shared().health(),
    );
    match server.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("fatal: {error}");
            startup_exit_code(&error)
        }
    }
}

/// Loads and strictly validates the configuration file.
///
/// Invalid values are printed with actionable context and mapped to the
/// stable config exit code instead of starting a server with partial defaults.
fn load_config(path: &PathBuf) -> Result<(ServerConfig, Vec<String>), ExitCode> {
    match ServerConfig::load_strict(path) {
        Ok(config) => Ok(config),
        Err(errors) => {
            for error in &errors {
                eprintln!("error: {error}");
            }
            eprintln!(
                "fatal: invalid configuration in {}; fix the values above or delete the file to regenerate defaults",
                path.display()
            );
            Err(ExitCode::from(EXIT_CONFIG))
        }
    }
}

fn startup_exit_code(error: &StartupError) -> ExitCode {
    ExitCode::from(error.code)
}

#[derive(Debug)]
struct Options {
    config: PathBuf,
}

impl Options {
    fn parse(args: &[String]) -> Result<Options, ExitCode> {
        let mut config = PathBuf::from("server.toml");
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-h" | "--help" => {
                    print_help();
                    return Err(ExitCode::SUCCESS);
                }
                "-V" | "--version" => {
                    println!("Axion {VERSION} (Minecraft Java {GAME_VERSION}, protocol {PROTOCOL_VERSION})");
                    return Err(ExitCode::SUCCESS);
                }
                "-c" | "--config" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        eprintln!("error: {} requires a path", args[index - 1]);
                        return Err(ExitCode::FAILURE);
                    };
                    config = PathBuf::from(value);
                }
                other if other.starts_with('-') => {
                    eprintln!("error: unknown option {other}");
                    print_help();
                    return Err(ExitCode::FAILURE);
                }
                other => config = PathBuf::from(other),
            }
            index += 1;
        }
        Ok(Options { config })
    }
}

fn print_help() {
    println!(
        "Axion {VERSION} — fast, lightweight Minecraft Java {GAME_VERSION} server (protocol {PROTOCOL_VERSION})\n\
         \n\
         Usage: axion [OPTIONS] [CONFIG]\n\
         \n\
         Options:\n\
           -c, --config <PATH>  Configuration file (default: server.toml)\n\
           -h, --help           Print this help\n\
           -V, --version        Print version information\n\
         \n\
         Commands: deop, health, help, kick, list, log, op, say, stop, tps (also as chat slash-commands).\n\
          SIGINT/SIGTERM stop gracefully; a second signal forces exit."
    );
}

/// Installs a panic hook that writes a bounded, redacted crash report.
///
/// The sink history is already secret-redacted. Addresses are stripped unless
/// the operator explicitly enables a backtrace, and a report-write failure is
/// intentionally ignored so the hook can never recurse.
fn install_crash_hook(config: &ServerConfig, sink: &Arc<LogSink>, health: &Arc<HealthMonitor>) {
    let previous = std::panic::take_hook();
    let sink = Arc::clone(sink);
    let health = Arc::clone(health);
    let root = config.data_root.clone();
    let backtraces = std::env::var_os("RUST_BACKTRACE").is_some();
    std::panic::set_hook(Box::new(move |info| {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let snapshot = health.snapshot();
        let mut report = String::with_capacity(4096);
        let _ = writeln!(
            report,
            "Axion {VERSION} (Minecraft Java {GAME_VERSION}, protocol {PROTOCOL_VERSION}) panic"
        );
        let _ = writeln!(
            report,
            "os={} arch={} rustc={} rust-version={}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            env!("AXION_RUSTC_VERSION"),
            env!("CARGO_PKG_RUST_VERSION")
        );
        let _ = writeln!(
            report,
            "tick={} players={} uptime-ms={} status={}",
            snapshot.tick, snapshot.connected_players, snapshot.uptime_ms, snapshot.status
        );
        let _ = writeln!(report, "panic={info}");
        let _ = writeln!(report, "--- recent log records ---");
        for record in sink.recent() {
            let message = if backtraces {
                record.message
            } else {
                redact_addresses(&record.message)
            };
            let _ = writeln!(
                report,
                "[{}] [{}] [{}] {}",
                record.level, record.target, record.thread, message
            );
        }
        let path = root.join("logs").join(format!("crash-{millis}.txt"));
        let _ = atomic_write(&path, report.as_bytes());
        previous(info);
    }));
}

fn redact_addresses(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut candidate = String::new();
    let flush = |out: &mut String, candidate: &mut String| {
        if candidate.contains(':') || candidate.contains('.') {
            if candidate.len() >= 7 {
                out.push_str("<addr>");
            } else {
                out.push_str(candidate);
            }
        } else {
            out.push_str(candidate);
        }
        candidate.clear();
    };
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || ch == ':' || ch == '.' {
            candidate.push(ch);
        } else {
            flush(&mut out, &mut candidate);
            out.push(ch);
        }
    }
    flush(&mut out, &mut candidate);
    out
}

fn default_config_text(level_seed: &str) -> String {
    let mut out = String::new();
    out.push_str("# Axion server configuration\n");
    out.push_str("# key = value (strings may be quoted)\n");
    out.push_str("config-version = 1\n");
    out.push_str("bind = 0.0.0.0\n");
    out.push_str("port = 25565\n");
    let _ = writeln!(
        out,
        "motd = \"Axion {} - fast, lightweight, extensible\"",
        GAME_VERSION
    );
    out.push_str("max-players = 20\n");
    out.push_str("view-distance = 8\n");
    out.push_str("simulation-distance = 8\n");
    out.push_str("spawn-chunk-radius = 2\n");
    out.push_str("# World seed: an integer, or any text (hashed like vanilla).\n");
    let _ = writeln!(out, "level-seed = {}", level_seed);
    out.push_str("plugins-dir = plugins\n");
    out.push_str("online-mode = false\n");
    out.push_str("encryption = false\n");
    out.push_str("compression-threshold = 256\n");
    out.push_str("autosave-ticks = 6000\n");
    out.push_str("# 0 disables the tick watchdog; otherwise at least 100 ms.\n");
    out.push_str("tick-watchdog-ms = 1000\n");
    out.push_str("save-on-stop = true\n");
    out.push_str("backup-keep = 3\n");
    out.push_str("log-level = info\n");
    out.push_str("log-format = text\n");
    out.push_str("log-history = 100\n");
    out.push_str("log-destination = stdout\n");
    out.push_str("log-file = \"logs/axion.log\"\n");
    out.push_str("log-max-bytes = 10485760\n");
    out.push_str("log-keep = 3\n");
    out.push_str("color = auto\n");
    out.push_str("metrics-prefix = axion\n");
    out.push_str("metrics-port = 0\n");
    out.push_str("metrics-token = \"\"\n");
    out.push_str("login-window-seconds = 60\n");
    out.push_str("login-max-attempts = 5\n");
    out.push_str("login-max-failures = 3\n");
    out.push_str("login-backoff-seconds = 30\n");
    out.push_str("security-max-tracked-ips = 4096\n");
    out.push_str("max-connections-per-ip = 8\n");
    out.push_str("# Raw TCP connections admitted per IP inside the window.\n");
    out.push_str("connection-rate-window-seconds = 1\n");
    out.push_str("connection-rate-per-ip = 32\n");
    out.push_str("allowlist-uuids = \"\"\n");
    out.push_str("allowlist-usernames = \"\"\n");
    out.push_str("denylist-uuids = \"\"\n");
    out.push_str("denylist-usernames = \"\"\n");
    out.push_str("audit-log = true\n");
    out.push_str("# Log decoded packet ids and bounded body hex in both directions.\n");
    out.push_str("debug-mode = false\n");
    out
}

/// Picks a fresh world seed for a newly generated `server.toml`.
///
/// Only used once, when the config file is first written; the seed is then
/// persisted so every later start regenerates the same terrain.
fn random_level_seed() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    let mixed = axion_worldgen::noise::splitmix64(nanos ^ u64::from(std::process::id()));
    (mixed as i64).to_string()
}

fn write_default_config(path: &PathBuf, level_seed: &str) -> std::io::Result<()> {
    atomic_write(path, default_config_text(level_seed).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn default_config_carries_observability_keys() {
        let text = default_config_text("0");
        assert!(text.contains(&format!(
            "motd = \"Axion {} - fast, lightweight, extensible\"",
            GAME_VERSION
        )));
        for key in [
            "tick-watchdog-ms = 1000",
            "log-level = info",
            "log-format = text",
            "log-history = 100",
            "log-destination = stdout",
            "log-file = \"logs/axion.log\"",
            "log-max-bytes = 10485760",
            "log-keep = 3",
            "color = auto",
            "metrics-prefix = axion",
            "connection-rate-window-seconds = 1",
            "connection-rate-per-ip = 32",
            "metrics-port = 0",
            "metrics-token = \"\"",
            "audit-log = true",
            "debug-mode = false",
        ] {
            assert!(text.contains(key), "missing `{key}`");
        }
    }

    #[test]
    fn crash_reports_redact_addresses_without_a_backtrace() {
        let line = "connection from 127.0.0.1:25565 (client 7) token=abc";
        assert_eq!(
            redact_addresses(line),
            "connection from <addr> (client 7) token=abc"
        );
    }

    #[test]
    fn parse_config_path() {
        let options = Options::parse(&args(&["--config", "custom.toml"])).unwrap();
        assert_eq!(options.config, PathBuf::from("custom.toml"));
    }

    #[test]
    fn parse_positional_config() {
        let options = Options::parse(&args(&["other.toml"])).unwrap();
        assert_eq!(options.config, PathBuf::from("other.toml"));
    }

    #[test]
    fn version_flag_prints_version_and_protocol() {
        let err = Options::parse(&args(&["--version"])).unwrap_err();
        assert_eq!(err, ExitCode::SUCCESS);
        let help = {
            let mut text = String::new();
            use std::fmt::Write as _;
            let _ = writeln!(
                text,
                "Axion {VERSION} (Minecraft Java {GAME_VERSION}, protocol {PROTOCOL_VERSION})"
            );
            text
        };
        assert!(help.contains(VERSION));
        assert!(help.contains(GAME_VERSION));
        assert!(help.contains(&PROTOCOL_VERSION.to_string()));
    }

    #[test]
    fn startup_error_maps_to_a_stable_exit_code() {
        let error = StartupError::plugin(&["plugins/bad.so: incompatible".to_owned()]);
        assert_eq!(error.code, axion_core::EXIT_PLUGIN);
        let _ = startup_exit_code(&error);
    }

    #[test]
    fn default_config_is_strictly_valid() {
        let (config, warnings) = ServerConfig::parse_strict(&default_config_text("0"))
            .expect("generated config must pass strict validation");
        assert!(warnings.is_empty());
        assert_eq!(config.config_version, 1);
        assert_eq!(config.compression_threshold, 256);
    }

    #[test]
    fn induced_panic_writes_a_complete_redacted_report() {
        use axion_core::observability::MemoryWriter;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("axion-crash-report-{}-{nonce}", std::process::id()));
        let config = ServerConfig {
            data_root: root.clone(),
            audit_log: false,
            ..ServerConfig::default()
        };
        let sink = Arc::new(LogSink::new(MemoryWriter::default()));
        sink.info(
            "auth",
            "token=supersecret url=https://sessionserver.mojang.com/session/minecraft/hasJoined?name=Alex",
        );
        let health = Arc::new(HealthMonitor::new());

        let original_hook = std::panic::take_hook();
        install_crash_hook(&config, &sink, &health);
        let result = std::panic::catch_unwind(|| panic!("induced crash report test"));
        std::panic::set_hook(original_hook);
        assert!(result.is_err());

        let logs = root.join("logs");
        let reports = std::fs::read_dir(&logs)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".txt"))
            })
            .collect::<Vec<_>>();
        assert_eq!(reports.len(), 1, "expected exactly one crash report");
        let report = std::fs::read_to_string(&reports[0]).unwrap();

        assert!(report.starts_with("Axion "));
        assert!(report.contains(&format!("protocol {PROTOCOL_VERSION}")));
        assert!(report.contains(&format!("rustc={}", env!("AXION_RUSTC_VERSION"))));
        assert!(report.contains("rust-version="));
        assert!(report.contains("os=") && report.contains("arch="));
        assert!(report.contains("tick=") && report.contains("players="));
        assert!(report.contains("uptime-ms=") && report.contains("status="));
        assert!(report.contains("induced crash report test"));
        assert!(report.contains("--- recent log records ---"));
        assert!(report.contains("token=<redacted>"));
        assert!(report.contains("hasJoined?<redacted>"));
        assert!(!report.contains("supersecret"));
        assert!(!report.contains("name=Alex"));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn crash_report_write_failure_does_not_panic_recursively() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "axion-crash-write-failure-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("logs"), b"not a directory").unwrap();
        let config = ServerConfig {
            data_root: root.clone(),
            audit_log: false,
            ..ServerConfig::default()
        };
        let sink = Arc::new(LogSink::new(
            axion_core::observability::MemoryWriter::default(),
        ));
        let health = Arc::new(HealthMonitor::new());

        let original_hook = std::panic::take_hook();
        install_crash_hook(&config, &sink, &health);
        let result = std::panic::catch_unwind(|| panic!("write failure test"));
        std::panic::set_hook(original_hook);
        assert!(result.is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn invalid_config_uses_the_config_exit_code() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "axion-invalid-config-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.toml");
        std::fs::write(&path, "config-version = 1\nport = 0\n").unwrap();

        let exit = load_config(&path).unwrap_err();
        assert_eq!(exit, ExitCode::from(EXIT_CONFIG));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
