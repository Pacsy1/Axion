//! # axion-api
//!
//! Plugin API for the Axion Minecraft server. This crate has **zero external
//! dependencies**: it uses only `core` and `std`.
//!
//! ## Two API paths
//!
//! 1. **Native Rust plugins.** Implement [`Plugin`], receive a
//!    [`PluginContext`] from the core, and register handlers on its
//!    [`EventRegistry`]. This path is used for statically linked or
//!    in-process plugins and is ergonomic: event payloads are owned Rust
//!    values ([`EventPayload`]) and errors are typed ([`PluginError`]).
//! 2. **C ABI v1 plugins.** A `cdylib` exposes a [`abi::AxionPluginV1`]
//!    descriptor and four lifecycle entry points. [`export_plugin!`] generates
//!    those symbols from any `Default + Plugin` type. C plugins may subscribe
//!    to events via the host table's `subscribe` function; the macro itself
//!    only guarantees that lifecycle, logging, and tick services work.
//!
//! [`abi`] is the binary boundary and is frozen for
//! [`abi::AXION_ABI_VERSION`] 1.
//!
//! ## ABI stability rules
//!
//! - All ABI structs are `#[repr(C)]`; field order, size, and alignment are
//!   part of the contract. Tests in [`abi`] pin sizes and offsets.
//! - Never pass Rust-native types (`String`, `Vec`, `Result`, trait objects)
//!   across the boundary. Use [`abi::AxionStr`] and [`abi::AxionBytes`] for
//!   borrowed data, and `u32` status codes for results.
//! - Pointers passed across the boundary are borrowed unless documented
//!   otherwise; the owner must keep the data alive for the duration of the
//!   call. `null` is only valid where explicitly allowed.
//! - Adding a field requires a new struct `version` (and usually a new API
//!   name); removing, reordering, or resizing a field is a breaking change.
//! - Handles ([`abi::AxionHandle`]) are opaque `u64` values. Only the issuer
//!   may interpret them, and `0` always means "no handle".
//! - Handler dispatch order is priority first (lower runs earlier), then
//!   registration order. Cancellation is visible to later handlers.
//!
//! The frozen event ids, packet kinds, field ids, `#[repr(C)]` payload layouts
//! and dispatch/thread-affinity rules are reviewed in the repository-root
//! `EVENT_CATALOGUE.md`. The dependency-free integration test
//! `axion-api/tests/event_catalogue.rs` checks that every public `EVENT_*` and
//! `PK_*` constant in this crate is documented there. Ids are append-only:
//! retired ids are reserved and never reused.
//!
//! Raw-pointer conversions live only in [`util`] and are documented with
//! `# Safety` sections.

pub mod abi;
pub mod command;
pub mod event;
pub mod export;
pub mod util;

pub use command::{
    parse_command_args, CommandHandle, CommandHandler, CommandInvocation, CommandRegistrar,
    CommandResult, CommandSource, CommandStatus,
};
pub use event::{
    EventControl, EventHandler, EventPayload, EventRegistry, Subscription, FIELD_CHAT_MESSAGE,
    FIELD_PACKET_PAYLOAD, FIELD_PLAYER_NAME,
};
pub use plugin::{NoopServices, Plugin, PluginContext, PluginError, PluginMeta, PluginServices};

pub mod plugin;

/// Server is starting.
pub const EVENT_SERVER_STARTING: u32 = 1;
/// Server has started.
pub const EVENT_SERVER_STARTED: u32 = 2;
/// Server is stopping.
pub const EVENT_SERVER_STOPPING: u32 = 3;
/// Server has stopped.
pub const EVENT_SERVER_STOPPED: u32 = 4;
/// A player joined.
pub const EVENT_PLAYER_JOIN: u32 = 10;
/// A player left.
pub const EVENT_PLAYER_LEAVE: u32 = 11;
/// A player sent a chat message.
pub const EVENT_PLAYER_CHAT: u32 = 12;
/// Start of a server tick.
pub const EVENT_TICK_START: u32 = 20;
/// End of a server tick.
pub const EVENT_TICK_END: u32 = 21;
/// Inbound packet intercepted.
pub const EVENT_PACKET_INBOUND: u32 = 30;
/// Outbound packet intercepted.
pub const EVENT_PACKET_OUTBOUND: u32 = 31;

/// Unclassified/unknown packet.
pub const PK_UNKNOWN: u32 = 0;
/// Handshake packet.
pub const PK_HANDSHAKE: u32 = 1;
/// Status request packet.
pub const PK_STATUS_REQUEST: u32 = 2;
/// Ping packet.
pub const PK_PING: u32 = 3;
/// Login start packet.
pub const PK_LOGIN_START: u32 = 4;
/// Login acknowledgement packet.
pub const PK_LOGIN_ACK: u32 = 5;
/// Finish configuration packet.
pub const PK_FINISH_CONFIG: u32 = 6;
/// Chat packet.
pub const PK_CHAT: u32 = 7;
/// Movement packet.
pub const PK_MOVEMENT: u32 = 8;
/// Keep-alive packet.
pub const PK_KEEP_ALIVE: u32 = 9;
/// Player loaded packet.
pub const PK_PLAYER_LOADED: u32 = 10;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_and_packet_ids_are_stable() {
        assert_eq!(
            [
                EVENT_SERVER_STARTING,
                EVENT_SERVER_STARTED,
                EVENT_SERVER_STOPPING,
                EVENT_SERVER_STOPPED,
                EVENT_PLAYER_JOIN,
                EVENT_PLAYER_LEAVE,
                EVENT_PLAYER_CHAT,
                EVENT_TICK_START,
                EVENT_TICK_END,
                EVENT_PACKET_INBOUND,
                EVENT_PACKET_OUTBOUND,
            ],
            [1, 2, 3, 4, 10, 11, 12, 20, 21, 30, 31]
        );
        assert_eq!(
            [
                PK_UNKNOWN,
                PK_HANDSHAKE,
                PK_STATUS_REQUEST,
                PK_PING,
                PK_LOGIN_START,
                PK_LOGIN_ACK,
                PK_FINISH_CONFIG,
                PK_CHAT,
                PK_MOVEMENT,
                PK_KEEP_ALIVE,
                PK_PLAYER_LOADED,
            ],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
    }
}
