//! Dependency-free Rust tooling for Axion 26.3.
//!
//! `gen_registries` turns the vendored vanilla login capture into the compact
//! registry blob embedded by `axion-protocol`; `smoke_test` drives a built
//! server binary over the real wire format. Both use only the standard
//! library and existing workspace crates, with no crates.io dependencies.

/// Byte-for-byte regeneration of the committed 26.3 registry blob.
pub mod generate;
/// Small order-preserving JSON reader used by the registry generator.
pub mod json;
/// Client-side RSA helper for the encrypted smoke-test handshake.
pub mod rsa;
