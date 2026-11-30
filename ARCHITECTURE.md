# Architecture

Axion is split into layers so wire-format details, runtime state, and the plugin ABI can evolve independently.

```
axion-server (CLI)
        |
        v
axion-core  -----> axion-api (native Plugin trait / event registry)
        |             ^
        |             | C ABI v1 host table
        +-> axion-protocol
```

System zlib (`libz`), OpenSSL `libcrypto`, libcurl and libdl are linked directly through FFI; no crates.io dependencies are used. Runtime and tooling follow a Rust/low-level C-only policy; no Python or other interpreted tooling. Build commands and system library link names are in [CONTRIBUTING.md](CONTRIBUTING.md); the supported client version is in [COMPATIBILITY.md](COMPATIBILITY.md).

## Crates

### `axion-protocol`

Pure encoding and packet construction. It owns:

- `codec.rs`: VarInt/VarLong framing, UUID helpers, bounded cursors and writers.
- `compression.rs`: zlib packet framing via system `libz`; a negative threshold disables it.
- `crypto.rs`: OpenSSL `libcrypto` FFI for RSA, AES-128-CFB8 and SHA-1.
- `nbt.rs`: Java network NBT (unnamed root, `u16` string lengths, big-endian payloads).
- `packets.rs`: 26.3 packet ids plus builders and parsers used by the runtime.
- `registries.rs`: parses the checked-in `registries-26.3.bin` into 32 captured registries once via `OnceLock`; the server filters the two codec-only ids before sending the 30 vanilla synchronized registries.

This crate has no sockets, threads or global server state.

### `axion-core`

The runtime:

- `config.rs`: small `key = value` parser producing `ServerConfig`.
- `auth.rs`: Mojang session verification through libcurl and a minimal profile JSON parser.
- `state.rs`: `Connection`, `ClientState`, `PlayerProfile`, `SharedState`, per-connection cipher/compression state, the lazily generated RSA key, and the `PluginServices` implementation.
- `plugins.rs`: native plugin manager, `dlopen` loader for v1 `cdylib` plugins, C ABI host table, event bridge and scheduler.
- `server.rs`: accept loop, encrypted/compressed login state machine, tick loop, shutdown and console commands.

### `axion-api`

The stable plugin surface. It has no dependency on `axion-core` or `axion-protocol`, so plugins can be compiled against a frozen ABI crate. See [PLUGINS.md](PLUGINS.md).

## Thread model

`Server::run` owns the main loop:

1. Accept pending TCP connections without blocking.
2. Spawn one thread per connection (`axion-client-<id>`).
3. Advance the tick at 20 TPS when at least 50 ms has elapsed.
4. Sleep 5 ms between iterations to keep idle CPU low.

A console thread reads stdin. `stop` calls `SharedState::stop`, which ends the main loop; the main thread then disconnects players, disables plugins, and emits shutdown events.

Client threads read packets with a 50 ms timeout so a stalled client does not pin a thread. They emit inbound packet events and drive the handshake/status/login/config/play state machine.

## Connection state machine

```
Handshake --next=1--> Status --ping--> (closed)
     |
     +--next=2--> Login --success+ack--> Config --finish--> Play
```

Any protocol error sends a state-appropriate disconnect packet and closes the connection.

- **Handshake**: validates protocol `777` only for login; status accepts the handshake and responds with server info and pong.
- **Login**: optionally completes Encryption Begin/Response and enables AES-128-CFB8, sends Set Compression when enabled, then replies with `Login Success` and a generated session UUID. Offline identity is derived from the username; online mode verifies the session with Mojang before success. Login Acknowledged enters Config.
- **Config**: sends the 30 vanilla synchronized registries, the `minecraft:vanilla` feature flag and known packs, then finishes configuration. Codec-only registries are filtered before transmission.
- **Play**: sends join game, spawn position, position, health, ticking state, header, welcome message, a chunk batch and light data, then player info and entity positions. Chat, movement, keep-alive and tick-end packets are handled.

## Shared state

`SharedState` is an `Arc` behind all client threads and the main loop. It holds:

- `Mutex` maps of active connections and player handles.
- Atomic tick, uptime, connection/entity id counters, and the running flag.
- `Arc<EventRegistry>`, which dispatches native handlers and C ABI bridges.
- The parsed `ServerConfig` and a `OnceLock` holding one 1024-bit RSA key pair, generated on the first encrypted login.

`Connection` owns the `TcpStream`, frame decoder, current state, profile, pending encryption challenge (server id and verify token), an optional per-connection `CipherStream`, compression threshold, pending keep-alive id, last pong tick, view position and latest player position. Inbound reads are decrypted before they reach the frame decoder; outbound frames are compressed then encrypted. Writes are serialized with a `Mutex` so broadcast and plugin-triggered sends cannot interleave bytes.

## Tick loop

Every 50 ms Axion:

1. Advances the tick counter and emits `EVENT_TICK_START`.
2. Runs due C ABI scheduled tasks.
3. Broadcasts world time every 20 ticks.
4. Every 100 ticks, checks player responsiveness and sends keep-alives.
5. Emits `EVENT_TICK_END`.

Players that do not answer a keep-alive within 600 ticks are disconnected.

## Plugin dispatch

`EventRegistry` stores native handlers as `Arc<dyn Fn ...>` and C ABI subscriptions as thin bridges installed by `PluginManager::new`. Handlers run in priority order, then registration order. `EventControl` carries cancellation and field replacements.

The C ABI bridge translates owned Rust event payloads into `#[repr(C)]` structs for plugins, captures `replace_field` calls into thread-local storage, and applies them to the shared control object after each handler. This avoids dangling pointers when plugins try to mutate event fields and lets later handlers see earlier changes.

A process-global handle registry routes C ABI calls to the correct server instance: plugin, subscription and task handles are globally unique and map to a weak reference to their owning `HostState`. Logging and tick lookups use a thread-local current-host guard installed around lifecycle callbacks, event dispatch and scheduled tasks, so multiple server instances in one process do not cross-wire plugin state.

## What is intentionally absent

No ECS, chunk storage, world generator, redstone, pathfinding, inventories or persistence layer exists yet. The current play state exists to validate the protocol and plugin surface with a real vanilla client. These systems should be added as `axion-core` modules that consume the already-defined events and shared state rather than bypassing them.
