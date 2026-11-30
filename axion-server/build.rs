//! Embed the compiler version used to build the server binary.
//!
//! No external crates are used. Operators may override detection by setting
//! `AXION_RUSTC_VERSION`, which is useful for reproducible builds produced by
//! a wrapper toolchain.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=AXION_RUSTC_VERSION");
    println!("cargo:rerun-if-env-changed=RUSTC");

    let version = std::env::var("AXION_RUSTC_VERSION")
        .ok()
        .or_else(|| {
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            Command::new(rustc)
                .arg("--version")
                .output()
                .ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })
        .map(|version| version.trim().replace(['\r', '\n'], " "))
        .filter(|version| !version.is_empty() && version != "unknown")
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=AXION_RUSTC_VERSION={version}");
}
