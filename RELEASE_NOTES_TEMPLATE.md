# Axion [VERSION] ([DATE])

> Copy this file for each release, replace bracketed fields, and remove sections or bullets that
> do not apply. State the supported client target explicitly; do not advertise another protocol
> version as supported. Keep the Rust/low-level C-only policy: no crates.io dependencies and no
> interpreted project tooling in the build or verification steps.

## Summary

- [One or two sentences on what changed and who should upgrade.]
- [Link to the changelog excerpt or tag, if applicable.]

## Protocol version

- Supported client: Minecraft Java **[26.3]**, protocol **[777]** (unchanged / changed from [OLD]).
- Data snapshots under `data/26.3/`: [protocol.json / loginPacket.json; state source and capture date].
- Packet ids: [N] constants checked against `data/26.3/protocol.json` with `packet_ids`.
- Registry blob: `axion-protocol/data/registries-26.3.bin`, [N] bytes, [N] registries, [N] entries;
  `gen_registries --check` result: [pass].
- Wire-format changes: [none / list packet ids, field order, VarInt vs fixed-width, NBT changes].
- Client-visible disconnect reasons changed: [none / list exact strings].
- Verification: `gen_registries --check`, `packet_ids`, and the Rust smoke test all pass. See
  [COMPATIBILITY.md](COMPATIBILITY.md) for the full upgrade checklist when the protocol target moves.

## Security / auth changes

- RSA handshake: [unchanged / 1024-bit key generation or PKCS#1 v1.5 handling change].
- Session ciphers: [unchanged / AES-128-CFB8 inbound/outbound state or zero-IV handling change].
- Server hash: [unchanged / SHA-1 server-id hash input or encoding change].
- Mojang verification: [unchanged / endpoint, TLS verification, timeouts, profile properties,
  `retry_after_message` or login throttling changes]. Online mode contacts Mojang; no player
  credentials are sent to this repository. See [SECURITY.md](SECURITY.md).
- Log redaction / audit trail: [none / describe changes]. Confirm that no token-like value, RSA
  private key, shared secret or `hasJoined` query string appears in logs or crash reports.
- Known security-relevant limitations carried forward: offline mode does not verify identity;
  v1 plugins are trusted in-process code; signed chat is not implemented.

## Configuration changes

| Key | Before | After / default | Migration impact |
| --- | --- | --- | --- |
| `[key]` | `[value]` | `[value]` | [restart required / reloadable / no action] |

- `online-mode = true` forces `encryption = true`; `compression-threshold = -1` disables
  compression; the default threshold is `256`.
- Strict validation ranges and `config-version` migrations: [none / list changed keys and ranges].
- Unknown-key warnings: [none / list]. Generated `server.toml` template changes: [none / list].
- Reload behavior: [none / list restart-required keys]. Configuration reference is in
  [README.md](README.md); field semantics are in generated Rustdoc.

## Breaking ABI changes

- Plugin ABI version: [1, unchanged / new version]. C ABI v1 is frozen; do not reorder, remove or
  resize a v1 field. See [CONTRIBUTING.md](CONTRIBUTING.md) and [PLUGINS.md](PLUGINS.md).
- Struct layout / size or offset changes: [none / list each type and old → new size].
- Event ids, packet-kind constants or status codes changed: [none / list].
- Host table or `get_api` interfaces: [none / added `axion.[name].v[version]` / removed interface].
- Lifecycle changes: [none / describe `on_load`, `on_enable`, `on_disable`, `on_unload` behavior].
- Plugin migration steps: [rebuild against this release / no action]. ABI layout and constant tests
  in `cargo test --workspace` must pass.

## System library requirements

| Link name | Library | Example development packages | Used for |
| --- | --- | --- | --- |
| `z` | zlib (`libz`) | `zlib1g-dev` / `zlib-devel` | packet compression |
| `crypto` | OpenSSL `libcrypto` | `libssl-dev` / `openssl-devel` | RSA, AES-128-CFB8, SHA-1 |
| `curl` | libcurl | `libcurl4-openssl-dev` / `libcurl-devel` | Mojang session check |
| `dl` | libdl (glibc on current Linux) | `libc6-dev` / `glibc-devel` | Linux `dlopen` plugins |

- Rust toolchain: **1.100+**. Linux is required for dynamic plugin loading; the test suite is
  otherwise portable.
- Requirements change since the previous release: [none / list added, removed or version-pinned
  libraries]. `ldd axion` should show only the expected libc/libz/libcurl/libcrypto/libdl set.
- Dependency policy: no crates.io dependencies; `Cargo.lock` contains only local workspace crates.
  Verified offline build: `cargo build --release --workspace --locked --offline`.

## Validation performed

Run from the workspace root and record the outcome:

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --workspace`
- [ ] `cargo build --release --workspace`
- [ ] `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace`
- [ ] `cargo run -q -p axion-tools --bin gen_registries -- --check`
- [ ] `cargo run -q -p axion-tools --bin packet_ids`
- [ ] `cargo run -q --release -p axion-tools --bin smoke_test` (status, offline/compressed/encrypted
      logins, 32 registries, play join, chat, plugin load and failure paths; ports 25596–25601)

Notes / log artifact location: [path or "none"]. Do not add Python, JavaScript or other
interpreted tooling to produce or verify a release.
