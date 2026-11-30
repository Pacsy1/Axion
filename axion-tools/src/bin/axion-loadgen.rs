//! CLI for the dependency-free synthetic client load generator.
//!
//! The workload, ramp rate, chat/movement intervals and report paths come from
//! a checked-in configuration so results are reproducible. The `smoke` profile
//! is short enough for routine validation; `acceptance` runs 50 clients for 60
//! seconds each. No external network services or third-party crates are used.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use axion_tools::loadgen::{self, LoadConfig};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

fn print_help() {
    println!(
        "axion-loadgen - reproducible synthetic clients for Axion 26.3\n\
         \n\
         Usage:\n\
         \x20 cargo run --release -p axion-tools --bin axion-loadgen -- [OPTIONS]\n\
         \n\
         Options:\n\
         \x20 --config PATH       Load configuration (default: axion-tools/configs/loadgen.toml)\n\
         \x20 --profile NAME      Profile inside the config: smoke (default) or acceptance\n\
         \x20 --report PATH       Override the configured report path (relative to the workspace root)\n\
         \x20 -h, --help          Show this help\n\
         \n\
         Profiles:\n\
         \x20 smoke       4 clients, 4/s ramp, 3 s of traffic per client\n\
         \x20 acceptance  50 clients, 10/s ramp, 60 s of traffic per client\n\
         \n\
         The target server must already be listening; see axion-tools/configs/loadgen-server.toml.\
         \nEach client performs handshake, login, configuration, play join, chat/movement and\
         \nkeep-alive acknowledgement with axion-protocol framing. Reports are written as\
         \ntext and JSON and include a Prometheus-style block compatible with TODO §10."
    );
}

#[derive(Default)]
struct Options {
    config: Option<PathBuf>,
    profile: Option<String>,
    report: Option<PathBuf>,
}

fn parse_args() -> Result<Option<Options>, String> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--config" | "--profile" | "--report" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                match arg.as_str() {
                    "--config" => options.config = Some(PathBuf::from(value)),
                    "--profile" => options.profile = Some(value),
                    _ => options.report = Some(PathBuf::from(value)),
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(Some(options))
}

fn run() -> Result<(), String> {
    let Some(options) = parse_args()? else {
        print_help();
        return Ok(());
    };
    let root = workspace_root();
    let config_path = options
        .config
        .map(|path| root.join(path))
        .unwrap_or_else(|| root.join("axion-tools/configs/loadgen.toml"));
    let text = std::fs::read_to_string(&config_path)
        .map_err(|error| format!("could not read {}: {error}", config_path.display()))?;
    let config = LoadConfig::parse(&text, options.profile.as_deref())?;
    let report = loadgen::run(&config)?;
    let report_path = match options.report {
        Some(path) => root.join(path),
        None => config.report_path(&root),
    };
    for path in report.write(&report_path)? {
        println!("axion-loadgen: wrote {}", path.display());
    }
    print!("{}", report.to_text());
    if report.is_success() {
        Ok(())
    } else {
        Err(format!(
            "load run failed: {} unexpected disconnect(s), {} connect failure(s)",
            report.unexpected_disconnects, report.connect_failures
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("axion-loadgen: {error}");
            ExitCode::FAILURE
        }
    }
}
