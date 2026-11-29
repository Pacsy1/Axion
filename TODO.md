# Axion Server TODO / Roadmap

Target: **Minecraft Java 26.3, protocol 777**.

Language policy: **Rust and low-level C only**. Do not add Python, JavaScript, or other interpreted tooling to the project. System C libraries linked through Rust FFI (zlib, OpenSSL `libcrypto`, libcurl) are acceptable; crates.io dependencies are currently unavailable.

Legend:
- `[x]` implemented and verified
- `[~]` in progress / partially implemented
- `[ ]` planned
- `[?]` research / design needed

Section owners are assigned so parallel agents can work without conflicting edits.

---

## 0. Current release closeout

Owner: primary agent

- [x] Workspace scaffold, plugin API, protocol codec, vendored 26.3 data.
- [x] Server runtime, state machine, tick loop, dynamic plugin loader.
- [x] ABI/runtime hardening and confirmed 26.3 wire-format fixes.
- [x] Signed 64-bit pair handling in registry data generation.
- [x] `cargo fmt --all` clean across workspace.
- [~] Wire encrypted login handshake into runtime.
- [~] Wire zlib packet compression into runtime.
- [~] Wire online-mode Mojang session verification.
- [~] Rust integration test for encrypted + compressed offline login.
- [ ] Replace Python tooling with Rust binaries and delete `tools/*.py` / `__pycache__`.
- [ ] Run full `cargo fmt`, `cargo test --workspace`, `cargo build --release --workspace`, Rust smoke test.
- [ ] Commit regularly and push to `origin/main`.

---

## 1. Core runtime and lifecycle

Owner: primary agent

- [x] TCP accept loop with non-blocking listener.
- [x] Per-client connection tasks.
- [x] Fixed tick loop with start/end events.
- [x] Graceful stop via stdin/console and shared stop flag.
- [x] Shared player registry and per-connection state.
- [ ] Console command loop separated from stdin watcher.
- [ ] Signal handling (`SIGINT`, `SIGTERM`) with graceful save-and-stop.
- [ ] Server lifecycle state machine: loading → starting → running → stopping → stopped.
- [ ] Startup diagnostics: bind errors, plugin load errors, missing data files.
- [ ] Watchdog for stalled ticks and stuck client tasks.
- [ ] Clean shutdown of client tasks and plugin callbacks.
- [ ] Backpressure and per-client write queues.
- [ ] Connection rate limiting and accept-loop fairness.
- [ ] Thread naming and stable thread pools for client work.
- [ ] Deterministic tick timing and tick lag warnings.

---

## 2. Protocol and networking

Owner: audit agent

- [x] Handshake/status/login/configuration/play state machine.
- [x] VarInt/Long/String/UUID/NBT codecs.
- [x] Bundled 26.3 registry payloads.
- [x] Status ping with 26.3 protocol number 777.
- [~] Set Compression framing and threshold semantics.
- [~] AES-128-CFB8 encrypted connection state.
- [ ] Verify every packet id against 26.3 protocol JSON after each upstream release.
- [ ] Full serverbound packet dispatcher for all play-state packets.
- [ ] Clientbound packet builders for chunks, entities, effects, sounds, particles.
- [ ] Keepalive packets and timeout handling.
- [ ] `Login Acknowledged` → configuration → play transition verification.
- [ ] Configuration phase packet handling (registry ack, finish config).
- [ ] Resource pack send/ack flow.
- [ ] Transfer/reconnect packet support.
- [ ] Packet size limits and malformed-packet hardening.
- [ ] Frame decoder fuzz tests.
- [ ] Compression bomb protection and decompression memory caps.
- [ ] Per-state packet allowlist enforced centrally.
- [ ] Protocol version rejection with friendly disconnect message.
- [ ] IPv6 bind support and dual-stack configuration.

---

## 3. Security and authentication

Owner: audit agent

- [~] RSA 1024-bit encryption begin/response handshake.
- [~] Verify-token comparison.
- [~] AES shared-secret ciphers with separate inbound/outbound state.
- [~] SHA-1 Mojang server hash using `serverId + secret + DER public key`.
- [~] Mojang `hasJoined` verification via libcurl.
- [~] Offline UUID derivation instead of trusting client UUID.
- [x] No remote code execution from untrusted config paths.
- [ ] Constant-time verify-token and secret comparisons where relevant.
- [ ] Session server timeouts, retries, and clear failure messages.
- [ ] Profile property validation (textures signature checks where applicable).
- [ ] Per-IP login throttling and failed-auth backoff.
- [ ] Maximum simultaneous connections per IP.
- [ ] Optional allowlist / denylist with UUID support.
- [ ] Operator permission storage with secure file permissions.
- [ ] Disconnect reason sanitization.
- [ ] TLS/certificate verification hardening for libcurl.
- [ ] Log redaction for tokens, secrets, and auth URLs.
- [ ] Security regression tests for malformed encryption responses.

---

## 4. Tooling and testing

Owner: rust-tools agent

- [x] Registry data committed under `data/26.3/`.
- [~] Python smoke test exists and currently passes.
- [ ] Port `tools/smoke_test.py` to a Rust binary in a Cargo target.
- [ ] Port `tools/gen_registries.py` to a Rust binary in a Cargo target.
- [ ] Delete all Python sources and `__pycache__` from the repository.
- [ ] Rust smoke test scenarios: status, offline login, configuration, play login, chat broadcast, plugin load.
- [ ] Rust smoke test scenario: compressed login.
- [ ] Rust smoke test scenario: encrypted + compressed login.
- [ ] Optional Rust smoke test scenario: online-mode auth with explicit opt-in credentials.
- [ ] Unit tests for varint edge cases and malformed frames.
- [ ] Unit tests for compression round-trips and threshold boundaries.
- [ ] Unit tests for RSA/AES/SHA-1 primitives.
- [ ] Unit tests for auth JSON parsing and URL encoding.
- [ ] Integration tests for disconnect paths.
- [ ] CI workflow using only Cargo commands.
- [ ] Benchmark harness for tick time, packet throughput, and memory use.
- [ ] Test fixtures checked into Rust constants or committed data files.

---

## 5. Data, persistence, and configuration

Owner: ops agent

- [x] TOML-like config parser with defaults.
- [x] Vendored registry data loaded at startup.
- [ ] Atomic writes for all mutable server data.
- [ ] World save format and chunk storage.
- [ ] Player data storage (inventory, position, health, stats).
- [ ] Config hot-reload for safe options.
- [ ] Config schema validation and migration.
- [ ] Backup/restore commands.
- [ ] Structured data directory layout.
- [ ] Plugin-owned data isolation.
- [ ] Save-on-stop and periodic autosave.
- [ ] Corrupt-file recovery with backups.
- [ ] Encryption of sensitive local files where appropriate.

---

## 6. World and chunks

Owner: world agent

- [ ] Chunk data structures for 26.3.
- [ ] Heightmaps, block states, biomes, and palettes.
- [ ] Chunk storage provider: memory, disk, optional regional format.
- [ ] Chunk generation pipeline with deterministic seeds.
- [ ] Vanilla-compatible biome generator research.
- [ ] Spawn chunk pre-generation.
- [ ] Chunk streaming based on player position and view distance.
- [ ] Chunk unload and save scheduling.
- [ ] Block update pipeline.
- [ ] Lighting engine: sky light and block light.
- [ ] World borders.
- [ ] Dimensions and dimension switching.
- [ ] Tickable chunks and random tick scheduling.
- [ ] Structure generation.
- [ ] World generation plugins/hooks.
- [ ] Memory budget controls for generated chunks.

---

## 7. Gameplay and entities

Owner: gameplay agent

- [ ] Player join/leave flow into play state.
- [ ] Position/rotation tracking and movement validation.
- [ ] Client settings handling.
- [ ] Chat packets, system messages, and broadcast rules.
- [ ] Inventory model and slot updates.
- [ ] Block interaction and digging.
- [ ] Item use and placement.
- [ ] Entity registry and entity id allocation.
- [ ] Entity spawn/despawn packets.
- [ ] Entity metadata serialization.
- [ ] Basic mob AI research.
- [ ] Health, damage, death, and respawn.
- [ ] Game mode switching.
- [ ] Effects, potions, and enchantments.
- [ ] Sound and particle events.
- [ ] Advancements and statistics.
- [ ] Scoreboards and teams.
- [ ] Boss bars.
- [ ] Map data.
- [ ] Redstone/block entity behavior.
- [ ] Vehicle and riding state.
- [ ] Combat mechanics.

---

## 8. Plugin API and extensibility

Owner: plugins agent

- [x] Stable C ABI descriptor and lifecycle.
- [x] Event registration and cancellation.
- [x] Packet payload replacement events.
- [x] Example hello and event plugins.
- [ ] ABI version negotiation and capability flags.
- [ ] Safe string/byte slice helpers across FFI.
- [ ] Plugin dependency declarations and load ordering.
- [ ] Plugin reload support.
- [ ] Per-plugin data directories.
- [ ] Plugin permission scopes.
- [ ] Plugin error isolation and panic containment.
- [ ] Plugin tick/event timeouts.
- [ ] In-process Rust plugin API improvements.
- [ ] Scheduled task API.
- [ ] Scheduler with sync/async split.
- [ ] Plugin-to-plugin messaging.
- [ ] Configuration API for plugins.
- [ ] Storage API for plugins.
- [ ] Command registration API.
- [ ] Event catalogue documentation.

---

## 9. Commands, permissions, and administration

Owner: plugins agent

- [ ] Built-in command dispatcher.
- [ ] Argument parsing and suggestions.
- [ ] `/help`, `/stop`, `/say`, `/list`, `/tp`, `/give`, `/gamemode`, `/kick`, `/ban`.
- [ ] Permission groups and inheritance.
- [ ] Operator JSON storage.
- [ ] Command cooldowns and rate limits.
- [ ] Command aliases.
- [ ] Console command parity.
- [ ] Remote admin API research.
- [ ] Audit log for privileged actions.
- [ ] Localization framework.

---

## 10. Observability and operations

Owner: ops agent

- [x] Basic timestamped log output.
- [ ] Log levels configurable at runtime.
- [ ] Structured JSON logging option.
- [ ] Metrics endpoint or file output.
- [ ] Metrics: tick time, players, packets in/out, bytes in/out, chunks loaded.
- [ ] Health checks.
- [ ] Crash reports with minimal environment details.
- [ ] Startup/shutdown timing breakdown.
- [ ] Profiling hooks.
- [ ] Rotating logs.
- [ ] Console color handling.
- [ ] Configurable log destinations.
- [ ] Error codes for common startup failures.

---

## 11. Performance and scalability

Owner: ops agent

- [x] Dependency-free Rust workspace.
- [ ] Zero-copy packet parsing where practical.
- [ ] Pooled buffers for hot packet paths.
- [ ] Per-client compression state reuse.
- [ ] Avoid allocations in tick loop.
- [ ] Benchmark suite and regression tracking.
- [ ] flamegraph/profiling workflow using Rust tooling only.
- [ ] Chunk cache tuning.
- [ ] Entity spatial index.
- [ ] Tick batching for static entities.
- [ ] Bounded task queues.
- [ ] Memory leak checks for plugin loads.
- [ ] Release profile tuning: LTO, codegen units, panic strategy.
- [ ] Load test harness with synthetic clients.

---

## 12. Compatibility and versioning

Owner: primary agent

- [x] 26.3 protocol constant and vendored data.
- [ ] Version manifest checker using Rust/libcurl.
- [ ] Upgrade checklist for new Minecraft versions.
- [ ] Generator update workflow for new protocol JSON.
- [ ] Backward-compatible config migrations.
- [ ] Plugin ABI compatibility policy.
- [ ] Data format versioning.
- [ ] Client protocol mismatch messaging.
- [ ] Optional multi-version support research.
- [ ] Java edition feature parity matrix.

---

## 13. Documentation and community

Owner: docs agent

- [x] README, PROTOCOL, ARCHITECTURE, PLUGINS docs exist.
- [~] Document encryption, compression, and online-mode authentication.
- [ ] Contributor guide.
- [ ] Build instructions with no crates.io dependency.
- [ ] System library requirements.
- [ ] Config reference.
- [ ] Command reference.
- [ ] Plugin author guide with ABI rules.
- [ ] Troubleshooting guide.
- [ ] Security policy.
- [ ] Release notes template.
- [ ] Example configs for offline, online, and dev modes.

---

## 14. Release and distribution

Owner: primary agent

- [ ] Version constant surfaced in status and logs.
- [ ] Reproducible release build instructions.
- [ ] Changelog generation from commits.
- [ ] Binary packaging layout.
- [ ] License/NOTICE verification.
- [ ] Git tag workflow.
- [ ] Smoke test required before release.
- [ ] Rollback documentation.
- [ ] GitHub release checklist.

---

## 15. Future research

Owner: all agents may add concise research items to their own sections

- [ ] Native async runtime written in Rust without external crates.
- [ ] Pure-Rust compression alternative to zlib.
- [ ] Pure-Rust cryptography alternative to OpenSSL.
- [ ] Pure-Rust HTTP client alternative to libcurl.
- [ ] Vanilla world-generation compatibility.
- [ ] Redstone simulation.
- [ ] Mob AI.
- [ ] Proxy/velocity-style backend support.
- [ ] Multi-world support.
- [ ] Hot-swappable protocol codecs.
