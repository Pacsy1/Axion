# Plugin API

The Rust-facing plugin and embedding API is documented with Rustdoc. Generate it with `cargo doc --no-deps --workspace` and open `target/doc/axion_api/index.html` (plugin API), `target/doc/axion_core/index.html` (runtime services) or `target/doc/axion_protocol/index.html` (packet builders); `cargo doc --no-deps --workspace --open` opens the generated docs locally. This file covers the stable C ABI contract and dispatch rules that Rustdoc cannot express as Rust signatures; it does not restate Rust signatures. Build and verification commands are in [CONTRIBUTING.md](CONTRIBUTING.md).

Axion exposes two plugin paths:

1. **Native Rust plugins** implement the `Plugin` trait and receive a `PluginContext`.
2. **C ABI v1 plugins** are `cdylib` libraries that export a `AxionPluginV1` descriptor and use a static host table.

Both receive the same server lifecycle, player, tick and packet events, and both can register commands through `PluginContext::commands()` / `get_api("axion.commands.v1", 1)`. Dynamic plugins are discovered one level deep in `plugins-dir` and must have a `.so` extension on Linux.

## Events

| Id | Constant | Payload |
| --- | --- | --- |
| 1 | `EVENT_SERVER_STARTING` | `Server { tick }` |
| 2 | `EVENT_SERVER_STARTED` | `Server { tick }` |
| 3 | `EVENT_SERVER_STOPPING` | `Server { tick }` |
| 4 | `EVENT_SERVER_STOPPED` | `Server { tick }` |
| 10 | `EVENT_PLAYER_JOIN` | `Player { player, name, uuid }` |
| 11 | `EVENT_PLAYER_LEAVE` | `Player { player, name, uuid }` |
| 12 | `EVENT_PLAYER_CHAT` | `PlayerChat { player, name, uuid, message }` |
| 20 | `EVENT_TICK_START` | `Tick { tick, delta_ns }` |
| 21 | `EVENT_TICK_END` | `Tick { tick, delta_ns }` |
| 30 | `EVENT_PACKET_INBOUND` | `Packet { connection, player, packet_kind, direction, phase, payload }` |
| 31 | `EVENT_PACKET_OUTBOUND` | `Packet { ... }` |

`EventControl` lets handlers cancel an event and replace mutable fields:

- `FIELD_CHAT_MESSAGE` / `FIELD_PLAYER_NAME` are UTF-8 byte strings.
- `FIELD_PACKET_PAYLOAD` is the raw packet body (without packet id and length prefix).

Handlers run in ascending priority order, then registration order; the registry releases its lock before calling them, so a handler may subscribe, unsubscribe or emit another event. Cancellation and field replacements are visible to later handlers; the last field replacement wins. Cancellation of `EVENT_PLAYER_JOIN` rejects the connection, and cancellation of `EVENT_PLAYER_CHAT` suppresses the broadcast. In play state, a cancelled inbound packet is dropped rather than processed.

Keep each Rust `Subscription` alive for as long as the handler should run; dropping it unsubscribes. C subscriptions and scheduled tasks are owned through their opaque `u64` handles until `unsubscribe` / `cancel_task`; handle `0` is never valid.

## Native Rust plugins

```rust,ignore
use axion_api::{
    EventPayload, Plugin, PluginContext, PluginError, PluginMeta, EVENT_PLAYER_CHAT,
};
use std::sync::Arc;

#[derive(Default)]
struct Greeter;

impl Plugin for Greeter {
    fn meta(&self) -> PluginMeta {
        PluginMeta::new("greeter", "0.1.0")
    }

    fn on_enable(&self, ctx: &PluginContext) -> Result<(), PluginError> {
        let _subscription = ctx.events().subscribe(EVENT_PLAYER_CHAT, 0, |payload, control| {
            if let EventPayload::PlayerChat { message, .. } = payload {
                if message.contains("hello") {
                    control.replace_field_str(axion_api::FIELD_CHAT_MESSAGE, "world");
                }
            }
        });
        Ok(())
    }
}
```

Register it before `Server::run` using `Server::add_plugin(Arc::new(Greeter))`, or build a binary that depends on `axion-core` and embed it directly. `PluginContext` exposes `events()`, `commands()`, `log(level, msg)`, `tick()` and `services()`. In-process plugins receive `axion-core`'s `PluginServices` implementation, which provides logging, tick lookup, player-name lookup, messaging and disconnect. The `export_plugin!` adapter for `cdylib`s only has v1 host calls for logging and tick lookup; its player-name, message and disconnect methods return conservative defaults (`None`/`false`) until a new extension API is defined.

### Commands

`ctx.commands()` returns a registrar that registers `(namespace, name, permission_node, handler)` and returns a `CommandHandle`. The command is callable both as `namespace:name` and as the short `name`; the host checks `permission_node` before invoking the handler. Empty components, duplicate names, attempts to shadow built-in names and malformed permission nodes are rejected. `unregister(handle)` removes both names, and every registration owned by a plugin is removed when that plugin is disabled.

Handlers receive a `CommandInvocation` with the source (`Console` or `Player { player, name }`), parsed `args` and the exact `raw_input`. They return a `CommandResult` with a typed `CommandStatus` (`Handled`, `Unhandled` or `Error`) and an optional single-line reply.

## C ABI v1 plugins

`examples/hello-plugin` shows the shortest path:

```rust,ignore
#[derive(Default)]
struct HelloPlugin;

impl Plugin for HelloPlugin {
    fn meta(&self) -> PluginMeta {
        PluginMeta::new("hello-plugin", env!("CARGO_PKG_VERSION"))
    }
}

axion_api::export_plugin!(HelloPlugin, "hello-plugin", env!("CARGO_PKG_VERSION"));
```

The checked-in `examples/hello-plugin` also uses `ctx.commands()` in `on_enable` to register `/helloplugin`; the same call works for in-process and `cdylib` plugins.

Build it as a `cdylib`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
axion-api = { path = "../../axion-api" }
```

`export_plugin!` generates:

- `AXION_PLUGIN_V1` (static descriptor),
- `axion_plugin_descriptor_v1()`,
- `axion_plugin_on_load`, `axion_plugin_on_enable`, `axion_plugin_on_disable`, `axion_plugin_on_unload`.

Only one `export_plugin!` invocation is allowed per crate because these symbol names are fixed.

### Host table

`on_load` receives `&AxionHostApiV1` with:

| Function | Purpose |
| --- | --- |
| `log` | Log a UTF-8 message at a host-defined level. |
| `capabilities` | Bitmask of advertised capabilities. |
| `get_api` | Extension APIs, currently `axion.data_dir.v1` and `axion.commands.v1`. |
| `subscribe` / `unsubscribe` | Register C event handlers. |
| `replace_field` | Replace a mutable event field during dispatch. |
| `schedule` / `cancel_task` | Tick-based task scheduling. |
| `tick` | Current server tick. |
| `alloc` / `free` | Host allocator for ABI-owned buffers. |

The raw v1 host-table fields are `Option<fn>`: check for `None` before calling them. The Rust wrapper method `AxionHostApiV1::subscribe` takes a plain `unsafe extern "C" fn(*const AxionEventContext, *const c_void)` handler (`AxionEventHandler`) and returns `AXION_UNSUPPORTED` if the table slot is absent; descriptor lifecycle fields are also `Option<fn>`. The host advertises packet interception and scheduling; multi-thread dispatch means your callbacks may run concurrently. The player extension API (`get_api`) and the `AXION_CAP_PLAYER_API` capability are not implemented in 0.1.

`examples/event-plugin` subscribes to `EVENT_PLAYER_JOIN` through this table and logs the joining player's name. Its handler receives an `AxionPlayerEvent` whose first field is the common `AxionEventHeader`. Every v1 event struct follows that layout, so flags/event type can be inspected uniformly.

### Field replacement from C

Inside a handler, call `host.replace_field(ctx, field, bytes)`. Axion copies the bytes into thread-local capture storage and applies them immediately after that handler returns, so later handlers observe earlier replacements. The `AxionBytes` pointer only needs to live for the duration of that call. Field ids are validated against the event type, and player-name replacements are applied to the native event payload for subsequent handlers.

### Scheduler

`host.schedule(plugin, delay_ticks, callback, userdata, &mut handle)` returns a task id. Tasks due at or before the current tick run on the main tick thread. `cancel_task(handle)` removes a pending task.

### Commands from C

`host.get_api("axion.commands.v1", 1, &mut out, &mut size)` returns a static `AxionCommandsApiV1` table with `register` and `unregister` function pointers. Both calls take the plugin handle; a handle that does not match the currently executing plugin is rejected. `register(namespace, name, permission_node, handler, userdata, &mut handle)` copies all strings, rejects duplicates and built-in shadowing, and returns an opaque command handle. `unregister(plugin, command)` removes that registration.

The handler receives a borrowed `AxionCommandInvocation`: the source kind (`AXION_COMMAND_SOURCE_CONSOLE` or `AXION_COMMAND_SOURCE_PLAYER`), player handle/name, parsed `AxionCommandArgs`, the raw input string and the registration `userdata`. It writes an `AxionCommandResult` with status `AXION_COMMAND_HANDLED` (0), `AXION_COMMAND_UNHANDLED` (1) or `AXION_COMMAND_ERROR` (2). An optional reply must be null or a buffer allocated with the host table's `alloc` entry point; the host copies the bytes and frees the buffer after the handler returns. The host checks the registered permission node before calling the handler. All registrations owned by a plugin are dropped on `on_disable` or failure disable.

## ABI stability rules

- `AXION_ABI_VERSION` is `1`. Every ABI type is `#[repr(C)]`; struct sizes, field order and alignment are frozen. `axion-api/src/abi.rs` pins them with tests (`AxionStr` 16, `AxionBytes` 16, `AxionHostApiV1` 104, `AxionPluginV1` 80, `AxionServerEvent` 32, `AxionPlayerEvent` 72, `AxionPlayerChatEvent` 88, `AxionTickEvent` 40, `AxionPacketEvent` 64 bytes). New features go through `get_api` or a new ABI version; never resize, reorder or remove a v1 field. See [CONTRIBUTING.md](CONTRIBUTING.md).
- ABI strings are borrowed `*const u8` + `u32` length; ABI bytes are borrowed `*const u8` + `u32` length. Pointers are valid only for the call unless documented otherwise.
- Results are `u32` status codes: `AXION_OK` 0, `AXION_ERR` 1, `AXION_UNSUPPORTED` 2, `AXION_INVALID_ARG` 3, `AXION_VERSION_MISMATCH` 4 and `AXION_BUFFER_TOO_SMALL` 7. No Rust `Result`, `String`, `Vec` or trait object crosses the boundary.
- Handles are opaque `u64`; `0` means no handle. Descriptor lifecycle callbacks are optional function pointers; `export_plugin!` supplies all four.
- Dynamic plugins are loaded with `RTLD_NOW | RTLD_LOCAL`. A failed load is closed with `dlclose`; after a successful load Axion 0.1 keeps the library resident until process exit and calls `on_disable`/`on_unload` only at shutdown. Hot reload will require a future ABI version with explicit teardown guarantees.

## Safety notes for plugin authors

- Lifecycle and event callbacks may be invoked from different threads. `AXION_CAP_MULTI_THREAD_DISPATCH` is advertised, so shared plugin state must be synchronized.
- Keep pointers passed into host functions alive for the whole call.
- Do not retain `AxionStr`/`AxionBytes` pointers after the callback returns; copy them if needed.
- Avoid blocking indefinitely in an event handler: inbound packet and tick processing wait on handlers.
