//! Axion server binary for Minecraft Java 26.3.

use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use axion_core::{Server, ServerConfig, StartupError, EXIT_IO};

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

    let (mut config, warnings) = ServerConfig::load(&options.config);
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

fn write_default_config(path: &PathBuf) -> std::io::Result<()> {
    std::fs::write(
        path,
        concat!(
            "# Axion server configuration\n",
            "# key = value (strings may be quoted)\n",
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
        ),
    )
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
}
