# Axion Server TODO / Roadmap

Target: **Minecraft Java 26.3, protocol 777**.

Language policy: **Rust and low-level C only**. Do not add Python, JavaScript, or other interpreted tooling to the project. System C libraries linked through Rust FFI (zlib, OpenSSL `libcrypto`, libcurl) are acceptable; crates.io dependencies are currently unavailable.

API documentation policy: use **Rustdoc** for all public Rust APIs. Document public items with `///`, keep examples as doc tests where practical, and validate with `cargo doc --no-deps --workspace`. Do not maintain a separate hand-written API reference.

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
- [x] Wire encrypted login handshake into runtime.
- [x] Wire zlib packet compression into runtime.
- [x] Wire online-mode Mojang session verification.
- [x] Rust integration test for encrypted + compressed offline login.
- [x] Replace Python tooling with Rust binaries and delete `tools/*.py` / `__pycache__`.
- [x] Run full `cargo fmt`, `cargo test --workspace`, `cargo build --release --workspace`, Rust smoke test.
- [x] Commit regularly and push to `origin/main` (baseline `0ea3800`).

---

## 1. Core runtime and lifecycle

Owner: primary agent

MVP acceptance criteria: server starts, accepts clients, ticks at 20 TPS, and stops cleanly without leaking tasks.

- [x] TCP accept loop with non-blocking listener.
- [x] Per-client connection tasks.
- [x] Fixed tick loop with start/end events.
- [x] Graceful stop via stdin/console and shared stop flag.
- [x] Shared player registry and per-connection state.
- [x] Console command loop separated from stdin watcher. `axion-stdin` only forwards lines over a channel to `axion-console`; `help`, `stop`, `tps`, `say` and `list` live in one `CommandDispatcher` shared with chat slash-commands, including piped stdin.
- [~] Signal handling (`SIGINT`, `SIGTERM`) with graceful stop. Handlers only set atomics; one signal requests graceful stop and closes the listener on exit, a second forces exit. Actual save hooks remain owned by §5 P0.5.
- [x] Server lifecycle state machine: loading → starting → running → stopping → stopped with compare-and-swap transitions and `EVENT_SERVER_*` events; invalid transitions return `LifecycleError`.
- [x] Startup diagnostics: bind (3), plugin (4) and data (5) failures return `StartupError` with actionable messages and stable exit codes (0 ok, 1 I/O, 2 config, 6 smoke codes reserved for their owners).
- [x] Watchdog for stalled ticks and stuck client tasks. `tick-watchdog-ms` (default 1000, `0` disables) drives a dedicated `axion-watchdog` thread that samples the tick heartbeat's phase and reports stalls in logs, health and Prometheus metrics; per-client task heartbeats detect tasks blocked in plugin callbacks or socket writes.
- [x] Clean shutdown of client tasks and plugin callbacks. `shutdown()` closes every client socket, reaps finished task handles during the run loop, then joins all client threads within a five-second window and warns about stragglers; plugin tasks/subscriptions are cleared by `PluginManager::shutdown()` and callbacks run synchronously on the joining threads.
- [x] Backpressure and per-client write queues. Each `Connection` owns a bounded byte budget FIFO; producers only enqueue and the client task drains it with non-blocking writes. Queue overflow closes that connection and drops its frames, so a slow client cannot block the tick loop or other clients. Unit tests cover FIFO order, partial-write resume, overflow and queue clearing.
- [x] Connection rate limiting and accept-loop fairness. `connection-rate-window-seconds` (default `1`) and `connection-rate-per-ip` (default `32`) drive a short-window accept throttle separate from login backoff. The accept loop handles at most 64 sockets per pass, rejects bursts before spawning client tasks, and keeps a separate per-IP bucket so a flooded address cannot starve normal accepts. Tests cover burst rejection, fairness across IPv4/IPv6 loopback addresses, simultaneous-limit interaction and bounded warning logs.
- [x] Stable thread names for spawned runtime threads: `axion-main`, `axion-stdin`, `axion-console`, `axion-signals` and `axion-client-<id>`. Dedicated pools are still a follow-up.
- [x] Deterministic tick timing and tick lag warnings. The run loop now follows a fixed 20 TPS deadline schedule with bounded catch-up (four ticks per pass), backlog warnings suppressed to one per interval, and resynchronisation after a long stall. Tests prove phase preservation without drift, bounded catch-up, warning content and warning suppression.

---

## 2. Protocol and networking

Owner: audit agent

Acceptance criteria for this section:
- Frame layout: `Length = VarInt(len(data))`; with compression enabled `data = VarInt(uncompressedLength) + payload`, where `0` means the payload is uncompressed and shorter than the threshold. The payload is packet id + body. Length and declared uncompressed length are capped at `MAX_FRAME_LEN` (2 MiB).
- `Set Compression` is written with the *old* framing; outbound/inbound switching happens only after that packet is on the wire. Threshold `>= 0` compresses payloads whose length is `>= threshold`, `-1` disables, `0` compresses every packet. The compression header must agree with the threshold.
- AES-128-CFB8 uses a zero IV and independent inbound/outbound EVP contexts. Byte-at-a-time decrypt/encrypt must equal bulk updates; socket reads must never straddle a cipher or compression transition.
- A malformed VarInt length, non-positive length, oversized frame, or inconsistent compression header disconnects the client rather than spinning in the read loop.
- Every login/configuration packet id used by the server matches `data/26.3/protocol.json` for protocol 777, and an automated Rust test drives handshake → encryption → compression → Login Acknowledged → configuration → play.

- [x] Handshake/status/login/configuration/play state machine.
- [x] VarInt/Long/String/UUID/NBT codecs.
- [x] Bundled 26.3 registry payloads.
- [x] Status ping with 26.3 protocol number 777.
- [x] Set Compression framing and threshold semantics (boundary, `0`, `-1`, header validation; unit tests).
- [x] AES-128-CFB8 encrypted connection state (bulk vs byte-at-a-time equivalence tested).
- [x] `Login Acknowledged` → configuration → play transition verification (Rust integration test with encryption + compression).
- [x] Packet size limits and malformed-packet hardening (VarInt errors disconnect; 2 MiB cap).
- [x] Compression bomb protection and decompression memory caps (declared length checked before allocation).
- [x] Socket reads limited to one frame so cipher/compression changes cannot desynchronise buffered bytes.
- [x] Verify every packet id against 26.3 protocol JSON after each upstream release. `packet_ids` reads `data/26.3/protocol.json` and validates all 49 mappings in `PACKET_ID_MAPPINGS`; it runs in the standard validation command set and fails on renamed, renumbered or missing ids.
- [ ] Full serverbound packet dispatcher for all play-state packets.
- [ ] Clientbound packet builders for chunks, entities, effects, sounds, particles.
- [x] Keepalive packets and timeout handling (play-state ping/tick scheduling, id-matched acks, and the 600-tick idle timeout are covered by server tests).
- [x] Configuration phase packet handling (registry ack, finish config). Login Acknowledged, flags, known-packs selection, the registry/tags burst, settings, brand and benign config packets are decoded centrally; the encrypted+compressed integration test reaches play.
- [ ] Resource pack send/ack flow.
- [ ] Transfer/reconnect packet support.
- [x] Frame decoder fuzz tests (deterministic malformed-frame corpus covers oversized lengths, truncated VarInts, and compression-header failures).
- [ ] Per-state packet allowlist enforced centrally (state-aware dispatch exists; unknown play packets are still logged and ignored rather than rejected).
- [x] Protocol version rejection with friendly disconnect message (bounded single-line reason asserted by the protocol-rejection smoke scenario).
- [ ] IPv6 bind support and dual-stack configuration.

---

## 3. Security and authentication

Owner: audit agent

Acceptance criteria for this section:
- Encryption Begin carries the DER `SubjectPublicKeyInfo` and a random 4-byte token; both Encryption Response fields are RSA/PKCS#1 v1.5 decrypted, and the decrypted token must match the challenge using a constant-time comparison.
- AES-128-CFB8 uses a fresh 16-byte shared secret, zero IV, and separate EVP contexts per direction; encryption is enabled before Mojang authentication so auth failures are still sent as a valid encrypted disconnect.
- Online mode hashes `serverId + sharedSecret + DER public key` with SHA-1 and sends lowercase hex to `hasJoined`; offline mode derives the UUID from `OfflinePlayer:<name>` and never trusts the client-supplied UUID.
- Every libcurl `setopt`/`getinfo` result is checked, TLS peer and hostname verification are explicit, transfer timeouts are bounded, response bodies are capped, and JSON field lookup is depth-aware with validated UTF-16 surrogate pairs.
- Malformed encryption responses, wrong-length RSA ciphertexts, oversized frames and invalid compression headers must disconnect or error, never hang.

- [x] RSA 1024-bit encryption begin/response handshake (round-trip and end-to-end tests).
- [x] Verify-token comparison (both fields RSA-decrypted; constant-time comparison).
- [x] AES shared-secret ciphers with separate inbound/outbound state.
- [x] SHA-1 Mojang server hash using `serverId + secret + DER public key` (known-vector test).
- [x] Mojang `hasJoined` verification via libcurl (FFI options, timeout, status and JSON parsing unit-tested; live endpoint needs credentials).
- [x] Offline UUID derivation instead of trusting client UUID (known vector + integration login success).
- [x] No remote code execution from untrusted config paths.
- [x] Constant-time verify-token comparison where relevant.
- [x] TLS/certificate verification hardening for libcurl (explicit peer/host verification).
- [x] Security regression tests for malformed encryption responses and wrong-length RSA blocks.
- [x] Session server timeouts and bounded failure/retry messages (`session_failure_message`, `retry_after_message`; explicit size caps; TLS and redaction unchanged; transport retries remain a follow-up).
- [x] Profile property validation (textures signature checks where applicable).
- [x] Per-IP login throttle and failed-auth backoff, wired at Login Start with bounded kick messages and success reset (`LoginThrottle`; sliding-window expiry, fixed backoff, bounded deterministic cleanup).
- [x] Maximum simultaneous connections per IP, enforced at accept with an RAII `ConnectionPermit` held for the client thread lifetime (`ConnectionLimiter`).
- [x] Allowlist/denylist by UUID and username, enforced before Login Success using the verified UUID in online mode and `OfflinePlayer:<name>` in offline mode (`IdentityGate`).
- [x] Operator permission storage with secure file permissions (versioned `ops.json`, `0600` writes, UUID/level validation, `.bak` recovery, and permission-graph integration are tested).
- [x] Disconnect reason sanitization.
- [x] Log redaction for tokens, secrets, and auth URLs.

Wiring acceptance:
- Strict config now accepts `login-window-seconds = 60`, `login-max-attempts = 5`, `login-max-failures = 3`, `login-backoff-seconds = 30`, `security-max-tracked-ips = 4096`, `max-connections-per-ip = 8`, plus empty-by-default comma-separated `allowlist-uuids`, `allowlist-usernames`, `denylist-uuids`, `denylist-usernames`; invalid UUID and username entries are rejected at startup.
- `security.rs` is declared from `lib.rs` and its types are re-exported at the crate root; accept, Login Start, authentication failure/success and pre-Login-Success identity checks are wired.
- Focused tests cover window expiry and retry time, backoff and success reset, failures outside the window, idle/bounded deterministic cleanup, per-IP connection cap and permit release, deny-over-allow precedence, unknown identity with and without an allowlist, ASCII-case username matching, offline UUID checks, UUID text parsing, and bounded single-line failure/retry messages.
- Full validation passes, including the Rust smoke test; the smoke harness now writes a relative `plugins-dir` under the temporary data root.

---

## 4. Tooling and testing

Owner: rust-tools agent

Acceptance criteria (all commands run from the workspace root):

- [x] Registry fixtures are committed: `data/26.3/*.json` and `axion-protocol/data/registries-26.3.bin` (159,541 bytes, 32 registries, 432 entries).
- [x] New dependency-free `axion-tools` crate supplies `gen_registries`, `packet_ids` and `smoke_test` binaries; each has crate-level `//!` docs and public items have `///` docs. `cargo doc --no-deps --workspace` succeeds with no new warnings.
- [x] `find tools -name '*.py' -o -name '__pycache__'` returns nothing: `tools/gen_registries.py`, `tools/smoke_test.py` and `tools/__pycache__` are deleted.
- [x] `cargo run -p axion-tools --bin gen_registries -- --check` regenerates the blob into a temporary file and compares bytes with the committed blob: byte-for-byte match, exit 0. `--source PATH` / `--output PATH` override the defaults.
- [x] `cargo run --release -p axion-tools --bin smoke_test` starts temporary servers on ports 25599–25601 with `encryption = false`, `compression-threshold = -1` / `256` and `online-mode = false`, and passes the baseline scenario: status ping/pong, offline login (client sends a deliberately wrong UUID; Login Success must carry the offline UUID derived from the username), 32 synchronized registry packets plus feature flags/known packs/finish (with exact ids and order), play login, chat broadcast, and `loaded plugin` / `event-plugin saw join` log checks.
- [x] Compressed smoke scenario: `Set Compression` advertises 256, Login Success/config/play frames use compressed framing, registry frames are genuinely zlib-compressed, the client sends compressed frames after Set Compression (long chat frame), and the server accepts them.
- [x] Encrypted + compressed smoke scenario: `encryption = true`, threshold 256; Encryption Begin DER public key is parsed with libcrypto FFI, shared secret and verify token are RSA/PKCS#1-v1.5 encrypted, AES-128-CFB8 starts before Set Compression, and encryption + compression stay active through Login Success, config, play and chat. This exposed and fixed RSA verify-token decryption in `axion-core/src/server.rs`.
- [x] `cargo fmt --all -- --check` is clean; `cargo test --workspace` passes 290 unit/integration tests (1 pre-existing ignored doctest at this snapshot), including the `axion-tools` tests for ordered JSON, long pairs, NBT encoding, strict config examples and packet-id drift.
- [x] `cargo build --release --workspace` succeeds; the Rust smoke binary prints `uncompressed scenario OK`, `compressed scenario OK`, `encrypted-compressed scenario OK`, the three disconnect scenario lines, and `all Rust smoke tests passed`.
- [x] Primitive unit tests exist in their owning crates (varint round-trip, partial frames, compression thresholds, RSA/AES/SHA-1, auth JSON/URL encoding), plus deterministic `FrameDecoder` fuzz/corpus coverage: truncated VarInt headers, zero/negative/oversized lengths, malformed and truncated compression headers, missing packet ids, a fixed byte corpus and 256 seeded random cases with chunked feeds. No external fuzz crate is used.
- [x] `packet_ids` verification binary and `axion-tools::packet_ids` module check all 49 packet id constants declared by `axion-protocol` against `data/26.3/protocol.json` using the existing order-preserving JSON parser. Drift prints one line per constant with the code id/name and the JSON id/name; a unit test also mutates a mapping to prove the diff is reported.
- [ ] Optional online-mode auth scenario with explicit opt-in Mojang credentials.
- [x] Integration disconnect tests in `smoke_test`: rejected handshake protocol version (778 → Login Disconnect `unsupported protocol 778`), packet in the wrong login state (`0x7f` → `unexpected login packet 0x7f`), and malformed Encryption Response bodies (missing token → `invalid encryption response`, wrong token → `invalid verify token`). Each asserts a Login Disconnect packet, the reason, EOF after the kick, and the matching server log line.
- [~] Cargo-only CI is authored and verified locally at `/tmp/opencode/axion-ci.yml.local`, but is not committed because the available GitHub PAT lacks `workflow` scope. It runs `cargo fmt --all -- --check`, `cargo test --workspace`, `cargo build --release --workspace`, `gen_registries --check`, `packet_ids`, the Rust smoke test, and `cargo doc --no-deps --workspace`; add it as `.github/workflows/ci.yml` once a workflow-scoped token is available.
- [x] Benchmark harness for tick time, packet throughput, and memory use. `cargo run --release -p axion-tools --bin bench` records `bench/results/baseline.json`/`.txt` and compares later runs against the p99 tick threshold; it covers loopback status pings, synthetic login/chat/movement frames, allocation counts, live bytes, RSS and bytes/frames processed with no external crates. The scope note records that this is an in-process wire workload, not the server tick loop.

---

## 5. Data, persistence, and configuration

Owner: ops agent

Baseline in this copy: `axion-core/src/config.rs` is a warning-only `key = value` parser; `axion-server/src/main.rs` writes `server.toml` with plain `fs::write`; `SharedState` holds profile/position in memory only; the 26.3 registry blob is immutable `include_bytes!`. No writer or directory layout exists yet. Solutions use `std::fs` plus `libc` FFI (`open`, `fsync`, `fchmod`, `rename`) where POSIX semantics are needed — no crates, no Python.

**MVP / P0 — trusted local state (do these first):**

- [x] **P0.1 Structured data directory layout.** `ServerConfig` has `data-root` (default `.`), `resolve_data_path`, and `plugins_path`, rejecting absolute paths and `..`. `axion_core::persistence::prepare_data_paths` now creates `world/`, `players/`, `plugins/`, `logs/` and `backups/` under the data root with mode `0700`, rejects symlink components, and never writes into `data/26.3/`.
  - **AC:** cold boot in an empty directory creates the tree with expected modes; relative paths resolve under `data-root`; no mutable file is ever written into `data/26.3/`; unit tests cover path-escape and symlink rejection.
- [~] **P0.2 Atomic writes for all mutable server data.** One `axion_core::config::atomic_write(path, bytes)` helper now creates a same-directory 0600 temp file, calls `sync_all`, renames, flushes the parent directory, and removes temp files on error. Generated `server.toml` and player records now use it. Still pending: route future backup writes and injected-failure ordering tests through it.
  - **AC:** injected failure at each step leaves either the old or the new complete file, never a partial one; no temp files survive a restart; test asserts fsync/rename ordering by injecting errors.
- [x] **P0.3 Config schema validation and migration.** `ServerConfig::parse_strict`, `load_strict`, and `validate` enforce `config-version`, all numeric ranges, and relative `plugins-dir`; `config-version = 0` migrates to 1 with a warning and unknown keys remain warnings. `axion-server` uses strict loading, exits `2` on invalid config without opening the listener, and writes generated defaults atomically with `config-version = 1`. Missing or zero schema versions are atomically rewritten to `config-version = 1` after a successful strict parse, preserving comments and rewriting only once.
  - **AC:** table-driven tests cover every bound, both migration forms, one-time atomic rewrite, invalid config never opening the listener, and generated defaults parsing with zero warnings.
- [~] **P0.4 Player data storage.** `axion_core::persistence::PlayerRecord` now serializes `players/<uuid>.bin` with magic, version, length, CRC-32 and all listed fields using `Writer`/`Cursor`; `save_player`/`load_player`/`PlayerStore` are atomic and `0600`, and save-on-leave/autosave are wired. Join now loads the saved record before sending login packets, restoring position, dimension, health, food, saturation and game mode chunks around the restored position. Still pending: live health/inventory/stats state owned by `Connection` (§7).
  - **AC:** round-trip test for all fields; a truncated/corrupt file is rejected without affecting other players; a wrong version is rejected with a warning; 100 players save in one autosave without blocking a tick > 5 ms.
- [x] **P0.5 Save-on-stop and periodic autosave.** `autosave-ticks` (default 6000 = 5 min at 20 TPS) and `save-on-stop` are configured, validated and wired into the tick loop, graceful shutdown and player leave. Writes are serial and failures are logged without stopping shutdown. A restart test saves a moved player, asserts the file already exists when `EVENT_SERVER_STOPPED` fires, then rejoins on a fresh server and verifies the restored position. A second test injects a save failure at shutdown and asserts the lifecycle still reaches `Stopped`. Atomic `0600` replacement prevents partial files under concurrent join/leave.
  - **AC:** graceful stop persists last positions and restart restores them; `SIGKILL` loses at most one autosave interval; no partial files under concurrent join/leave; test covers save failure during shutdown.
- [x] **P0.6 Backup/restore commands and corrupt-file recovery.** `backup`, `backup list` and `restore <id>` are permission-gated dispatcher commands (`axion.command.backup`, `axion.command.restore`). `BackupStore` hard-links `server.toml`, `permissions.json`, `ops.json` and `players/`/`world/` files into `backups/<id>/files/`, writes a versioned `AXIONBACKUP1` manifest with lengths and CRC-32 checksums via `atomic_write`, and prunes to `backup-keep`. `restore` requires `Loading`/`Stopped` lifecycle and verifies every manifest entry before replacing current files atomically. Boot scans the same files, quarantines parse failures as `<name>.corrupt-<unix-ms>`, restores those names from the newest valid backup, and warns when no backup exists.
  - **AC:** tests cover hard-link snapshots surviving atomic replacement, full restore, pruning to two backups, checksum-mismatch refusal, corrupt player quarantine/recovery, and console lifecycle rejection while running.
- [x] **P0.7 Config hot-reload for safe options.** Console `reload`, `SIGHUP`, and mtime polling apply only `motd`, `log-level`, `log-format`, and `backup-keep`. Strict parsing validates the whole candidate file first; invalid input leaves runtime state untouched. `ServerConfig` remains the immutable last-good startup config, while `SharedState` holds a `ReloadableConfig` used by status pings, backups, and the log sink. Changed unsafe keys are reported as `restart required` but never applied.
  - **AC:** tests verify MOTD/log/backup values update via text reload, `reload` command, and mtime polling; status pings read the live MOTD; invalid configs preserve the previous value; unsafe edits appear in the restart-required list only; repeated reloads are stable.
- [x] **P0.8 Plugin-owned data isolation (host side).** Each native or dynamic plugin gets a private `plugins/<sanitized-name>/` directory created with mode `0700`; descriptor names are validated as one `[a-z0-9_.-]` component and duplicates are rejected. `plugin_data` resolves every relative file under that root, rejecting absolute paths, `..`, backslashes and symlinked components, and writes with `atomic_write` (`0600`). Dynamic plugins reach their files through the new `axion.data_dir.v1` extension, which checks the executing plugin handle; native plugins receive the same host-resolved root through `PluginContext::data_dir()`. No frozen v1 ABI struct was changed.
  - **AC:** tests cover name sanitisation, private directories, atomic writes, escape/symlink rejection and cross-plugin handle denial; example-plugin restart persistence remains a follow-up in §8's API scope.

**Follow-up / P1–P2 (after chunk/gameplay structures exist):**

- [ ] **P1.1 World save format and chunk storage.** Define `world/level.dat` (magic, version, seed, spawn) and `world/regions/r.<rx>.<rz>.bin` (32x32 index + per-chunk CRC) with the existing codec/NBT; implement a save provider once §6 exposes `Chunk`, with dirty flags and lazy load/save scheduling; persist dimension id and heightmaps.
  - **AC:** chunk round-trip preserves block states, biomes and heightmaps; a corrupt chunk drops only that chunk; a missing world file generates a deterministic one from the seed.
- [x] **P1.2 Backup automation.** Every interval or shutdown autosave now creates a bounded hard-linked manifest snapshot before player files are replaced; `BackupStore::create` prunes immediately through atomic manifest replacement, and `backup-keep = 0` disables automatic snapshots. The runtime `backup-keep` value participates in safe config reload. Optional snapshot compression is intentionally omitted because current manifests are already small.
  - **AC:** tests verify pre-autosave creation, pruning to the two newest valid manifests, repeated autosaves staying bounded, and zero-retention disabling.
- [ ] **P2.1 Encryption of sensitive local files.** Only if a credential is ever persisted (none today): AES-256-GCM via OpenSSL `libcrypto` FFI, key from a 0600 key file or env, never from `server.toml`; versioned ciphertext header and key rotation.
  - **AC:** plaintext never appears on disk or in logs; a wrong key fails closed; rotation re-encrypts atomically.

---

## 6. World and chunks

Owner: world agent

Priority order: P0 data model and 26.3 wire format -> P1 playable deterministic overworld -> P2 mutation/streaming at scale -> P3 parity and extension. New code belongs in an `axion-core::world` module that calls `axion-protocol` for byte layout; no crates.io dependencies and no runtime JSON parsing. Storage hooks follow §5; packet ids/dispatch follow §2.

### P0 - chunk model and 26.3 serialization

- [~] **6.1 Chunk identity, sections, and block-state table (P0).** Define `ChunkKey(dimension, x, z)`, `ChunkColumn`, `ChunkSection`, and `BlockState` with `min_y`/`height` derived from the vendored `minecraft:dimension_type` registry; store blocks/biomes in flat primitive arrays, not per-block heap objects. Generate a version-checked Rust table of 26.3 block-state ids/properties into the workspace with Rust tooling (§4).
  - **Acceptance:** overworld has 24 sections (`min_y = -64`, `height = 384`), nether/end have 16; `air -> 0` plus `stone`, `dirt`, `grass_block`, `water` and 20+ common states resolve by key and id; unknown ids are rejected without panic.
  - **Status:** implemented in `axion-core/src/world.rs` with a curated version-checked table; the full generated block-state table remains a §4 follow-up.
- [x] **6.2 Section serialization (P0).** Implement the 26.3 `map_chunk` (0x2e) section layout: `i16` non-air count, `i16` fluid count, block container, biome container, packed long array. Support single-value (`bits = 0`), inline palette (`1..=8` bits), and direct ids (`> 8`) with bounded palette sizes and bounds-checked bit packing.
  - **Acceptance:** generated columns encode/decode byte-for-byte to identical blocks; all-air output matches the current `empty_chunk_data`; malformed bit widths/palette lengths are rejected, never trusted.
  - **Status:** 1.21.5+ data arrays use padded slots (`floor(64 / bits)` entries per long) and carry no length prefix; direct block containers therefore use 1024 longs per section, not 960.
- [x] **6.3 Heightmaps (P0).** Emit typed heightmap entries in every `map_chunk`: `world_surface` (type 1) and `motion_blocking` (type 4), each as mapper varint + varint-counted `i64` data, with no column-count field. Spawn columns are initialised from the overworld sea level; the strict smoke harness decodes every join packet byte-for-byte. Recomputation on block edits remains in §6.11.
  - **Acceptance:** bit width is `ceil(log2(height + 1))` over 256 columns; a fixed column fixture decodes to known surface/motion-blocking y values; mob-safe spawn lookup can query them without decoding packets.
  - **Status:** encoding, decoding, recompute helper and fixture tests are implemented. 9-bit heights pack 7 entries per long, so each heightmap carries 37 longs (not 36); verified against minecraft.wiki and asserted by the smoke harness. Automatic dirty marking on block edits belongs to the P2 block-update pipeline (6.11).
- [x] **6.4 Biomes and palettes (P0).** Store 64 biome holder ids per section (4x4x4 cells), resolve them through the existing `minecraft:worldgen/biome` registry indices, and serialize the biome container plus standalone `chunk_biomes` (0x0d) for biome-only deltas.
  - **Acceptance:** `plains` and `badlands` round-trip to their registry holder ids in both section data and `chunk_biomes`; a 64-cell palette compresses to a single value when uniform.
- [x] **6.5 Block entities (P0).** Encode the varint-counted `chunkBlockEntity` list (packed 4-bit x/z + 12-bit y, varint type, optional unnamed NBT) and keep block-entity state attached to the owning column.
  - **Acceptance:** a chest at a known local coordinate produces correct packed coordinates and NBT; unsupported types are skipped with a warning instead of corrupting the packet.
  - **Status:** encoded from column-owned state, round-trip decoded from `map_chunk`, and covered by bounds/packed-coordinate/NBT/skip tests. Rust implementation derived from the decompiled 26.3 `ClientboundLevelChunkPacketData` codec without copying Java source.
- [~] **6.6 Light serialization (P0).** `update_light` (0x31) now uses vanilla `BitSet` byte-array masks covering sections `-1..=sections` (bit `n` = section `n - 1`), empty-sentinel masks, and one 2048-byte packed 4-bit array per flagged section. The MVP flat chunks send full sky light and zero block light, which is wire-valid and avoids black chunks; heightmap-derived sky light and emissive block light remain §6.12 until terrain generation exists.
  - **Acceptance:** unit tests assert mask bytes, bit mapping, array counts and sky/block ordering; real non-empty terrain lighting is tracked by §6.12.

### P1 - playable world

- [ ] **6.7 Chunk storage provider (P1).** Introduce a `ChunkStorage` trait with memory and versioned binary-disk providers under the §5 data directory; use atomic temp-file + rename writes, magic/version/length/checksum headers, and keep disk I/O off the tick thread. Follow-up: region/Anvil-compatible files with per-chunk zlib compression via Rust FFI, plus migration from the MVP format.
  - **Acceptance:** edited blocks survive a clean restart; a truncated/corrupt column is quarantined and regenerated; memory use stays within the cache cap with 10k+ generated columns.
- [~] **6.8 Deterministic generation pipeline (P1).** `WorldGenerator` trait in `axion-core::world` (installed via `SharedState::set_world_generator`, default `EmptyWorldGenerator`); `axion-worldgen::NoiseWorldGenerator` is the server default: seeded continent/hill/ridge Perlin fBm height, temperature/humidity biomes (16 vanilla biome keys), bedrock floor, stone with coal/iron ore, sand/gravel/grass/snowy-grass surfaces, water to sea level 63, and a land-seeking spawn point. `level-seed` config (vanilla integer/`String.hashCode` semantics; fresh configs get a random seed). Remaining: caves, trees/features, golden hash fixtures, column cache, and deriving login `hashed_seed` (SHA-256 of the seed) instead of `VANILLA_HASHED_SEED`.
  - **Acceptance:** identical seed + dimension + coordinates yield identical section bytes across runs and machines; golden hash fixtures exist; release-mode generation is bounded (target < 5 ms/column) and never uses wall-clock time or randomness.
- [ ] **6.9 Spawn preparation (P1).** Pre-generate `max(spawn_chunk_radius, 2)` columns around spawn and choose spawn y from the surface heightmap before sending the batch.
  - **Acceptance:** a fresh world joins on solid ground at the configured spawn, with no void gaps or unlit edges; repeated joins with the same seed see the same terrain and spawn.
- [ ] **6.10 Position-based chunk streaming (P1).** Track each player's sent chunks, clamp `view-distance` to 2..=32, send nearest-first in `chunk_batch_start`/`map_chunk`/`chunk_batch_finished` batches, honour serverbound `chunk_batch_received` (0x0b) as backpressure, and send `update_view_position` on 8-chunk boundary crossings.
  - **Acceptance:** walking/teleporting loads the new ring and drops the old one with no duplicate or missing columns; batch size adapts to client acknowledgement; one player at view distance 8 stays inside the 20 TPS send budget.

### P2 - mutation, scheduling, and scale

- [ ] **6.11 Block update pipeline (P2).** Queue `(dimension, pos, new_state, flags)` changes at the tick boundary with neighbour notification, heightmap dirty marking and light invalidation; broadcast `block_change` (0x08) only to players tracking that column. Fluid/redstone/block-entity behaviour is delegated to §7.
  - **Acceptance:** out-of-bounds and unloaded updates are ignored safely; updates apply in submission order and produce exactly one client update per affected position; heightmaps match after the change.
- [ ] **6.12 Lighting engine (P2).** MVP: compute sky light from heightmaps plus block light BFS from an emissive-block table, with cross-column propagation radius 15 and incremental updates on block changes. Follow-up: daylight/skylight recalculation tuning and cache reuse for unchanged columns.
  - **Acceptance:** surface columns are fully sky-lit, sealed caves are dark, and a torch lights blocks up to 15 away; incremental results equal a full-column recompute in fixtures.
- [ ] **6.13 Tickable chunks and random ticks (P2).** Maintain the set of chunks inside simulation distance, schedule seeded random ticks with a fixed per-tick budget, and skip unloaded/non-tickable chunks; block-specific random-tick behaviour comes from §7/§8 hooks.
  - **Acceptance:** no ticks occur outside simulation distance; tick count is deterministic for a given seed/tick and capped even with thousands of loaded columns.
- [ ] **6.14 Unload, save scheduling, and memory budget (P2).** Reference-count chunks by viewing players, unload only outside all view distances, save dirty columns on unload/autosave/stop (align with §5), and cancel queued generation on shutdown. Add `max-loaded-chunks`, `gen-budget-per-tick` and `chunk-send-budget-per-tick` controls with an LRU cache.
  - **Acceptance:** after two players move far apart, resident chunks fall back to the configured cap; no dirty edits are lost on stop; generation and send work never blocks the tick loop.
- [ ] **6.15 Dimensions and switching (P2).** Drive dimension behaviour from `minecraft:dimension_type` entries (`min_y`, `height`, `has_skylight`, `logical_height`, `coordinate_scale`); per-dimension chunk caches and section counts, with nether scale 8. On switch, clear per-player tracking and resend the full chunk set for the destination.
  - **Acceptance:** joining/respawning in nether/end sends 16 valid sections and correct light masks; returning to overworld restores the previously saved 24-section columns.
- [ ] **6.16 World borders (P2).** MVP: one static configured centre/size, movement clamping and client border packets for the overworld. Follow-up: per-dimension borders and runtime resizing.
  - **Acceptance:** a player cannot walk past the configured limit and reconnecting shows the same border; invalid sizes are rejected at startup with a clear warning.

### P3 - extensibility and parity

- [ ] **6.17 World-generation plugins/hooks (P3).** Expose post-generation, biome-override and block-change hooks through the existing `EventRegistry` with owned, C-ABI-friendly payloads, deterministic priority order and invariant validation after each hook.
  - **Acceptance:** a plugin can replace one section's blocks or one biome id without desynchronising heightmaps/light; cancellation semantics are documented and a misbehaving hook cannot corrupt the column.
- [ ] **6.18 Structure generation (P3).** MVP: seed-derived deterministic placement of simple structures in the section post-process step. Follow-up: vendored NBT templates/Jigsaw-style assembly, dimension-specific rules and structure block entities.
  - **Acceptance:** the same seed produces the same placements; generated structures obey column bounds and emit their block entities in `map_chunk`.
- [ ] **6.19 Vanilla-compatible biome generator research (P3).** Document the gap between the MVP noise/climate biomes and vanilla 26.3 generation (noise settings, climate sampling, carvers, feature order), with a go/no-go estimate for dependency-free implementation.
  - **Acceptance:** a written decision with concrete data files needed and compatibility scope; no parity is assumed by P0-P2 code.

---

## 7. Gameplay and entities

Owner: gameplay agent

Scope: P0 is the first playable MVP (join, move, chat, break/place, survive); P1/P2 are follow-ups. All work stays in `axion-core` modules fed by `axion-protocol` codec/NBT/registry builders and `axion-api` events: dependency-free Rust only, no ECS and no new toolchains. `[~]` means current `server.rs`/`state.rs` code already covers part of the item. Every "AC" below is an acceptance criterion.

### P0 — MVP (playable loop)

- [~] 7.1 Player join/leave flow into play state. `enter_play` sends login/spawn/chunks/player-info and fires `EVENT_PLAYER_JOIN`; leave emits `EVENT_PLAYER_LEAVE`, broadcasts `player_remove` (0x46) to remaining clients, saves, deregisters the entity, removes the player and only then closes the socket. Plugin-cancelled joins never enter `SharedState::players`. The configuration state now accepts vanilla's benign serverbound packets (including custom payload 0x02 and pong 0x05) instead of disconnecting. A bounded synthetic two-client harness now verifies both tab lists, a peer movement broadcast at the same entity id and position, and the leave broadcast over the real wire, and a decompiled-26.3 audit found no wire mismatch in the first play packets. Still pending: two-vanilla-client tab/position interoperability and the exact client disconnect evidence if joining still fails.
  - AC: two vanilla 26.3 clients see each other in tab list and at synced positions; a leave removes the tab entry within one tick on the remaining client; a plugin-cancelled join leaves no entry in `SharedState::players`; unit test covers join/leave event ordering.
  - Deps: §2 play state, §8 events; no gameplay prerequisite.
- [~] 7.2 Position/rotation tracking and movement validation. `Connection` now issues unique pending teleport ids, and only matching `teleport_confirm` packets are accepted. Movement and teleport positions go through finite checks, yaw normalisation, pitch clamping and a documented 64-block-per-tick bound; rejected values trigger a fresh server teleport (resync) instead of a kick. Normal `0x1e`/`0x1f` movement still reaches peers in the same tick. Truncated position/look/teleport bodies and stale teleport ids now have integration tests; only the vanilla-client resync run remains.
  - AC: only teleports issued by the server are confirmed; NaN/Inf and absurd deltas are rejected without desyncing other players; normal `0x1e`/`0x1f` movement reaches peers in the same tick; unit tests for truncated position/teleport bodies and stale teleport ids.
  - Deps: 7.1; 7.5 for authoritative entity state. Interaction reach checks in 7.7/7.8/7.15 depend on this.
- [x] 7.3 Client settings handling. `ClientSettings::decode` parses the shared `packet_common_settings` schema from serverbound config `0x00` and play `0x0e` (locale, viewDistance, chatFlags, chatColors, skinParts, mainHand, text filtering, server listing, particleStatus) with locale/enum/range validation, and each `Connection` stores the latest settings.
  - AC: settings are accepted in both states, invalid lengths/ranges disconnect cleanly, `chatColors` affects 7.4 components and `mainHand` affects 7.8, and viewDistance/particleStatus are stored but only consumed when §6 streaming and 7.13 land.
  - Deps: none; feeds 7.4, 7.8, 7.13.
- [~] 7.4 Chat packets, system messages, and broadcast rules. Inbound chat and plugin replacements now pass through `sanitize_chat_text`, which trims, strips control characters and `§`, and bounds text to 256 characters. `SharedState` has explicit `broadcast_chat`, `broadcast_system` and `broadcast_action_bar` paths: player chat keeps its `<name>` prefix, while plugin/console broadcasts are system messages, and `broadcast_message` remains as a backwards-compatible system alias. Still pending: a vanilla-client visual interoperability run.
  - AC: plugin cancellation suppresses the message and replacement text is what gets broadcast; only play-state clients receive it (sender included); message cap and control-character/`§` filtering are unit-tested; system messages never render as `<player>` chat; action-bar flag round-trips through NBT.
  - Deps: 7.1, 7.3 for colours; no inventory dependency.
- [~] 7.5 Entity registry and entity id allocation. `SharedState` now owns an `EntityRegistry`; login spawns a player entity with the vendored `minecraft:player` key and the login UUID, profile entity ids are reused across join/position/leave packets, position updates keep the registry in sync, and disconnect/plugin-rejection/leave remove the entity. `EntityRegistry::by_kind` adds deterministic type-index lookups. Still pending: tracked-by visibility and vendored numeric `minecraft:entity_type` ids.
  - AC: ids are unique with wrap protection, players reuse their profile entity id, despawn removes all references, duplicate/missing ids cannot panic a tick, and unit tests pin allocation/removal/type-index lookups.
  - Deps: 7.1; prerequisite for 7.7, 7.9, 7.11–7.15, 7.18, 7.22.
- [~] 7.6 Inventory model and slot updates. `axion_core::player::{ItemStack, PlayerInventory}` now models 36 main slots plus offhand, bounded counts, component bytes, held slot `0..=8`, and validated take/set operations. Still pending: cursor slot, 26.3 `Slot`/NBT wire layout, monotonic state ids, and the 0x12/0x14/0x6b/0x6e builders and dispatch.
  - AC: empty slots encode `itemCount = 0`; stack counts stay 1..64 (per-item cap where known); state ids increase monotonically; held slot stays 0..8; encode/decode round-trip tests with NBT components; a vanilla client hotbar switch is reflected server-side.
  - Deps: NBT codec and vendored item registry; required before 7.7 drops, 7.8 consumption, 7.10 creative mode, 7.14 potions/enchantments and 7.15 combat.
- [ ] 7.7 Block interaction and digging. Parse `block_dig` 0x29 (status, position, face, sequence), read block state through the §6 provider, check reach/dimension/gamemode, then send `acknowledge_player_digging` 0x04, `block_change` 0x08 and `block_break_animation` 0x05; drops go to 7.6.
  - AC: start/finish yields exactly one block update and one drop; cancelled events change nothing; malformed position/face/sequence disconnects cleanly; out-of-reach requests are ignored; tests use synthetic request bodies against a stub block provider.
  - Deps: 7.2, 7.5, 7.6, and a §6 block read/write API.
- [ ] 7.8 Item use and placement. Parse `block_place` 0x42, `use_item` 0x43 and `held_item_slot` 0x36; use held/offhand stacks, decrement counts outside creative, emit 7.6 slot updates, write the block through §6, and send `set_cooldown` 0x16 for timed items.
  - AC: empty-hand use is a no-op; one placement consumes exactly one item; creative mode (7.10) does not consume; cooldown prevents repeat-use spam; invalid hand/direction/cursor values are rejected without panic; integration test shows a placed block and updated hotbar in the client.
  - Deps: 7.2, 7.6, §6 block provider; 7.10 for creative exceptions.
- [~] 7.9 Health, damage, death, and respawn. `axion_core::player::PlayerState` now holds health/food/saturation/gamemode/position with bounded damage, healing, respawn baseline, finite movement checks and yaw/pitch normalisation. Still pending: packet dispatch, registry-backed damage ids, death-once logic and two-client integration.
  - AC: damage never yields negative health, death fires once, respawn restores a documented baseline and clears pending teleports, damage type ids come from the registry (no magic numbers), and a two-client test observes damage, death and respawn without a client disconnect.
  - Deps: 7.5, 7.6, 7.2 and §6 spawn/dimension data.
- [~] 7.10 Game mode switching. `PlayerState` now tracks a documented `GameMode`; still pending: command/permission integration, flight rules, and the 0x27/player-info/0x41 packet updates.
  - AC: survival creative-flight requests via `flying` 0x21 are denied; creative allows flight and free item use; tab list gamemode matches server state; unauthorised clients cannot switch modes; unit test pins packet bodies.
  - Deps: 7.6, 7.1, §9 command dispatcher/permissions.

### P1 — follow-up (after MVP)

- [ ] 7.11 Entity spawn/despawn packets for non-player entities. Use `spawn_entity` 0x01, `entity_destroy` 0x4e, `sync_entity_position` 0x23, `entity_teleport` 0x80 and the existing `play_spawn_entity`/`play_player_remove` builders; track visibility from `Connection::view_position`.
  - AC: an entity spawned once appears in a client's view, updates move it, destroy removes it, and no duplicate spawn is sent to the same viewer; tests assert ids/types against `data/26.3/protocol.json`.
  - Deps: 7.5, 7.2, §6 chunk streaming for visibility.
- [ ] 7.12 Entity metadata serialization. Implement the 26.3 `entityMetadata` loop with NBT-backed values and a per-kind field table registered alongside entity types.
  - AC: only registered fields are written, known kinds round-trip through `Writer`/`Cursor`, unknown kinds are skipped rather than crashing a tick, and a client renders the changed state (e.g. crouching/invisible), as verified by a smoke scenario.
  - Deps: 7.11, NBT codec, vendored registries.
- [ ] 7.13 Sound and particle events. Clientbound `sound_effect` 0x77, `entity_sound_effect` 0x76, `world_particles` 0x30 and `world_event` 0x2f, with ids from vendored sound registries and `particleStatus` from 7.3.
  - AC: events are broadcast only to players in range, minimal particle status drops cosmetic packets, unknown ids are ignored with a warning, and builders have round-trip tests.
  - Deps: 7.2, 7.3, 7.5, registries.
- [ ] 7.14 Effects, potions, and enchantments. Tick effect durations on players/entities; send `entity_effect` 0x87 and `remove_entity_effect` 0x4f; store potion/enchantment data as item components via 7.6.
  - AC: effect ids come from the vendored effect/enchantment registries, expiry removes the effect exactly once, drinking/consuming a potion updates the stack, and malformed component NBT cannot poison inventory state.
  - Deps: 7.6, 7.5, 7.9, NBT codec.
- [ ] 7.15 Combat mechanics. Serverbound `attack` 0x01 and swing 0x7b, damage through 7.9, knockback via `entity_velocity` 0x67, `set_cooldown` 0x16, and reach/critical checks from 7.2.
  - AC: one attack applies at most one damage event per swing cooldown, self-hit and out-of-reach hit are rejected, death integrates with 7.9 once, and a two-client test verifies damage/knockback/death.
  - Deps: 7.2, 7.5, 7.6, 7.9 (and 7.12 for visual feedback).
- [ ] 7.16 Scoreboards and teams. `scoreboard_objective` 0x6c, `scoreboard_display_objective` 0x64, `scoreboard_score` 0x70 and `teams` 0x6f with std-only state and §9 commands as the writer.
  - AC: join sends current objectives/scores/teams to late joiners, leave cleans up members, incremental updates do not resend whole snapshots, and unit tests cover action encoding.
  - Deps: 7.1, §9 permissions/commands.
- [ ] 7.17 Boss bars. Send/update/remove `boss_bar` 0x09 from server-side state.
  - AC: add, health change and removal produce the correct actions; bars are visible to all play-state clients or a named subset; no stale bar after player leave.
  - Deps: 7.1; 7.5 only if linked to an entity.

### P2 — long tail / research

- [?] 7.18 Basic mob AI research. Define a bounded, std-only tick budget and decide which 26.3 entity types get simple wander/target behaviour versus no AI; document vanilla-parity gaps before coding pathfinding.
  - AC: a design note lists entity kinds, tick rate, CPU/memory budget and required block-query hooks; a prototype never exceeds the budget in a benchmark.
  - Deps: 7.5, 7.11, 7.12, §6 block queries and tickable chunks.
- [ ] 7.19 Advancements and statistics. Emit `advancements` 0x85 and `statistics` 0x03 from server-side counters, persisted through §5 player data.
  - AC: late joiners receive completed advancements, counters survive reconnect, unknown criteria are ignored, and NBT payloads round-trip in tests.
  - Deps: 7.1, §5 player data storage.
- [ ] 7.20 Map data. Build `map` 0x34 packets and NBT map data plus matching item components.
  - AC: map item in 7.6 renders in a vanilla client, updates are incremental and bounded, and data loads from §5 without panics on corrupt files.
  - Deps: 7.6, NBT codec, §5 persistence.
- [?] 7.21 Redstone/block entity behavior. Research 26.3 `tile_entity_data` 0x06, `block_action` 0x07 and `block_change` 0x08 semantics and a cheap scheduler; scope an MVP subset before implementation.
  - AC: research note identifies supported block entities, update ordering and save format; prototype stays inside the tick budget and survives chunk unload/save.
  - Deps: 7.7/7.8, §6 chunk storage, tickable chunks and §5 persistence.
- [ ] 7.22 Vehicle and riding state. Handle `vehicle_move` 0x22, `steer_boat` 0x23 and clientbound `set_passengers` 0x6d/`move_minecart` 0x38/`vehicle_move` 0x3a with validated passenger links.
  - AC: enter/exit updates all viewers, passenger movement cannot teleport others, invalid passenger ids are rejected, and a two-client ride test passes.
  - Deps: 7.5, 7.11, 7.12, 7.2.

### Dependency order and shared acceptance criteria

- MVP critical path: 7.1 → 7.5 → 7.6 → 7.7/7.8 → 7.9 → 7.15. Inventory (7.6) lands before item use/placement (7.8), drops (7.7), potions/enchantments (7.14) and combat (7.15); entity ids (7.5) and validated position (7.2) before any interaction; health (7.9) before combat and respawn.
- Cross-section inputs: §6 supplies block read/write, spawn/dimension and chunk-visibility APIs; §5 supplies player-data persistence for 7.6/7.19/7.20; §9 supplies commands/permissions for 7.10/7.16/7.17; §4 owns the Rust smoke harness. 7.3 is independent but gates cosmetic filtering in 7.13.
- Every new serverbound id is a named constant in `axion-protocol`, checked against `data/26.3/protocol.json`; parsers consume exactly the schema and fail with a clean disconnect, never a panic.
- Every new clientbound packet has a builder plus a `Cursor` round-trip unit test; registry ids use `registry_index` instead of hard-coded numbers.
- Per-player state stays on `Connection`/core structs behind the existing locks; gameplay mutations go through `EventRegistry` and honour cancellation; no new threads or crates.
- MVP exit: a Rust-only two-synthetic-client smoke run joins, exchanges settings, moves, chats, breaks and places a block, changes inventory, takes damage, dies and respawns on stock 26.3 protocol 777 without client disconnect errors or server panics.

---

## 8. Plugin API and extensibility

Owner: plugins agent

ABI guardrail: `AXION_ABI_VERSION == 1` is frozen (struct sizes/offsets pinned in `axion-api/src/abi.rs`). All work below must be additive: new capability bits, new event ids/field ids, sidecar manifests, and `AxionHostApiV1::get_api` extensions. Never resize/reorder `AxionStr`, `AxionBytes`, `AxionEventContext`, `AxionHostApiV1`, or `AxionPluginV1`, and never mutate an existing event payload layout. Items marked **ABI v2** are the only exceptions.

### Implemented baseline — keep stable

- [x] Stable C ABI descriptor and lifecycle — `AxionPluginV1`/`export_plugin!` in `axion-api`, `dlopen(RTLD_NOW | RTLD_LOCAL)` loader in `axion-core/src/plugins.rs`.
- [x] Event registration and cancellation — `EventRegistry` priority order, `EventControl`, `host_subscribe`/`host_unsubscribe`.
- [x] Packet payload replacement events — `EVENT_PACKET_INBOUND`/`EVENT_PACKET_OUTBOUND` with `FIELD_PACKET_PAYLOAD`; bridge captures replacements per handler.
- [x] Example hello and event plugins — `examples/hello-plugin` (macro) and `examples/event-plugin` (raw host table).

### MVP / P0 — before the server can be called plugin-capable

- [x] **P0 · ABI version negotiation and capability flags.** Descriptor validation rejects `min_host_abi > AXION_ABI_VERSION` and unknown required flags with named log lines before `on_load`; `host_capabilities()` returns only implemented bits (`AXION_CAP_PLAYER_API` remains clear); `get_api` validates names/slices, returns `AXION_UNSUPPORTED` for unknown names, and `AXION_VERSION_MISMATCH`/`AXION_INVALID_ARG` for explicit mismatch/invalid input. Tests: `axion-core/plugins` descriptor/version/flag/get_api/capability checks.
  - ABI: v1-safe — no frozen struct/layout changes.
- [x] **P0 · Safe string/byte slice helpers across FFI.** Added checked helpers in `axion-api/src/util.rs` (`str_from_axion_checked`, `bytes_from_axion_checked`, `validate_axion_slice`) that reject null-with-nonzero-length, oversized lengths, and invalid UTF-8 with `AXION_INVALID_ARG`; existing `str_from_axion`/`bytes_from_axion` keep v1 fallback behavior. Host FFI paths (`host_log`, `host_replace_field`, `host_get_api`) validate inputs before use. Tests: `axion-api` util invalid-slice coverage and `axion-core` invalid FFI/context rejection.
  - ABI: v1-safe — `AxionStr`/`AxionBytes` layout unchanged.
- [~] **P0 · Plugin error isolation and panic containment.** Native `EventRegistry` handlers run in `catch_unwind`, log `plugin_id + event_id`, continue dispatching, and disable plugins after a configurable failure budget. C ABI dispatch in `axion-core` catches handler panics, logs, and disables offending plugins; host validates event context size/version/magic/host pointer/field id before `replace_field`. `export_plugin!` entry points catch Rust panics and return `AXION_ERR`. **Limitation:** workspace release profile is `panic = "abort"` (`Cargo.toml`), so panic containment is effective for Rust/catch_unwind paths but cannot contain foreign unwinds across FFI; full foreign-unwind containment requires ABI v2/process isolation. Tests: registry isolation/disable, export macro panic catch, C handler disable/continuation.
  - ABI: v1 behavior hardened without frozen struct changes.
- [ ] **P0 · Plugin permission scopes.** Host-enforced capability grant per plugin id, distinct from player permission nodes in §9.
  - Acceptance: scopes (`event.subscribe`, `packet.intercept`, `player_api`, `commands.<name>`, `storage.<namespace>`, `data_dir.<namespace>`) are declared in config/manifest, never self-granted by a plugin; every host service and command registration checks the caller's plugin handle; denial returns `AXION_UNSUPPORTED`/`false` (never fake success); test that a plugin without `player_api` cannot resolve/send/disconnect even after `AXION_CAP_PLAYER_API` is advertised, and that disabling a plugin revokes all its scopes.
  - ABI: v1-safe when scopes live in sidecar config and are checked by the host; adding a scope field to `AxionPluginV1` requires **ABI v2**.
- [x] **P0 · Command registration API for plugins.** `PluginContext::commands()` (Rust) and `get_api("axion.commands.v1")` (C) register `(namespace, name, permission_node, handler)` through the shared §9 dispatcher; handlers receive source, parsed args and raw input, then return a typed status/reply. Duplicate names, built-in shadowing and cross-plugin handles are rejected; disabling a plugin removes all its registrations. The example plugin registers `/helloplugin`, and the smoke test invokes it from console and chat.
  - Acceptance: `PluginContext::commands()` (Rust) and `get_api("axion.commands.v1")` (C) register `(namespace, name, permission_node, handler)`; handlers receive source (`Player(handle)`/`Console`), parsed args, and raw input, and return a typed result/status; duplicate or unnamespaced built-in names are rejected; all registrations are removed on `on_disable`; §9 checks permissions before invoking handlers; example plugin registers `/helloplugin` and passes a smoke test from both console and chat.
  - ABI: v1-safe via `get_api` with borrowed strings/handles. New command/suggestion C events may be added as new ids + new `#[repr(C)]` structs; changing `AxionEventContext` would be **ABI v2**.
- [x] **P0 · Event catalogue documentation.** `EVENT_CATALOGUE.md` lists every `EVENT_*` id and `PK_*` kind, each `#[repr(C)]` payload, the field-id matrix, cancellation semantics, priority/registration order, append-only id rules and dispatch affinity; `axion-api/tests/event_catalogue.rs` flags any public event/packet constant missing from the table or any duplicate numeric id.
- [ ] **P0 · Rustdoc API reference.** Generate the Rust plugin and embedding API reference from Rustdoc comments, not from a parallel hand-written document.
  - Acceptance: `cargo doc --no-deps --workspace` succeeds with no broken intra-doc links; every public type/function in `axion-api`, `axion-core`, and `axion-protocol` has a `///` comment; key plugin usage examples are doc tests; `PLUGINS.md` links to the generated Rustdoc output instead of duplicating signatures.

### MVP / P1 — first hardening and ergonomics pass

- [ ] **P1 · ABI negotiation follow-through for the player API.** Advertise and implement `AXION_CAP_PLAYER_API` without losing v1 compatibility.
  - Acceptance: a v1 `get_api("axion.player.v1")` interface provides `player_name`, `send_message`, `disconnect`, and UUID/position lookup using borrowed strings and handles; `HostServices` in `export.rs` stops returning hard-coded defaults when the capability is present; `event-plugin` logs a name resolved through the API; when the capability is absent, all calls return `AXION_UNSUPPORTED`.
  - ABI: v1-safe through `get_api`; no change to `AxionHostApiV1` fields.
- [ ] **P1 · Per-plugin data directories.** Isolated, sanitized storage roots keyed by plugin id.
  - Acceptance: default root `plugin-data/<id>/` (configurable), id restricted to `[a-z0-9_.-]` with no separators or `..`, directories created `0700` on Unix; config/storage APIs cannot escape the root; layout coordinated with §5 but API owned here; test rejects traversal ids and verifies two plugins cannot read each other's namespace.
- [ ] **P1 · Configuration API for plugins.** Typed, namespaced settings with safe reload behavior.
  - Acceptance: get/set for string/int/bool with schema version and validation callback; values live under the plugin data dir and are written atomically; reload either re-runs `on_enable` hooks or reports "restart required" (no silent half-applied state); `AXION_BUFFER_TOO_SMALL`/`AXION_INVALID_ARG` used for undersized C buffers; unit tests for invalid values and atomic write failure.
- [ ] **P1 · Storage API for plugins.** Bounded key/value and blob storage behind `get_api`, not raw filesystem paths.
  - Acceptance: keys namespaced by plugin id, default quotas (e.g. 1 MiB config / 16 MiB blobs, configurable), atomic writes with temp-file + rename, corrupt-file recovery to `.bak`, explicit `AXION_ERR` on quota violation, and all handles canceled on plugin disable; test crash/rename failure and quota enforcement.
- [ ] **P1 · In-process Rust plugin API improvements.** Ergonomic extensions that do not break existing implementors.
  - Acceptance: `PluginContext` gains `config()`, `storage()`, `scheduler()`, `commands()`, `permissions()`, and `plugins()` accessors via default methods/new traits with blanket impls; `NoopServices` and `()` stay usable; existing example plugins compile unchanged; a native example uses scheduler + config + a command; no ABI types touched.
- [ ] **P1 · Scheduled task API.** Build on the existing one-shot `host.schedule`/`cancel_task` path.
  - Acceptance: Rust `Scheduler::after_ticks`/`every_ticks`/`cancel` with owner tagging, deterministic ordering by `(due_tick, plugin_id, task_id)`, bounded due queue, and cancellation on disable/shutdown with no callback after teardown; C repeating tasks exposed through `get_api("axion.scheduler.v1")` rather than new host-table fields; test two plugins scheduling tasks and one being disabled mid-queue.
- [ ] **P1 · Plugin dependency declarations and load ordering.** Deterministic load plan before any `on_load` runs.
  - Acceptance: sidecar manifest declares `depends = ["id@^1.0"]`, `optional-deps`, `load-after`, and `conflicts`; loader builds a DAG, rejects cycles/missing/incompatible versions with actionable errors, and enables plugins in topological order with path/name as tie-breaker; failure of a dependency prevents dependents from enabling; tests cover diamond dependency, cycle, and optional missing dep.
  - ABI: v1-safe via sidecar manifests; embedding dependency metadata in `AxionPluginV1` requires **ABI v2**.
- [ ] **P1 · Plugin-to-plugin messaging.** Namespaced channels with backpressure and clear lifetimes.
  - Acceptance: Rust typed channels and C byte-message `get_api("axion.messaging.v1")`; bounded queues with documented drop-oldest behavior and a counter for drops; sender/recipient namespaced by plugin id; messages never cross server instances (current weak `HostState`/thread-local host guard); endpoints unsubscribed on disable; two-plugin example passes.
- [ ] **P1 · Plugin reload support (soft reload in v1).** Lifecycle restart without breaking the "no `dlclose`" rule.
  - Acceptance: native plugins can be disabled, dropped, and reloaded with exactly one live subscription/task/command set; `cdylib` plugins may be disabled/re-enabled in place but statics may persist and the docs must say "hard reload requires restart"; no second `on_load` without matching `on_unload`; test that a soft reload does not duplicate handlers or stale handles.
  - ABI: full hot swap with `dlclose`, destructor ordering, and symbol re-resolution requires **ABI v2** (as noted in `PLUGINS.md`).

### Follow-up / P2

- [ ] **P2 · Plugin tick/event timeouts.** Cooperative budgets now, preemption later.
  - Acceptance: per-event and per-tick budgets from config, measured with `Instant`; slow handlers logged with plugin id and event id, plugin marked unhealthy after repeated overruns, and `EventControl::deadline_ns()` available for cooperative bail-out; test with a sleeping native handler. A blocking foreign callback cannot be interrupted in-process; forced preemption requires worker/process isolation and an **ABI v2** thread-affinity/error contract.
- [ ] **P2 · Scheduler with sync/async split.** Separate main-tick work from bounded worker work.
  - Acceptance: `Scheduler::sync()` runs on the tick thread, `Scheduler::worker()` on a bounded Rust thread pool; new `AXION_CAP_ASYNC_TASKS` bit advertised only when the pool exists; worker callbacks require `Send` userdata in Rust and documented ownership in C; cancellation is idempotent with defined "already dequeued" race; test that worker tasks never run on the tick thread and that shutdown drains them.
  - ABI: v1-safe via capability bit + `get_api`; changing `AxionTaskCallback` or `AxionEventContext` requires **ABI v2**.

### Requires ABI v2 — do not mutate v1 to implement

- [ ] **ABI v2 · Hard dynamic plugin reload/unload.** Explicit `dlclose`, destructor order, and thread-affinity guarantees before libraries are unloaded; all live subscriptions, tasks, commands, and borrowed pointers must be provably dead first.
- [ ] **ABI v2 · Any frozen-struct change.** Adding fields to `AxionStr`, `AxionBytes`, `AxionEventContext`, `AxionHostApiV1`, or `AxionPluginV1` (including mandatory dependency/permission/data-dir fields) — use sidecar manifests and `get_api` in v1 instead.
- [ ] **ABI v2 · Owned/async payloads that outlive a call.** Requires explicit ownership/lifetime flags in the ABI; v1 pointers are borrowed for the call only.
- [ ] **ABI v2 · Preemptive containment of foreign callbacks.** Requires a callback contract that permits host-side cancellation or process isolation; v1 `extern "C"` callbacks are synchronous and trusted not to block or unwind.

---

## 9. Commands, permissions, and administration

Owner: plugins agent

Scope: this section owns the host-side dispatcher, permission model, and admin commands. Plugin-side registration is §8. No §9 item changes frozen v1 ABI structs: keep command state in Rust and expose it to C plugins through `get_api("axion.commands.v1")`. If C plugins ever need command/suggestion events, add new event ids and new `#[repr(C)]` structs (additive); only changing `AxionEventContext` or `AxionHostApiV1` would force **ABI v2**.

Current state: console and chat share `CommandDispatcher` with `backup`, `deop`, `health`, `help`, `kick`, `list`, `log`, `op`, `restore`, `say`, `stop` and `tps`; chat slash-commands are routed through the same dispatcher. A host-enforced permission graph, versioned `ops.json`, and a redacted JSON-lines audit log are wired into every invocation.

### MVP / P0

- [x] **P0 · Built-in command dispatcher.** Single `CommandDispatcher` shared by console and players; trimming, leading `/`, duplicate-name rejection, stable help, permission-filtered visibility, mixed-source tests and §8 plugin command registration are implemented.
  - Acceptance: input is trimmed, optional leading `/` removed, and resolved against built-ins plus §8 plugin commands; unknown commands return a consistent "Unknown command" message to the sender; every execution goes through one permission check before any side effect; `CommandSource` is `Console | Player(handle)`; unit tests cover empty input, leading slash, duplicate names, and permission denial.
- [x] **P0 · Permission groups and inheritance.** Host-enforced node model used by every command; `permissions.json` supports `default`, `groups`, `users`, parent inheritance, `axion.command.*`/`axion.plugin.*`/`*` patterns, explicit-deny precedence, cycle rejection, and console root.
  - Acceptance: nodes `axion.command.<name>` and `axion.plugin.<id>.<cap>`; `permissions.json` defines `default`, `groups`, `users` with cycle detection and explicit-deny-overrides-allow; console is root by default; missing node denies; plugin handlers cannot grant nodes to themselves; test inherited allow, explicit deny, cycle rejection, and console vs player.
- [x] **P0 · Operator JSON storage.** Versioned `ops.json` is loaded at startup, keyed by canonical UUID with cached name and level 1–4 presets, written atomically with `0600`, and recovers from `.bak` with a warning. `/op` and `/deop` are UUID-only writers; rename updates the cached name.
  - Acceptance: versioned JSON keyed by player UUID with cached name and level→preset mapping; atomic writes, `0600` on Unix, corrupt/missing file recovers from `.bak` with a warning; file permissions/ownership requirements coordinated with §3 (security owner); `/op`/`/deop` are follow-up writers, never client-supplied identity; test offline-mode UUID derivation and rename handling.
- [x] **P0 · `/help`, `/stop`, `/say`, `/list`, `/kick`.** All five work from console and chat through the shared dispatcher, with permission-filtered help and kick reasons sanitized by `auth::sanitize_disconnect_reason`. `/op` and `/deop` are also available for persistent operator management.
  - Acceptance: `/help [command]` lists only commands visible to sender; `/stop` requires `axion.command.stop` and calls the existing graceful shutdown path; `/say` broadcasts as server via system chat and is audit logged; `/list` shows online players; `/kick <target> [reason]` uses `SharedState::disconnect_player` with sanitized reason; all five work from console and chat with permission-filtered output.
- [~] **P0 · Console command parity.** Console and players hit the same dispatcher and smoke tests cover the shared path. Still pending: console-only/player-only command policies.
  - Acceptance: every built-in command is callable from `CommandSource::Console`; player-only commands fail with a clear console message; console-only commands are denied from chat; output routed to console log or player system chat; smoke test executes the P0 set from both sources.
- [x] **P0 · Audit log for privileged actions.** Every command invocation appends a redacted JSON line to `logs/audit.jsonl` with timestamp, source, UUID/name, command, args, decision and result; failed writes are logged. Size-based rotation keeps five files. `/ban` entries will be added when the P1 ban store lands.
  - Acceptance: append-only structured entries with timestamp, source, uuid/name, command, args (secret-like args redacted), permission decision, and result; `stop`, `say`, `kick`, `ban`, `op`, and plugin command invocations are logged; failed permission attempts are logged; rotation/log destination coordinated with §10 but event schema owned here; test that redaction works and a failed write is reported.

### MVP / P1

- [ ] **P1 · Argument parsing and suggestions.** Typed, bounded, permission-filtered arguments.
  - Acceptance: parser supports quoted strings/escapes, player name/UUID/prefix selector, bounded int/float, enum, and greedy message; malformed/UTF-8 input yields a usage error, never a disconnect; suggestions use the 26.3 suggestion packet ids verified against `data/26.3/`, are permission-filtered, rate-limited, and do not execute commands; unit tests for quoting, out-of-range numbers, and suggestion ordering.
- [ ] **P1 · `/tp`, `/give`, `/gamemode` with explicit capability gating.** Command surface now, behavior when gameplay APIs exist.
  - Acceptance: MVP parses and permission-checks arguments and validates item/gamemode names against vendored registries; if §6/§7 movement, inventory, or game-mode APIs are absent, return "not available yet" without changing state; follow-up implements real behavior against those APIs; tests cover valid/invalid ids and the unsupported path.
- [ ] **P1 · `/ban` and unban with persistent ban store.** Identity-based moderation independent of online state.
  - Acceptance: `bans.json` stores UUID (with name cache) and reason, written atomically with `0600`; banned UUIDs are rejected at login before `EVENT_PLAYER_JOIN`; `/unban <target>` removes entries; aliases cannot bypass; audit logged; test ban→rejoin rejection→unban→rejoin in offline mode.
- [ ] **P1 · Command cooldowns and rate limits.** Abuse control per source and command.
  - Acceptance: per-`source + command-node` cooldowns and a global command rate limit from config; permission check runs before per-command cooldown so denied attempts do not consume that budget; the global rate limit still applies to all requests to prevent probing; `axion.cooldown.bypass` skips cooldown only; suggestions share the rate limiter; test two players, console exemption policy, and reset on disconnect.
- [ ] **P1 · Command aliases.** Namespaced shortcuts that cannot escalate permissions.
  - Acceptance: alias file maps alias → canonical command + prebound args; plugin aliases prefixed with plugin id; cycle detection and conflict rejection at registration; permission is checked on the expanded command, not the alias; `/help` shows canonical name; test alias with prebound args and alias-to-denied-command.

### Follow-up / P2

- [ ] **P2 · Remote admin API research.** Design only; no listener in MVP.
  - Acceptance: written threat model comparing vanilla RCON, authenticated local Unix socket, and TLS-authenticated TCP; defines permission mapping, rate limiting, audit integration, secret rotation, and failure messages; explicitly does not reuse the plugin ABI or accept plaintext credentials; reviewed by security owner before any code.
- [ ] **P2 · Localization framework.** Message keys instead of hard-coded English.
  - Acceptance: dispatcher and built-ins emit keys (e.g. `command.unknown`, `command.kick.reason`) with `en_us` fallback; per-player locale read from client settings when §7 exposes it; plugin translations namespaced by plugin id; switching locale changes command feedback and missing keys fall back; test missing key and plugin namespace collision.

---

## 10. Observability and operations

Owner: ops agent

Baseline: the original `SharedState::log` was an unconditional `println!` with hard-coded levels and no filtering, metrics, health, rotation or crash handling. `axion-core/src/observability.rs` now supplies dependency-free `LogLevel`/`LogFormat`, text/JSON formatters, a thread-safe `LogSink` with stdout/stderr/memory writers and a bounded record ring, secret redaction, atomic metrics, and health snapshots. Sinks live in `axion-core` with `std` only — no logging or metrics crates.

**MVP / P0:**

- [x] **P0.0 Basic timestamped log output** (existing `SharedState::log`; evolves through P0.1–P0.3).
- [~] **P0.1 Log levels configurable at runtime.** `log-level` and the `log <level>` command change the sink at runtime, and legacy levels map to error/warn/info/debug/trace. `LogSink::log_if`/`log_fields_if` avoid formatting disabled records. Still pending: converting all call sites to lazy formatting and tagging plugin lines with a real plugin id rather than `source=plugin`.
  - **AC:** debug lines are absent by default and appear after `log debug`; changes take effect without restart; no message formatting occurs when the level is disabled (counting-allocator test).
- [x] **P0.2 Structured JSON logging option.** `log-format = text|json`; hand-written JSON escaping, UTC RFC 3339 millisecond timestamps, `level`, `thread`, `target`, `msg`, `version`, structured fields and §3 redaction are implemented and unit-tested.
  - **AC:** every emitted line parses as exactly one JSON object; plugin strings containing newlines/quotes stay on one line; no known secret field ever appears; escaping unit tests pass.
- [x] **P0.3 Configurable log destinations and rotating logs.** `log-destination = stdout|stderr|file` selects `StdoutWriter`, `StderrWriter` or `RotatingFileWriter`; `log-file`, `log-max-bytes` and `log-keep` control a mutex-guarded append file with `path.N` rotation capped at `log-keep` (default 10 MiB/3 files, mode `0600`). `color = auto|always|never` uses libc `isatty`: both `auto` and `always` require a real terminal (so pipes/files stay escape-code free), `always` additionally ignores `NO_COLOR`; JSON, custom formatters and file destinations are never colored. `SharedState::reopen_log` supports reload/external rotation.
  - **AC:** tests cover `path.1`/`path.2` rotation with all lines retained, four concurrent writers losing no lines, redirected-file descriptors producing no ANSI, JSON sink color suppression, and reopen after external file replacement.
- [~] **P0.4 Metrics file output and core counters.** Shared atomic metrics now cover accept/reject, packets/bytes in/out, ticks, connected players, saves, auth and plugin failures; `logs/metrics.txt` is written atomically every 100 ticks with deterministic Prometheus text and tick-time average/max. Still pending: `axion_chunks_loaded`, scripted 10-client counter verification, and an allocation-free hot-path test.
  - **AC:** the file exists within 100 ticks of boot; counters are monotonic and match a scripted 10-client session; counting per-packet updates adds no allocations.
- [~] **P0.5 Health checks.** Lifecycle state, stalled-tick detection and a reason are tracked by `HealthMonitor`; `logs/health.txt`, `logs/metrics.txt` and the `health` command are wired on the metrics cadence. A deterministic server tick test injects a stall over five tick durations, asserts the reason is present in the health snapshot and `health.txt`, then asserts automatic recovery on the next tick. Still pending: last-successful-save age, plugin-failure and listener-state inputs.
  - **AC:** a stalled tick marks degraded within 5 missed ticks and recovers automatically; the degraded reason is present; MVP health checks open no socket.
- [x] **P0.6 Startup/shutdown timing breakdown and error codes.** `TimingSummary` records bounded, ordered millisecond phases for config, data preparation, registries, plugins, bind, the first tick, disconnect and plugin shutdown. The binary records config loading, including on invalid-config exit; `Server::run` records each executed startup phase and `Server::shutdown` logs one `timing:` line after graceful or failed startup. Stable exit codes and startup failure diagnostics remain unchanged.
  - **AC:** tests verify bounded phase recording and formatting, and failure-injection tests assert the documented bind/plugin/data codes; the full smoke suite still covers startup failure scenarios.
- [x] **P0.7 Crash reports with minimal environment details.** `axion-server` installs a panic hook that writes an atomic `crash-<unix-ms>.txt` with version/protocol, OS/arch, the build-time compiler version from `build.rs` (`AXION_RUSTC_VERSION`), the declared `rust-version`, tick, player count, uptime and the redacted bounded log ring; addresses are stripped unless `RUST_BACKTRACE` is set and report failures are ignored. Induced-panic tests assert the report contents and that an unwritable `logs/` path cannot recurse into another panic.
  - **AC:** an induced panic produces a complete report and nonzero exit; no token, secret or session URL appears; a report-write failure cannot panic recursively.

**Follow-up / P1–P2:**

- [x] **P1.1 Metrics endpoint.** `metrics-port = 0` disables by default; a nonzero port binds `127.0.0.1` on a named `axion-metrics` thread serving `/metrics` and `/health` from the same in-memory snapshot published to `metrics.txt`. Requests are capped at 8 KiB per line / 16 KiB total, responses at 1 MiB, requests are GET-only with one request per connection, and `metrics-token` enables constant-time bearer or `X-Axion-Token` authentication. Non-loopback binds are not supported, so no opt-in is needed.
  - **AC:** tests verify shared text is served, health reflects the live snapshot, wrong tokens/methods/paths are rejected, oversized requests return 431, and oversized responses are truncated; the endpoint joins on shutdown.
- [ ] **P1.2 Profiling hooks.** Optional per-phase tick timers (events, plugins, keep-alive, broadcast) exported as extra metrics and as sampled spans for plugins; disabled by default via `profile = true`.
  - **AC:** recorded phase times sum to no more than wall tick time; enabling profiling does not change gameplay behaviour; overhead stays below 1% when enabled and is zero when off.

---

## 11. Performance and scalability

Owner: ops agent

Baseline: the workspace is dependency-free, and `[profile.release]` already sets `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`. Current hot paths allocate: `FrameDecoder::next_frame` returns an owned `Vec`, `write_frame`/`frame_packet_compressed` build fresh frames, `SharedState::broadcast` clones the body per player, `players()` clones the whole Vec, and the tick loop calls `format!` while logging. Measure first; all fixes stay in `std` + zlib/`libc` FFI.

**MVP / P0:**

- [x] **P0.0 Dependency-free Rust workspace** (keep; every item below must preserve it).
- [~] **P0.1 Benchmark suite and regression tracking (do first).** `axion-tools/src/bin/bench.rs` adds a dependency-free `bench` binary with documented `--help`: loopback `status-ping` burst (`127.0.0.1:0`, real 26.3 framing), synthetic N-client login/chat/movement workload (smoke-harness framing patterns), tick p50/p99/max via `Instant`, RSS from `/proc/self/statm` on Linux, and a bench-only counting allocator. `--mode baseline` writes `bench/results/baseline.{json,txt}`; `--mode check` writes `latest.{json,txt}`, reads `baseline.json`, and fails when p99 tick (median of per-run p99s) exceeds the baseline by >10%. Reports carry rustc version, commit hash, host/kernel/CPU metadata, config, allocation deltas and RSS.
  - [x] **AC evidence (2026-11-30, host `m70q-gen5`, 4 CPUs, rustc `1.100.0`, commit `05b65bf3e2a165f8483be31b19f23c13a8ea0044`):** release baseline p99 tick `57,038 ns`; two check runs `55,127 ns` (-3.3%) and `54,022 ns` (-5.3%), both PASS; a deliberately lowered baseline (`p99_ns = 1000`) makes check FAIL with exit 1. `jq . baseline.json` and `jq . latest.json` succeed. `cargo fmt --all -- --check`, `cargo test --workspace` (6 new bench unit tests), `cargo build --release --workspace`, and `cargo doc --no-deps --workspace` pass. `--help` documents all arguments and bounds.
  - [x] **CI-ready artifacts:** `bench/results/baseline.json` is produced from this commit and has a stable schema (`schema: 1`) with `config` and `environment` objects; §4's Cargo-only CI can consume it without new dependencies (no CI files were changed here). Results are runtime artifacts, not source edits; the integrator should commit `baseline.json`.
  - [~] **Limitation:** the N-client workload is an in-process representative wire-level harness, not the shipped `axion-server`; it omits 32 registry frames, encryption and real chunk/config delivery, and its tick timings describe the harness rather than the server loop. Genuine multi-client server ticks need server-side instrumentation outside this TODO slice, so P0.1 stays `[~]` even though the suite and regression gate pass. The counting allocator is compiled only into `bench` and counts process-wide allocation deltas around measured sections; RSS is Linux-only (`null` elsewhere).
- [ ] **P0.2 Avoid allocations in the tick loop.** Iterate players under one `RwLockReadGuard` instead of cloning the Vec; build broadcast bodies once and pass `&[u8]` through `send`; gate `format!` behind §10's level check; reuse a scratch `Vec` in `Server`.
  - **AC:** zero heap allocations per empty tick (counting-allocator test); 50-player tick p99 < 2 ms on the benchmark host; keep-alive/chat behaviour unchanged.
- [ ] **P0.3 Zero-copy packet parsing where practical.** Let `FrameDecoder` expose borrowed `&[u8]` frames and parse with `Cursor` without `to_vec()`; retain owned copies only when a plugin intercept needs them (§8).
  - **AC:** status ping, keep-alive ack and position updates complete with no packet-body copy; tests prove borrowed cursors cannot outlive the frame buffer.
- [ ] **P0.4 Pooled buffers for hot packet paths.** Per-connection reusable read and frame-scratch buffers plus a byte-bounded global pool (`pool-max-bytes`) returned on drop; remove per-packet `vec![0; N]` from `read_packet`.
  - **AC:** 10k packets produce < 1k allocations in the counting allocator; the pool never exceeds its byte cap; no stale bytes leak between connections.
- [ ] **P0.5 Per-client compression state reuse.** Replace one-shot `compress2`/`uncompress` with zlib `deflateInit2_`/`inflateInit2_` streams held in `Connection`, reused per frame and ended in `Drop` (`deflateEnd`/`inflateEnd`); preserve `MAX_FRAME_LEN` and threshold semantics; add `compression-level` 0..9.
  - **AC:** byte-for-byte parity with current `frame_packet_compressed` at threshold boundaries; no zlib state leak over 10k frames; per-connection memory stays under a documented cap.
- [ ] **P0.6 Bounded task queues and accept-loop fairness.** Cap concurrent connections (`max-connections`) and plugin tasks (`max-tasks`) via `sync_channel`/fixed scheduler tables; temporarily stop accepting when full and answer status with "server full"; keep named, capped client threads.
  - **AC:** 1000 rapid connects cause no OOM or tick stall; excess clients get a clean "server full" response; thread count stays bounded and fairness is asserted by test.
- [ ] **P0.7 Release profile tuning (verify, then adjust).** Keep `panic = "abort"`, `strip = true`, `codegen-units = 1`; evaluate `lto = "fat"`, `debug = 0`, `incremental = false`; record binary size, cold start and benchmark deltas without breaking §10 crash reports.
  - **AC:** release builds with `--locked --offline`; size/startup/timing changes are documented and within budget; no debug sections in the shipped binary.
- [x] **P0.8 Load test harness with synthetic clients.** Rust `axion-loadgen` binary using `axion-protocol` framing: configurable client count, ramp rate, chat/movement rate and keep-alive responses; reports connect success, disconnect reasons, client-loop ticks, observed server-tick spans and byte counters feeding §10 metrics. The checked-in smoke/acceptance config reproduces the workload; the integration test covers short unencrypted and encrypted+compressed runs against an embedded server.
  - **AC:** 50 synthetic clients complete login + 60 s of traffic with zero unexpected disconnects; no external crates; results reproduce from a checked-in config.

**Follow-up / P1–P2:**

- [ ] **P1.1 Chunk cache tuning.** Shared template for identical empty spawn chunks plus a byte-bounded LRU (`chunk-cache-chunks`, `chunk-cache-bytes`) with deterministic eviction; expose hit/miss counters to §10.
  - **AC:** 50 joins do not rebuild 50 identical chunk payloads; eviction never exceeds the byte cap; hit rate is visible in metrics.
- [ ] **P1.2 Entity spatial index.** Spatial hash grid for entity/player visibility once §7 exposes entity positions; replace the current O(n²) `for other in players()` broadcast with a query by view position.
  - **AC:** 100 moving players cost O(k) per player where k is neighbours; no stale entries on disconnect; benchmark shows reduced CPU at scale.
- [ ] **P1.3 Memory leak checks for plugin loads.** RSS sampling over repeated native-plugin register/reload cycles (§8) plus dlopen/dlclose handle accounting; warn when RSS grows > 5% over baseline after idle cycles.
  - **AC:** 100 reload cycles stay within the RSS budget; no leaked host handles; the report is included in benchmark artifacts.
- [ ] **P1.4 flamegraph/profiling workflow using Rust tooling only.** Rust sampling hook (libc `sigaction(SIGPROF)` + `backtrace`) writes folded stacks; a companion Rust binary renders SVG; no `flamegraph.pl`, Python or JS; sample rate configurable, default off.
  - **AC:** a 60 s benchmark produces an openable SVG flamegraph; disabled mode adds < 1% overhead; no interpreted tooling enters the project tree.
- [ ] **P2.1 Tick batching for static entities.** Batch updates for sleeping/static entities onto a slower cadence once §7 has entity flags.
  - **AC:** no visible desync in the Rust smoke test and a measured tick-time reduction.
- [ ] **P2.2 Batched writes via libc `writev`/`sendmmsg`.** Coalesce headers and bodies for broadcasts.
  - **AC:** fewer syscalls per 100-player broadcast with no partial-frame corruption.

---

## 12. Compatibility and versioning

Owner: primary agent

Compatibility rule: protocol 777 / 26.3 is the only supported version until a versioned codec is added. Policy, data provenance and verification commands are in [COMPATIBILITY.md](COMPATIBILITY.md).

- [x] 26.3 protocol constant and vendored data. `PROTOCOL_VERSION = 777`, `VERSION_NAME = "26.3"`, `data/26.3/` snapshots and the 159,541-byte registry blob.
- [x] Version manifest checker using Rust/libcurl. `axion-tools/src/version_manifest.rs` fetches the HTTPS manifest with certificate verification, redirects, a bounded 1 MiB response, timeout and TLS/user-agent settings; it parses `latest.release`, `latest.snapshot` and validates every version entry. `version_check [--url HTTPS_URL] [--timeout-ms N]` prints the summary. Tests cover parsing, malformed manifests, unsafe URL/timeout rejection without network and callback size bounds.
- [x] Upgrade checklist for new Minecraft versions. Documented in [COMPATIBILITY.md](COMPATIBILITY.md): protocol JSON capture, generator run, packet-id diff, registry diff, NBT/wire diff and smoke test. Not exercised against a future version yet.
- [x] Generator update workflow for new protocol JSON. `gen_registries --source PATH --output PATH` plus `--check` is deterministic; the committed blob verifies byte-for-byte (32 registries, 432 entries).
- [~] Backward-compatible config migrations. `config-version = 0` migrates to 1 with a warning and `parse_strict`/`load_strict` reject out-of-range values; unknown keys only warn and the binary still uses the warning-only loader.
- [x] Plugin ABI compatibility policy. C ABI v1 is frozen; layout/constants are pinned by `abi.rs` tests, additions require `get_api` or a new ABI version. See [PLUGINS.md](PLUGINS.md) and [CONTRIBUTING.md](CONTRIBUTING.md).
- [~] Data format versioning. Registry blob magic is `AXRG\x01`; no world save format exists yet, so world-save version guards remain unimplemented.
- [x] Client protocol mismatch messaging. Non-777 login handshakes get `unsupported protocol <n> (expected 777)` as a Login Disconnect; the Rust smoke test asserts the 778 case.
- [?] Optional multi-version support research. Criteria: design document explains codec selection and registry loading per version; research note in [RESEARCH.md](RESEARCH.md).
- [~] Java edition feature parity matrix. [RESEARCH.md](RESEARCH.md) has a coarse 26.3 status table for implemented, planned and research-only areas; a complete vanilla feature inventory is still absent.

---

## 13. Documentation and community

Owner: docs agent

Policy: Rust and low-level C only. Docs must not present Python or other interpreted tooling as supported; system C libraries used through Rust FFI (zlib, OpenSSL `libcrypto`, libcurl, libdl) are supported and documented as link dependencies in [CONTRIBUTING.md](CONTRIBUTING.md). Public Rust APIs are documented with Rustdoc and validated with `cargo doc --no-deps --workspace`; Markdown links to generated API pages rather than duplicating signatures.

- [x] README, PROTOCOL, ARCHITECTURE, PLUGINS docs exist.
- [x] Document encryption, compression, and online-mode authentication.
  - Accept: README lists `encryption`, `compression-threshold` (`-1` disables, default `256`) and `online-mode` (forces encryption), plus system library requirements.
  - Accept: PROTOCOL specifies the login wire order, encrypted/compressed framing, offline UUID derivation, and Mojang profile properties in Login Success.
  - Accept: ARCHITECTURE describes the per-connection cipher, compression threshold, Mojang auth module, and lazily generated shared RSA key.
- [~] Rustdoc API reference. `cargo doc --no-deps --workspace` succeeds and README/PLUGINS now link the generated crate indexes without duplicating signatures. Not all public items carry `///` docs yet: a `cargo rustdoc -p <crate> --lib -- -D missing_docs` probe reports public ABI struct fields in `axion_api::abi`, `axion_protocol::kinds` constants, `DecodeError::TooLarge.limit`, `MojangProperty` / `MojangProfile` fields, `axion_tools::json::Json` variants, and generated example-plugin exports. Those source doc comments remain follow-up work; no separate API reference is maintained in Markdown.
- [x] Contributor guide. [CONTRIBUTING.md](CONTRIBUTING.md) covers crate layout, `cargo fmt --all`, `cargo test --workspace`, `cargo build --release --workspace`, `cargo doc --no-deps --workspace`, both Rust verifier binaries, the Rust smoke test, Rust/C-only policy and ABI v1 freeze rules; it is linked from README.
- [x] Build instructions with no crates.io dependency. CONTRIBUTING documents Rust 1.100+ and verifies `cargo build --release --workspace --locked --offline`; `Cargo.lock` contains only local path crates.
- [x] System library requirements. CONTRIBUTING names link names `z`, `crypto`, `curl`, `dl` and example dev packages (`zlib1g-dev`, `libssl-dev`, `libcurl4-openssl-dev`, `libc6-dev`).
- [x] Config reference. README has a table of every `ServerConfig` key with defaults, types and strict ranges, including `bind`/`address`, `data-root`, `config-version`, and the note that online mode forces encryption. It also states that the binary's loader warns instead of rejecting invalid values.
- [x] Command reference. README documents `axion --help`, `--version`, `-c`/`--config <PATH>`, positional config path, and console `stop`/`tps`.
- [x] Plugin author guide with ABI rules. PLUGINS covers frozen C ABI v1, Linux `cdylib`/`dlopen`, no Rust types across the ABI boundary, event priority/cancellation, host-table handle ownership and status codes.
- [x] Troubleshooting guide. `TROUBLESHOOTING.md` covers missing system libraries, bind failures and exit code 3, frame/VarInt errors, compression mismatch, Mojang verification and `retry_after_message`, and plugin load errors.
- [x] Security policy. `SECURITY.md` states the supported 26.3/protocol 777 target and reporting channel, and summarizes the RSA handshake, AES-128-CFB8 session ciphers, SHA-1 server hash, and Mojang contact in online mode.
- [x] Release notes template. `RELEASE_NOTES_TEMPLATE.md` has sections for protocol version, security/auth changes, config changes, breaking ABI changes, system library requirements and the validation checklist.
- [x] Example configs for offline, online, and dev modes. `configs/offline.toml` uses `online-mode = false`, `configs/online.toml` uses `online-mode = true` and notes forced encryption, and `configs/dev.toml` uses `compression-threshold = -1`; all pass `ServerConfig::load_strict` in a unit test and are linked from README with Rust-only commands.

---

## 14. Release and distribution

Owner: primary agent

Baseline: the workspace version is `0.1.0`; `--version` and the auth user agent use `CARGO_PKG_VERSION`, but status ping and server logs carry no version; there is no CI/tag/archive/checksum flow. The Rust `axion-tools gen_registries` and `smoke_test` binaries replace the old Python scripts. Artifacts are produced with Cargo and Rust-native helpers only (system `git`/`tar` are native binaries, not project tooling).

**MVP / P0 — first publishable 0.1 artifact:**

- [x] **P0.1 Version constant surfaced in status and logs.** Exposed `axion_core::VERSION`, `GAME_VERSION` and `PROTOCOL_VERSION` (sourced from `CARGO_PKG_VERSION` and `axion_protocol` constants) and reused them in `axion-server --version`/help/crash report, startup/shutdown logs, the status ping version object, the libcurl session user agent, and the default MOTD/config template. `status_server_info` in `axion-core` now builds the ping JSON from these constants.
  - **AC:** status ping and logs report the same Axion version as `--version` and include `Minecraft Java 26.3 / protocol 777`; focused tests cover constants, status JSON, user agent and version/help text; remaining follow-up is to remove remaining hard-coded 26.3/777 strings outside the owned scope (protocol docs/data fixtures and tooling messages).
- [~] **P0.2 Reproducible release build instructions and checksums.** Document/script `cargo build --release --workspace --locked --offline` with rustc 1.100 and pinned system libs (zlib, libcurl, libcrypto, libdl); no embedded timestamps, record `SOURCE_DATE_EPOCH` in the manifest; SHA-256 computed by a Rust helper (in-house implementation or libcrypto EVP FFI) into `SHA256SUMS`.
  - **Helper done:** `axion-release checksum [FILE ...] [--output PATH]` hashes files with the in-house `axion_tools::sha256` implementation and emits sorted `SHA256SUMS` lines (`<64-hex>  <relative path>`). FIPS known vectors (empty, `abc`, `hello world`, quick-brown-fox), streaming and file-hash paths are unit-tested; manual output matches system `sha256sum`.
  - **AC (primary agent):** two clean builds produce identical hashes for every shipped file; no crates.io access during the build; instructions list exact commands and library requirements; `SOURCE_DATE_EPOCH` recording remains to be wired.
- [ ] **P0.3 Binary packaging layout.** `axion-<version>-<target>/` with `axion`, `README.md`, `LICENSE-APACHE`, `LICENSE-MIT`, `NOTICE`, `server.toml.example` (matching §5 validation), `data/26.3/` (read-only reference), `CHANGELOG.md`, `SHA256SUMS` and an empty `plugins/`; exclude `target/`, `.git/`, `*.py`, `__pycache__/`, `*.log`.
  - **AC:** the unpacked archive starts in a clean directory and passes P0.6; `ldd axion` shows only libc/libz/libcurl/libcrypto/libdl; no interpreted file is in the archive.
- [~] **P0.4 License/NOTICE verification.** A release helper asserts both license files and NOTICE are present, every workspace crate declares `MIT OR Apache-2.0`, and no Mojang binaries/assets are bundled (NOTICE's data-only claim holds); follow-up: SPDX header lint over `*.rs` (none exist today).
  - **Helper done:** `axion-release verify [--manifest PATH] [--root PATH]` checks `LICENSE-APACHE`, `LICENSE-MIT`, `NOTICE`, `README.md`, `data/26.3/` (with both JSON fixtures), both plugin example sources (`examples/*/Cargo.toml`, `examples/*/src/lib.rs`) and both release cdylibs (`target/release/libaxion_example_*.so`), and rejects `*.py` / `__pycache__` paths in the optional release manifest. Unit tests cover a complete tree, a missing `NOTICE`, and a forbidden Python entry.
  - **AC (primary agent):** verification fails on a missing/altered license file; the archive manifest includes license checksums; crate-level license lint and Mojang-asset scan remain to be wired.
- [~] **P0.5 Changelog generation from commits.** Rust `axion-release changelog` invokes `git log` via `std::process::Command` between the previous tag and HEAD, groups Conventional Commits (feat/fix/perf/docs/chore), sorts deterministically and emits `CHANGELOG.md`; no scripting language.
  - **Helper done:** `axion-release changelog [--from REF] [--output PATH]` runs `git log --no-merges --format=%s` (latest tag via `git describe` when `--from` is omitted), groups feat/fix/perf/docs/chore/refactor/test plus Other, sorts subjects inside fixed section order, and renders deterministic Markdown. Merge subjects are filtered defensively even outside git. Unit tests cover scoped/breaking prefixes, merge exclusion and byte-identical renders. This source snapshot has no `.git`, so the manual run emits the empty deterministic changelog.
  - **AC (primary agent):** output for `v0.1.0..HEAD` matches manual review in the real repository; repeated runs are byte-identical; merge commits are excluded; tag-time output review remains.
- [ ] **P0.6 Smoke test required before release.** Gate on the Rust smoke test from §4 (status, offline login, config → play, chat broadcast, plugin load, compressed and encrypted+compressed login) run against the packaged binary in a clean temp directory; retain the log as a release artifact; failure blocks tagging.
  - **AC:** the release helper exits nonzero on any failed scenario; the artifact log is attached to the checklist; no commit is tagged without a passing smoke run.
- [ ] **P0.7 Git tag workflow.** Annotated `v<major>.<minor>.<patch>` tags only from a clean tree after P0.2 and P0.6 pass; a Rust pre-tag check compares the tag name with the workspace version; signed tags preferred (`git tag -s`).
  - **AC:** tagging a dirty tree or a mismatched version is rejected; the tag points to the exact smoke-tested commit; pushing tags is a separate explicit step.
- [ ] **P0.8 Rollback documentation.** Keep the last two archives plus `SHA256SUMS`; document stop → replace binary → restart with the existing data dir, and the §5 data-format guard that stops a newer save being opened by an older binary; rehearse an upgrade/rollback on a copy of the data dir.
  - **AC:** the drill restores a working server with player data intact; a downgrade against a newer save fails with a clear error instead of corrupting data; exact commands are listed.
- [ ] **P0.9 GitHub release checklist.** Draft from the tag, mark 0.x as pre-release, attach the archive, `SHA256SUMS` and changelog excerpt, verify README/NOTICE links and known-limitations text, publish only after every item is signed off.
  - **AC:** each checklist item has an owner/sign-off; published assets match verified checksums; notes state 26.3/protocol 777 support.

**Follow-up / P1–P2:**

- [ ] **P1.1 Cargo-only CI release gate.** Wire §4's Cargo-only CI to run fmt, tests, release build and the Rust smoke test on every tag; no non-Cargo build scripts.
  - **AC:** CI is green before a GitHub release is publishable; artifacts are uploaded with checksums.
- [ ] **P2.1 Additional targets and minimal SBOM.** Cross-build archives for other Linux targets where system libs exist; generate a text SBOM of rustc version and linked system-library versions using only Rust and `ldd` output.
  - **AC:** each target has its own checksums and smoke result; the SBOM matches the shipped binary.

---

## 15. Future research

Owner: all agents may add concise research items to their own sections

Everything here is `[?]` research/design only, **not implemented**. Scope, dependencies and decision gates are in [RESEARCH.md](RESEARCH.md).

- [?] Native async runtime written in Rust without external crates — assess whether the current thread-per-connection model is sufficient.
- [?] Pure-Rust compression alternative to zlib — must emit identical zlib frames and pass threshold tests.
- [?] Pure-Rust cryptography alternative to OpenSSL — RSA PKCS#1 v1.5, AES-128-CFB8 and SHA-1 are required.
- [?] Pure-Rust HTTP client alternative to libcurl — only Mojang `hasJoined` and bounded response parsing are needed.
- [?] Vanilla world-generation compatibility — dependency-free noise/climate data and parity scope; see TODO §6.19.
- [?] Redstone simulation — bounded block-update subset, scheduler and block-entity NBT; see TODO §7.21.
- [?] Mob AI — entity registry/metadata, tickable chunks and a capped pathfinder; see TODO §7.18.
- [?] Persistence formats — versioned player/world records, optional Anvil compatibility and migration; see TODO §5.
- [?] Proxy/velocity-style backend support — forwarding protocol and per-backend registries.
- [?] Multi-world support — per-world chunk caches and save namespace under `data-root`.
- [?] Hot-swappable protocol codecs — per-version codec and registry selection; see [COMPATIBILITY.md](COMPATIBILITY.md).
