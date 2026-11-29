# Plugin API

The Rust-facing plugin and embedding API is documented with Rustdoc. Generate and open it with `cargo doc --no-deps --workspace --open`; this file covers the stable C ABI contract that Rustdoc cannot express as Rust signatures.

Axion exposes two plugin paths:

1. **Native Rust plugins** implement the `Plugin` trait and receive a `PluginContext`.
2. **C ABI v1 plugins** are `cdylib` libraries that export a `AxionPluginV1` descriptor and use a static host table.

Both receive the same server lifecycle, player, tick and packet events. Dynamic plugins are discovered one level deep in `plugins-dir` and must have a `.so` extension on Linux.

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

Cancellation of `EVENT_PLAYER_JOIN` rejects the connection. Cancellation of `EVENT_PLAYER_CHAT` suppresses the broadcast. The last field replacement wins.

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

Register it before `Server::run` using `Server::add_plugin(Arc::new(Greeter))`, or build a binary that depends on `axion-core` and embed it directly. `PluginContext` exposes `events()`, `log(level, msg)`, `tick()` and `services()`. `PluginServices` currently provides logging, tick lookup, player name lookup, messaging and disconnect; unimplemented parts return conservative defaults until richer APIs are added.

Keep the returned `Subscription` alive for as long as the handler should run; dropping it unsubscribes.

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
| `get_api` | Reserved for future extension APIs. |
| `subscribe` / `unsubscribe` | Register C event handlers. |
| `replace_field` | Replace a mutable event field during dispatch. |
| `schedule` / `cancel_task` | Tick-based task scheduling. |
| `tick` | Current server tick. |
| `alloc` / `free` | Host allocator for ABI-owned buffers. |

`HostApi::subscribe` takes a plain `unsafe extern "C" fn(*const AxionEventContext, *const c_void)`, not an `Option`. Descriptor lifecycle fields, by contrast, are `Option<fn>`. The host advertises packet interception, scheduling and multi-thread dispatch capabilities; the player extension API is not implemented in 0.1.

`examples/event-plugin` subscribes to `EVENT_PLAYER_JOIN` through this table and logs the joining player's name. Its handler receives an `AxionPlayerEvent` whose first field is the common `AxionEventHeader`. Every v1 event struct follows that layout, so flags/event type can be inspected uniformly.

### Field replacement from C

Inside a handler, call `host.replace_field(ctx, field, bytes)`. Axion copies the bytes into thread-local capture storage and applies them immediately after that handler returns, so later handlers observe earlier replacements. The `AxionBytes` pointer only needs to live for the duration of that call. Field ids are validated against the event type, and player-name replacements are applied to the native event payload for subsequent handlers.

### Scheduler

`host.schedule(plugin, delay_ticks, callback, userdata, &mut handle)` returns a task id. Tasks due at or before the current tick run on the main tick thread. `cancel_task(handle)` removes a pending task.

## ABI stability rules

- `AXION_ABI_VERSION` is `1`. Struct sizes, field order and alignment are frozen; `abi.rs` contains tests pinning them.
- ABI strings are borrowed `*const u8` + `u32` length; ABI bytes are borrowed `*const u8` + `u32` length. Pointers are valid only for the call unless documented otherwise.
- Results are `u32` status codes (`AXION_OK`, `AXION_ERR`, `AXION_INVALID_ARG`, `AXION_UNSUPPORTED`). No Rust `Result`, `String`, `Vec` or trait object crosses the boundary.
- Handles are opaque `u64`; `0` means no handle.
- Dynamic plugins are loaded with `RTLD_NOW | RTLD_LOCAL`. Axion 0.1 intentionally does not call `dlclose`, so libraries stay resident until process exit. Hot reload will require a future ABI version with explicit teardown guarantees.

## Safety notes for plugin authors

- Lifecycle and event callbacks may be invoked from different threads. `AXION_CAP_MULTI_THREAD_DISPATCH` is advertised, so shared plugin state must be synchronized.
- Keep pointers passed into host functions alive for the whole call.
- Do not retain `AxionStr`/`AxionBytes` pointers after the callback returns; copy them if needed.
- Avoid blocking indefinitely in an event handler: inbound packet and tick processing wait on handlers.
