# Axion

Axion is an experimental Minecraft Java **26.3** (protocol **777**) server written in Rust. It is designed to be small, fast to start, and extensible from day one through a stable plugin API.

> **Status: 0.1 / playable skeleton.** Axion implements the networking handshake, status ping, offline login, configuration/registries, spawn chunks, player list, chat broadcast, keep-alive, tick loop, and plugin loading. It does **not** yet implement world generation/persistence, inventories, survival mechanics, dimensions, online-mode authentication, compression, or encryption.

## Highlights

- **No external Rust dependencies.** Every crate uses only `std`/`core`, so builds work without `crates.io`.
- **Version locked.** The wire format and packet ids are vendored for 26.3/777 rather than guessed at runtime.
- **Vanilla registries.** 32 vanilla registries are pre-encoded to a binary blob and sent during configuration in vanilla order.
- **Plugin system from day one.** In-process Rust plugins and dynamically loaded C ABI `cdylib` plugins share the same event model.
- **Small release binary.** `panic = "abort"`, LTO, stripping and a release profile tuned for size/speed.

## Requirements

- Rust **1.100+** (`rustc`, `cargo`)
- Python 3 (only for the optional smoke test and registry generator)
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
```

`online-mode = true` is accepted but currently forced back to offline mode with a warning, because Mojang session verification is not implemented.

## Repository layout

| Crate | Purpose |
| --- | --- |
| `axion-api` | Stable plugin surface: event registry, native `Plugin` trait, frozen C ABI v1, `export_plugin!` |
| `axion-protocol` | VarInt framing, Java NBT, 26.3 packet ids/builders/parsers, vendored registry blob |
| `axion-core` | Server runtime, TCP state machine, tick loop, shared state, plugin managers |
| `axion-server` | Thin binary and CLI |
| `examples/hello-plugin` | Minimal `cdylib` using `export_plugin!` |
| `examples/event-plugin` | `cdylib` using the C ABI host table to subscribe to an event |

Supporting files:

- `data/26.3/` — snapshots of the protocol schema and a captured vanilla login packet.
- `tools/gen_registries.py` — regenerates `axion-protocol/data/registries-26.3.bin`.
- `tools/smoke_test.py` — end-to-end network test against a built release binary.

See [ARCHITECTURE.md](ARCHITECTURE.md), [PLUGINS.md](PLUGINS.md), [PROTOCOL.md](PROTOCOL.md) and [NOTICE](NOTICE).

## Development

```sh
cargo test --workspace
cargo build --release --workspace
python3 tools/smoke_test.py
```

To regenerate the registry blob after changing the vendored data:

```sh
python3 tools/gen_registries.py
```

## Known limitations

Axion 0.1 is a networking/runtime foundation, not a full survival server:

- Empty, fully lit flat chunks; no terrain generation or block persistence.
- One overworld dimension and a fixed spawn at `(0.5, 64, 0.5)`.
- Chat is plain-text broadcast; no signed chat, commands or permissions.
- Offline login accepts any UUID/name; no encryption, compression or Mojang auth.
- Plugin hot-unload is not supported; v1 dynamic libraries stay resident until process exit.

These are deliberate 0.1 scope choices so the protocol and plugin ABI can be validated before game logic is added.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
