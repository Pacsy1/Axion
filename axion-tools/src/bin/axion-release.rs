//! Small Rust release helper: changelog, SHA-256 checksums and layout checks.
//!
//! Usage:
//!   cargo run -p axion-tools --bin axion-release -- changelog [--from REF] [--output PATH]
//!   cargo run -p axion-tools --bin axion-release -- checksum [FILE ...] [--output PATH]
//!   cargo run -p axion-tools --bin axion-release -- verify [--manifest PATH]
//!
//! All commands accept `--root PATH` to work on a packaged release tree. No
//! crates.io dependencies or scripting languages are used.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use axion_tools::{changelog, release};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

fn usage() -> String {
    format!(
        "axion-release <command> [options]\n\n\
         commands:\n  \
           changelog  [--from REF] [--output PATH]  group Conventional Commits since a ref/tag\n  \
           checksum   [FILE ...] [--output PATH]    emit SHA256SUMS lines\n  \
           verify     [--manifest PATH]             check release files and manifest\n\n\
         all commands: [--root PATH]\n\n\
         defaults:\n  \
           changelog: latest tag (or all commits) to HEAD\n  \
           checksum:  required release files plus target/release/axion when built\n  \
           verify:    built-in required-path manifest"
    )
}

fn write_or_print(text: &str, output: Option<&PathBuf>) -> Result<(), String> {
    match output {
        Some(path) => {
            fs::write(path, text)
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
            println!("wrote {}", path.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn take_value(args: &mut impl Iterator<Item = String>, option: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{option} needs a value"))
}

fn changelog_command(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut root = workspace_root();
    let mut from = None;
    let mut output = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = PathBuf::from(take_value(&mut args, "--root")?),
            "--from" => from = Some(take_value(&mut args, "--from")?),
            "--output" => output = Some(PathBuf::from(take_value(&mut args, "--output")?)),
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown changelog option: {other}")),
        }
    }

    let subjects = changelog::collect_subjects(&root, from.as_deref())?;
    let groups = changelog::group_subjects(subjects.iter().map(String::as_str));
    write_or_print(&changelog::render(&groups), output.as_ref())
}

fn checksum_command(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut root = workspace_root();
    let mut output = None;
    let mut files = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = PathBuf::from(take_value(&mut args, "--root")?),
            "--output" => output = Some(PathBuf::from(take_value(&mut args, "--output")?)),
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown checksum option: {other}"));
            }
            other => files.push(PathBuf::from(other)),
        }
    }

    if files.is_empty() {
        files = release::default_checksum_files(&root);
    }
    let sums = release::checksum_lines(&root, &files)?;
    write_or_print(&sums, output.as_ref())
}

fn verify_command(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut root = workspace_root();
    let mut manifest_path = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = PathBuf::from(take_value(&mut args, "--root")?),
            "--manifest" => {
                manifest_path = Some(PathBuf::from(take_value(&mut args, "--manifest")?));
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(format!("unknown verify option: {other}")),
        }
    }

    let entries = match manifest_path {
        Some(path) => release::read_manifest(&path)?,
        None => release::default_manifest(&root),
    };
    let problems = release::verify_layout(&root, &entries)?;
    if problems.is_empty() {
        println!(
            "release layout verified: {} required files, {} required directories, {} manifest entries",
            release::REQUIRED_FILES.len(),
            release::REQUIRED_DIRS.len(),
            entries.len()
        );
        Ok(())
    } else {
        Err(format!(
            "release verification failed ({} problem{}):\n- {}",
            problems.len(),
            if problems.len() == 1 { "" } else { "s" },
            problems.join("\n- ")
        ))
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        return Err(usage());
    };
    match command.as_str() {
        "changelog" => changelog_command(args),
        "checksum" => checksum_command(args),
        "verify" => verify_command(args),
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown command: {other}\n{}", usage())),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("axion-release: {error}");
            ExitCode::FAILURE
        }
    }
}
