//! Minecraft Java Edition 26.3 (protocol 777) wire codec for Axion.
//!
//! This crate contains only byte-level protocol logic: primitives, NBT, packet builders
//! and pre-encoded vanilla registries. It performs no I/O and knows nothing about the
//! server's plugin API, which keeps protocol changes isolated from plugins.

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod codec;
pub mod compression;
pub mod crypto;
pub mod nbt;
pub mod packets;
pub mod registries;

pub use codec::{
    frame_packet, offline_uuid, packed_position_xzy, pseudo_uuid_v4, Cursor, DecodeError,
    FrameDecoder, Result, Writer, MAX_FRAME_LEN,
};
pub use compression::frame_packet_compressed;
pub use packets::{PROTOCOL_VERSION, VERSION_NAME};

/// Stable packet-kind constants used by the plugin API.
pub mod kinds {
    pub const UNKNOWN: u32 = 0;
    pub const HANDSHAKE: u32 = 1;
    pub const STATUS_REQUEST: u32 = 2;
    pub const PING: u32 = 3;
    pub const LOGIN_START: u32 = 4;
    pub const LOGIN_ACK: u32 = 5;
    pub const FINISH_CONFIG: u32 = 6;
    pub const CHAT: u32 = 7;
    pub const MOVEMENT: u32 = 8;
    pub const KEEP_ALIVE: u32 = 9;
    pub const PLAYER_LOADED: u32 = 10;
}
