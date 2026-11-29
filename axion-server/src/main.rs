//! Axion server binary for Minecraft Java 26.3.

use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use axion_core::{atomic_write, Server, ServerConfig, StartupError, EXIT_CONFIG, EXIT_IO};

const VERSION: &str = env!("CARGO_PKG_VERSION");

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

    let (mut config, warnings) = match load_config(&options.config) {
        Ok(config) => config,
        Err(exit_code) => return exit_code,
    };
    if !options.config.exists() {
        if let Err(error) = write_default_config(&options.config) {
            eprintln!(
                "warning: could not write {}: {error}",
                options.config.display()
            );
        }
    }
    if config.online_mode && !config.encryption {
        eprintln!("note: online mode requires encryption; enabling encrypted login");
        config.encryption = true;
    }
    for warning in warnings {
        eprintln!("warning: {warning}");
    }

    let mut server = Server::new(config);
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
                    println!("Axion {VERSION} (Minecraft Java 26.3, protocol 777)");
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
        "Axion {VERSION} — fast, lightweight Minecraft Java 26.3 server\n\
         \n\
         Usage: axion [OPTIONS] [CONFIG]\n\
         \n\
         Options:\n\
           -c, --config <PATH>  Configuration file (default: server.toml)\n\
           -h, --help           Print this help\n\
           -V, --version        Print version information\n\
         \n\
         Commands: help, stop, tps, say, list (also as chat slash-commands).\n\
          SIGINT/SIGTERM stop gracefully; a second signal forces exit."
    );
}

fn default_config_text() -> &'static str {
    concat!(
        "# Axion server configuration\n",
        "# key = value (strings may be quoted)\n",
        "config-version = 1\n",
        "bind = 0.0.0.0\n",
        "port = 25565\n",
        "motd = \"Axion 26.3 - fast, lightweight, extensible\"\n",
        "max-players = 20\n",
        "view-distance = 8\n",
        "simulation-distance = 8\n",
        "spawn-chunk-radius = 2\n",
        "plugins-dir = plugins\n",
        "online-mode = false\n",
        "encryption = false\n",
        "compression-threshold = 256\n",
        "autosave-ticks = 6000\n",
        "save-on-stop = true\n",
        "backup-keep = 3\n",
    )
}

fn write_default_config(path: &PathBuf) -> std::io::Result<()> {
    atomic_write(path, default_config_text().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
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
    fn startup_error_maps_to_a_stable_exit_code() {
        let error = StartupError::plugin(&["plugins/bad.so: incompatible".to_owned()]);
        assert_eq!(error.code, axion_core::EXIT_PLUGIN);
        let _ = startup_exit_code(&error);
    }

    #[test]
    fn default_config_is_strictly_valid() {
        let (config, warnings) = ServerConfig::parse_strict(default_config_text())
            .expect("generated config must pass strict validation");
        assert!(warnings.is_empty());
        assert_eq!(config.config_version, 1);
        assert_eq!(config.compression_threshold, 256);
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
