# Axion plugin event catalogue (ABI v1)

This is the reviewable, frozen event contract for plugin authors. The machine-readable source of truth is `axion-api/src/lib.rs` (ids) and `axion-api/src/abi.rs` (C layouts); host behaviour lives in `axion-core/src/plugins.rs`, `axion-core/src/server.rs` and `axion-core/src/state.rs`. Rustdoc remains the Rust API reference. `axion-api/tests/event_catalogue.rs` fails CI if a public `EVENT_*` or `PK_*` constant is missing from this document.

## Stability rules

- **Event ids and packet kind ids are append-only.** New ids may be assigned only to unused numbers. Ids are never renumbered, and **retired ids are reserved forever and never reused**, even if a plugin no longer subscribes to them.
- Payload layouts are frozen for `AXION_ABI_VERSION == 1`. Adding a field requires a new event id and a new `#[repr(C)]` struct; changing, reordering or resizing a field in an existing event struct requires ABI v2. `reserved`/`reserved8` fields are written as zero by the host and must be ignored by plugins.
- `EVENT_*` ids and `PK_*` ids are **separate namespaces**. A `PK_*` value is a coarse packet *kind* chosen by the host from the connection state and the wire packet id (`inbound_kind`/`outbound_kind` in `axion-core/src/state.rs`); it is **not** a Minecraft protocol 777 packet id.

## Event ids

| Id | Constant | Native payload | C payload struct | Replaceable fields | Cancellation effect in the host |
|---:|---|---|---|---|---|
| 1 | `EVENT_SERVER_STARTING` | `EventPayload::Server { tick }` | `AxionServerEvent` | none | No host effect; lifecycle transition continues. |
| 2 | `EVENT_SERVER_STARTED` | `EventPayload::Server { tick }` | `AxionServerEvent` | none | No host effect; lifecycle transition continues. |
| 3 | `EVENT_SERVER_STOPPING` | `EventPayload::Server { tick }` | `AxionServerEvent` | none | No host effect; graceful stop continues. |
| 4 | `EVENT_SERVER_STOPPED` | `EventPayload::Server { tick }` | `AxionServerEvent` | none | No host effect; shutdown continues. |
| 10 | `EVENT_PLAYER_JOIN` | `EventPayload::Player { player, name, uuid }` | `AxionPlayerEvent` | `FIELD_PLAYER_NAME` (1) | **Join rejected**: the host removes the player entity and registry entry, returns the connection to the `Config` state and fails the join with `connection rejected by a plugin`. The client never receives play-state packets. |
| 11 | `EVENT_PLAYER_LEAVE` | `EventPayload::Player { player, name, uuid }` | `AxionPlayerEvent` | `FIELD_PLAYER_NAME` (1) | No host effect: the leave broadcast, save and socket close still proceed. |
| 12 | `EVENT_PLAYER_CHAT` | `EventPayload::PlayerChat { player, name, uuid, message }` | `AxionPlayerChatEvent` | `FIELD_CHAT_MESSAGE` (0), `FIELD_PLAYER_NAME` (1) | **Chat suppressed**: `emit_chat` returns `None`, so neither chat broadcast nor slash-command dispatch happens. |
| 20 | `EVENT_TICK_START` | `EventPayload::Tick { tick, delta_ns }` | `AxionTickEvent` | none | No host effect; the tick continues. |
| 21 | `EVENT_TICK_END` | `EventPayload::Tick { tick, delta_ns }` | `AxionTickEvent` | none | No host effect; the tick continues. |
| 30 | `EVENT_PACKET_INBOUND` | `EventPayload::Packet { connection, player, packet_kind, direction, phase, payload }` | `AxionPacketEvent` | `FIELD_PACKET_PAYLOAD` (0) | In `Play` state the packet is **dropped** before dispatch. Cancellation is ignored during `Handshake`/`Status`/`Login`/`Config` so a protocol transition cannot strand the client. |
| 31 | `EVENT_PACKET_OUTBOUND` | `EventPayload::Packet { connection, player, packet_kind, direction, phase, payload }` | `AxionPacketEvent` | `FIELD_PACKET_PAYLOAD` (0) | The packet is not written. Handshake-critical packets (Encryption Begin, Set Compression, Login Success) bypass this event entirely through `Connection::send_protocol`. |

`EVENT_PACKET_INBOUND` has `direction = 0` and `EVENT_PACKET_OUTBOUND` has `direction = 1`. `phase` is the stable `ClientState` number: 0 Handshake, 1 Status, 2 Login, 3 Config, 4 Play. Outbound emission is guarded by `OutboundEventGuard` so replacement packets do not recursively emit another outbound event.

## Packet kind ids (`PK_*`)

| Id | Constant | Meaning / host mapping |
|---:|---|---|
| 0 | `PK_UNKNOWN` | Unclassified; fallback when no state-aware mapping matches. |
| 1 | `PK_HANDSHAKE` | Any inbound packet in the `Handshake` state. |
| 2 | `PK_STATUS_REQUEST` | Inbound server-list status request. |
| 3 | `PK_PING` | Outbound status PONG; also inbound `Config` PING. |
| 4 | `PK_LOGIN_START` | Inbound Login Start / Encryption Response; outbound Login Success, Disconnect, Encryption Begin, Set Compression. |
| 5 | `PK_LOGIN_ACK` | Inbound Login Acknowledged. |
| 6 | `PK_FINISH_CONFIG` | Inbound Finish Configuration; outbound Finish Configuration / configuration Disconnect. |
| 7 | `PK_CHAT` | Inbound play chat; outbound player chat and system chat. |
| 8 | `PK_MOVEMENT` | Inbound position/look updates; outbound position and entity position sync. |
| 9 | `PK_KEEP_ALIVE` | Inbound/outbound keep-alive packets. |
| 10 | `PK_PLAYER_LOADED` | Inbound play-state Player Loaded notification. |

## Field-id matrix

The field ids exported by `axion-api/src/event.rs` are `FIELD_CHAT_MESSAGE = 0`, `FIELD_PLAYER_NAME = 1` and `FIELD_PACKET_PAYLOAD = 0`. Numeric ids 0 and 1 are therefore reused with different meanings; the **event id decides which fields are legal**. This matrix mirrors `field_allowed` in `axion-core/src/plugins.rs`: `host_replace_field` rejects every pair marked "no" with `AXION_INVALID_ARG`. Native `EventControl::replace_field` records any `u32`, but only the pairs marked "yes" are applied to the payload by `apply_control_fields`.

| Event(s) | Field 0 | Field 0 allowed | Field 1 | Field 1 allowed | Other field ids |
|---|---|:---:|---|:---:|---|
| `EVENT_SERVER_STARTING`, `EVENT_SERVER_STARTED`, `EVENT_SERVER_STOPPING`, `EVENT_SERVER_STOPPED` | numeric 0, no meaning here | no | numeric 1, no meaning here | no | no |
| `EVENT_PLAYER_JOIN`, `EVENT_PLAYER_LEAVE` | numeric 0 (`FIELD_CHAT_MESSAGE`), not applicable | no | `FIELD_PLAYER_NAME` (UTF-8) | yes | no |
| `EVENT_PLAYER_CHAT` | `FIELD_CHAT_MESSAGE` (UTF-8) | yes | `FIELD_PLAYER_NAME` (UTF-8) | yes | no |
| `EVENT_TICK_START`, `EVENT_TICK_END` | numeric 0, no meaning here | no | numeric 1, no meaning here | no | no |
| `EVENT_PACKET_INBOUND`, `EVENT_PACKET_OUTBOUND` | `FIELD_PACKET_PAYLOAD` (raw bytes) | yes | numeric 1, no meaning here | no | no |
| Any retired, unknown or future id | none | no | none | no | no |

**Last field write wins.** `EventControl::replace_field` overwrites an earlier value for the same numeric field id instead of appending a second value. For C handlers, the host applies each handler's replacements to the shared control immediately after that handler returns, so the next handler sees the updated payload; a later handler can replace the same field again. At the end of dispatch, `emit_chat` and `emit_packet` return the last recorded value (or the original value if there was none). Cancellation does not stop dispatch: subsequent handlers still run, observe the cancelled flag, and may record field changes, but a cancelled chat or packet produces no host output.

## `#[repr(C)]` payload structs

Every event struct begins with `AxionEventHeader`. Sizes and offsets below are pinned by tests in `axion-api/src/abi.rs`; all lengths are byte counts.

| Struct | Layout | Size / pinned offsets | Used by |
|---|---|---|---|
| `AxionStr` | `ptr: *const u8`, `len: u32` | 16 bytes | Borrowed UTF-8 in player/chat events. `ptr` may be null only when `len == 0`; data is borrowed for the call only. |
| `AxionBytes` | `ptr: *const u8`, `len: u32` | 16 bytes | Borrowed raw packet payload in packet events; same lifetime rule. |
| `AxionEventHeader` | `size: u16`, `version: u16`, `event_type: u32`, `flags: u32`, `reserved: [u32; 2]` | 20 bytes; at offset 0 of every event struct | Common prefix; `version` is 1. The v1 host sets only `AXION_EF_CANCELLED` (bit 1); `AXION_EF_CANCELLABLE` (bit 0) is reserved and is not currently set. |
| `AxionEventContext` | `size: u32`, `version: u32`, `subscription: u64`, `host: *const AxionHostApiV1`, `event_type: u32`, `reserved: u32` | 32 bytes; `host` at offset 16 | Passed to every C handler; `host` and the payload pointers are valid for the duration of the callback. |
| `AxionServerEvent` | `header`, `tick: u64` | 32 bytes; `tick` at offset 24 | `EVENT_SERVER_STARTING`, `EVENT_SERVER_STARTED`, `EVENT_SERVER_STOPPING`, `EVENT_SERVER_STOPPED`. |
| `AxionPlayerEvent` | `header`, `player: u64`, `name: AxionStr`, `uuid_be: [u8; 16]`, `reserved: [u32; 2]` | 72 bytes; `player` at offset 24, `uuid_be` at offset 48 | `EVENT_PLAYER_JOIN`, `EVENT_PLAYER_LEAVE`; also embedded as `base` in `AxionPlayerChatEvent`. The UUID is big-endian. |
| `AxionPlayerChatEvent` | `base: AxionPlayerEvent`, `message: AxionStr` | 88 bytes; `message` at offset 72 | `EVENT_PLAYER_CHAT`. |
| `AxionTickEvent` | `header`, `tick: u64`, `delta_ns: u64` | 40 bytes; `delta_ns` at offset 32 | `EVENT_TICK_START`, `EVENT_TICK_END`. |
| `AxionPacketEvent` | `header`, `connection: u64`, `player: u64`, `packet_kind: u32`, `direction: u8`, `phase: u8`, `reserved8: [u8; 2]`, `payload: AxionBytes` | 64 bytes; `payload` at offset 48 | `EVENT_PACKET_INBOUND`, `EVENT_PACKET_OUTBOUND`. `packet_kind` is one of the `PK_*` ids above. |

No Rust-native types (`String`, `Vec`, `Result`, trait objects) cross this boundary. C handlers must not retain borrowed pointers beyond the callback and must not write to `reserved` fields.

## Dispatch order and cancellation visibility

- Handlers are ordered by **priority first (lower value runs earlier), then registration order** (the monotonically increasing subscription id). This holds for both native `EventRegistry` and C subscriptions. Dropping a native `Subscription` or calling `unsubscribe` removes that handler.
- Cancellation is visible to later handlers: native handlers see `EventControl::is_cancelled()`, and C handlers see `AXION_EF_CANCELLED` in `payload.header.flags`. `EventControl::cancel()` does not abort the remaining handlers.
- Field replacements are visible to later handlers in the same dispatch (last write wins per field). Panicking or disabled plugin handlers are skipped; other handlers still run. Where unwinding is available the host reports the failure and disables the offending plugin; note that the workspace release profile uses `panic = "abort"`, which limits containment of foreign unwinds.

## Thread affinity

`AXION_CAP_MULTI_THREAD_DISPATCH` is bit `1 << 5` (value 32) in `axion-api/src/abi.rs` and is advertised by the current host. It means callbacks **may be invoked concurrently from several threads**: lifecycle and tick events run on the server/tick path, player and inbound packet events run on client connection threads, outbound events run on whichever thread sends the packet (including tick broadcasts), and shutdown-related lifecycle events can arrive from the stop/console path.

Consequences for plugin authors:

- Do not assume a handler runs on the tick thread or on the same thread between invocations. Protect plugin-global mutable state with synchronisation, or keep state local to the callback.
- When this capability is advertised, the host API table (and any `get_api("...")` extension obtained from it) must be safe to call from any callback thread. When the bit is clear, hosts must serialize callbacks (see the `Send`/`Sync` safety note in `axion-api/src/export.rs`).
- The priority/registration order and cancellation/field-visibility guarantees apply **within one dispatch**. Concurrent dispatches of different events have no global ordering guarantee beyond the host's own sequencing.
- v1 callbacks are synchronous: strings and byte buffers are borrowed for the call only, and there is no ownership transfer or deferred payload. A blocking callback delays the calling thread; a blocking foreign callback cannot be preempted in-process (preemption would require ABI v2/process isolation).
