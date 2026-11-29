# Axion

Axion is an experimental Minecraft Java **26.3** (protocol **777**) server written in Rust. It is designed to be small, fast to start, and extensible from day one through a stable plugin API.

> **Status: 0.1 / playable skeleton.** Axion implements the networking handshake, status ping, offline and Mojang-authenticated online login, AES-128-CFB8 encryption, zlib packet compression, configuration/registries, spawn chunks, player list, chat broadcast, keep-alive, tick loop, and plugin loading. It does **not** yet implement world generation/persistence, inventories, survival mechanics or dimensions.

## Highlights

- **No crates.io dependencies.** Every crate uses only `std`/`core` plus direct FFI to system zlib, OpenSSL `libcrypto` and libcurl.
- **Version locked.** The wire format and packet ids are vendored for 26.3/777 rather than guessed at runtime.
- **Vanilla login path.** Encryption, compression and online-mode session verification follow the 26.3 login sequence.
- **Vanilla registries.** 32 vanilla registries are pre-encoded to a binary blob and sent during configuration in vanilla order.
- **Plugin system from day one.** In-process Rust plugins and dynamically loaded C ABI `cdylib` plugins share the same event model.
- **Small release binary.** `panic = "abort"`, LTO, stripping and a release profile tuned for size/speed.

## Requirements

- Rust **1.100+** (`rustc`, `cargo`)
- Rust and low-level C only; no Python or other interpreted tooling in the supported workflow
- System libraries zlib (`libz`), OpenSSL (`libcrypto`) and libcurl, with development headers for linking
- Linux for dynamic plugin loading via `dlopen` (the test suite itself is portable)

## Quick start

```sh
git clone https://github.com/Pixler-Studios/Axion.git
cd Axion
cargo build --release
./target/release/axion
```

On first launch Axion writes `server.toml` in the working directory. Connect a vanilla 26.3 client to `localhost:25565`. Type `stop` in the server console to shut down gracefully.

Useful options:

```sh
axion --help
axion --version
axion --config path/to/server.toml
```

### Configuration

`server.toml` is intentionally a simple `key = value` file (not a full TOML parser):

```toml
bind = 0.0.0.0
port = 25565
motd = "Axion 26.3 - fast, lightweight, extensible"
max-players = 20
view-distance = 8
simulation-distance = 8
spawn-chunk-radius = 2
plugins-dir = plugins
online-mode = false
encryption = false
compression-threshold = 256
```

`encryption = true` enables AES-128-CFB8 for the login session. `online-mode = true` forces encryption on and verifies the session with Mojang; login is offline otherwise. `compression-threshold` defaults to `256` bytes; `-1` disables compression and omits the `Set Compression` packet. See [PROTOCOL.md](PROTOCOL.md) for the wire order.

## Repository layout

| Crate | Purpose |
| --- | --- |
| `axion-api` | Stable plugin surface: event registry, native `Plugin` trait, frozen C ABI v1, `export_plugin!` |
| `axion-protocol` | VarInt framing, Java NBT, 26.3 packet ids/builders/parsers, vendored registry blob |
| `axion-core` | Server runtime, TCP state machine, tick loop, shared state, plugin managers |
| `axion-server` | Thin binary and CLI |
| `axion-tools` | Rust registry generator and end-to-end smoke test binaries |
| `examples/hello-plugin` | Minimal `cdylib` using `export_plugin!` |
| `examples/event-plugin` | `cdylib` using the C ABI host table to subscribe to an event |

Supporting files:

- `data/26.3/` — snapshots of the protocol schema and a captured vanilla login packet.
- `axion-tools` owns registry generation and end-to-end smoke testing; see `TODO.md` sections 4 and 13.

See [ARCHITECTURE.md](ARCHITECTURE.md), [PLUGINS.md](PLUGINS.md), [PROTOCOL.md](PROTOCOL.md) and [NOTICE](NOTICE).

## Development

```sh
cargo test --workspace
cargo build --release --workspace
cargo doc --no-deps --workspace
cargo run -p axion-tools --bin gen_registries -- --check
cargo run --release -p axion-tools --bin smoke_test
```

The public Rust API is documented with Rustdoc; use `cargo doc --no-deps --workspace --open` to browse it locally. Tooling follows the Rust/low-level C-only policy: no Python or other interpreted scripts are part of the supported workflow. The Rust smoke test covers uncompressed, compressed, and encrypted+compressed login paths.

## Known limitations

Axion 0.1 is a networking/runtime foundation, not a full survival server:

- Empty, fully lit flat chunks; no terrain generation or block persistence.
- One overworld dimension and a fixed spawn at `(0.5, 64, 0.5)`.
- Chat is plain-text broadcast; no signed chat, commands or permissions.
- Offline login accepts any username (the UUID is derived from the name) and does not verify identity with Mojang.
- Plugin hot-unload is not supported; v1 dynamic libraries stay resident until process exit.

These are deliberate 0.1 scope choices so the protocol and plugin ABI can be validated before game logic is added.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
