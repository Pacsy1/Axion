//! Verify every `axion-protocol` packet id against `data/26.3/protocol.json`.
//!
//! Usage:
//!   cargo run -p axion-tools --bin packet_ids -- [--source PATH]
//!
//! The command exits non-zero and prints one line per drifted constant when a
//! packet id or packet name no longer matches the vendored protocol document.

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use axion_tools::packet_ids::{verify_file, DEFAULT_SOURCE};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

fn usage() {
    println!("packet_ids [--source PATH]\n\nDefault source: {DEFAULT_SOURCE}");
}

fn run() -> Result<(), String> {
    let mut source = workspace_root().join(DEFAULT_SOURCE);
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                source = PathBuf::from(args.next().ok_or("--source needs a path")?);
            }
            "-h" | "--help" => {
                usage();
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let diffs = verify_file(&source)?;
    if diffs.is_empty() {
        println!(
            "{} verified: all {} packet id constants match protocol.json",
            source.display(),
            axion_protocol::packets::PACKET_ID_MAPPINGS.len()
        );
        Ok(())
    } else {
        Err(format!(
            "packet id drift in {} ({} mismatch{}):\n{}",
            source.display(),
            diffs.len(),
            if diffs.len() == 1 { "" } else { "es" },
            diffs.join("\n")
        ))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("packet_ids: {error}");
            ExitCode::FAILURE
        }
    }
}
