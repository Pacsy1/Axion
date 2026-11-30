//! Dependency-free Rust tooling for Axion 26.3.
//!
//! `gen_registries` turns the vendored vanilla login capture into the compact
//! registry blob embedded by `axion-protocol`; `packet_ids` checks the crate's
//! packet constants against the vendored protocol JSON; `smoke_test` drives a
//! built server binary over the real wire format; `axion-release` produces
//! changelogs, SHA-256 checksums and release-layout checks. All use only the
//! standard library and existing workspace crates, with no crates.io
//! dependencies.

/// Conventional Commit changelog generation for `axion-release`.
pub mod changelog;
/// Byte-for-byte regeneration of the committed 26.3 registry blob.
pub mod generate;
/// Small order-preserving JSON reader used by the registry generator.
pub mod json;
/// Synthetic multi-client load generator driven by a checked-in configuration.
pub mod loadgen;
/// Verification of protocol packet ids against the vendored 26.3 JSON.
pub mod packet_ids;
/// Release manifest and layout verification helpers.
pub mod release;
/// Client-side RSA helper for the encrypted smoke-test handshake.
pub mod rsa;
/// Dependency-free SHA-256 used for release checksums.
pub mod sha256;
/// Mojang version-manifest checker using direct libcurl FFI.
pub mod version_manifest;
