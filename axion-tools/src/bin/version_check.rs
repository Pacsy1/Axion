//! Prints the latest Minecraft release and snapshot from Mojang's manifest.
//!
//! Usage: `version_check [--url HTTPS_URL] [--timeout-ms N]`
//! Uses only Rust and libcurl through `axion_tools::version_manifest`.

use std::process::ExitCode;

use axion_tools::version_manifest::{self, DEFAULT_MANIFEST_URL, DEFAULT_TIMEOUT_MS};

const USAGE: &str = "usage: version_check [--url HTTPS_URL] [--timeout-ms N]";

fn main() -> ExitCode {
    let mut url = DEFAULT_MANIFEST_URL.to_owned();
    let mut timeout_ms = DEFAULT_TIMEOUT_MS;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--url" => match args.next() {
                Some(value) => url = value,
                None => {
                    eprintln!("version_check: --url requires a value\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            "--timeout-ms" => match args.next() {
                Some(value) => match value.parse() {
                    Ok(value) => timeout_ms = value,
                    Err(error) => {
                        eprintln!("version_check: invalid --timeout-ms: {error}\n{USAGE}");
                        return ExitCode::from(2);
                    }
                },
                None => {
                    eprintln!("version_check: --timeout-ms requires a value\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            _ => {
                eprintln!("version_check: unknown argument `{arg}`\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }

    match version_manifest::check(&url, timeout_ms) {
        Ok(manifest) => {
            println!("{}", manifest.summary_line());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("version_check: {error}");
            ExitCode::FAILURE
        }
    }
}
