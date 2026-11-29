//! Regenerate or verify the compact 26.3 registry blob from the vendored JSON.
//!
//! Usage:
//!   cargo run -p axion-tools --bin gen_registries -- [--source PATH] [--output PATH]
//!   cargo run -p axion-tools --bin gen_registries -- --check

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use axion_tools::generate::{generate, Stats, DEFAULT_OUTPUT, DEFAULT_SOURCE};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

fn usage() {
    println!(
        "gen_registries [--source PATH] [--output PATH] [--check]\n\n\
         Defaults:\n  source: {DEFAULT_SOURCE}\n  output: {DEFAULT_OUTPUT}\n\n\
         --check regenerates into a temporary file and compares bytes with output."
    );
}

fn run() -> Result<(), String> {
    let root = workspace_root();
    let mut source = root.join(DEFAULT_SOURCE);
    let mut output = root.join(DEFAULT_OUTPUT);
    let mut check = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                source = PathBuf::from(args.next().ok_or("--source needs a path")?);
            }
            "--output" => {
                output = PathBuf::from(args.next().ok_or("--output needs a path")?);
            }
            "--check" => check = true,
            "-h" | "--help" => {
                usage();
                return Ok(());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if check {
        let temporary =
            env::temp_dir().join(format!("axion-registries-{}.bin", std::process::id()));
        let stats: Stats = generate(&source, &temporary)?;
        let expected = fs::read(&output)
            .map_err(|error| format!("could not read {}: {error}", output.display()))?;
        let actual = fs::read(&temporary)
            .map_err(|error| format!("could not read {}: {error}", temporary.display()))?;
        let _ = fs::remove_file(&temporary);
        if expected != actual {
            let offset = expected
                .iter()
                .zip(actual.iter())
                .position(|(left, right)| left != right)
                .unwrap_or(expected.len().min(actual.len()));
            return Err(format!(
                "regenerated blob differs from {} at byte {offset} ({} vs {} bytes)",
                output.display(),
                expected.len(),
                actual.len()
            ));
        }
        println!(
            "{} verified: {} bytes, {} registries, {} entries (byte-for-byte match)",
            output.display(),
            stats.bytes,
            stats.registries,
            stats.entries
        );
    } else {
        let stats = generate(&source, &output)?;
        println!(
            "wrote {} ({} bytes, {} registries, {} entries)",
            output.display(),
            stats.bytes,
            stats.registries,
            stats.entries
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gen_registries: {error}");
            ExitCode::FAILURE
        }
    }
}
