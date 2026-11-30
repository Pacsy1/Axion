//! Builders for the 26.3 packets Axion currently sends and parses.
//!
//! Each builder writes the *packet body* only; `crate::frame_packet` adds the length and
//! packet id. Keeping builders as plain functions makes the codec easy to unit-test and
//! lets the server reuse them for broadcasts without allocating intermediate structs.

use crate::codec::{packed_position_xzy, Writer};
use crate::nbt::Nbt;
use crate::registries::Registry;

/// Minecraft Java 26.3 protocol number.
pub const PROTOCOL_VERSION: i32 = 777;
/// Human-readable version advertised in the server list.
pub const VERSION_NAME: &str = "26.3";

/// Status-state packet ids.
pub mod status {
    /// Clientbound server info response.
    pub const SERVER_INFO: u32 = 0x00;
    /// Clientbound pong.
    pub const PONG: u32 = 0x01;
    /// Serverbound status request.
    pub const REQUEST: u32 = 0x00;
    /// Serverbound ping.
    pub const PING: u32 = 0x01;
}

/// Login-state packet ids.
pub mod login {
    /// Clientbound login disconnect.
    pub const DISCONNECT: u32 = 0x00;
    /// Clientbound encryption request; also the serverbound encryption response.
    pub const ENCRYPTION_BEGIN: u32 = 0x01;
    /// Clientbound login success.
    pub const SUCCESS: u32 = 0x02;
    /// Clientbound set compression.
    pub const COMPRESS: u32 = 0x03;
    /// Serverbound login start.
    pub const START: u32 = 0x00;
    /// Serverbound login acknowledged.
    pub const ACKNOWLEDGED: u32 = 0x03;
}

/// Configuration-state packet ids.
pub mod config {
    /// Clientbound disconnect.
    pub const DISCONNECT: u32 = 0x02;
    /// Clientbound and serverbound finish configuration.
    pub const FINISH: u32 = 0x03;
    /// Clientbound and serverbound keep alive.
    pub const KEEP_ALIVE: u32 = 0x04;
    /// Clientbound ping / serverbound pong.
    pub const PING: u32 = 0x05;
    /// Clientbound registry data.
    pub const REGISTRY_DATA: u32 = 0x07;
    /// Clientbound and play-state update tags.
    pub const TAGS: u32 = 0x0e;
    /// Clientbound feature flags.
    pub const FEATURE_FLAGS: u32 = 0x0d;
    /// Clientbound known packs.
    pub const KNOWN_PACKS: u32 = 0x0f;
    /// Serverbound client settings.
    pub const SETTINGS: u32 = 0x00;
    /// Serverbound select known packs.
    pub const SELECT_KNOWN_PACKS: u32 = 0x07;
}

/// Play-state packet ids.
pub mod play {
    /// Spawn entity (players use `player_info` for their profile).
    pub const SPAWN_ENTITY: u32 = 0x01;
    /// Chunk batch finished.
    pub const CHUNK_BATCH_FINISHED: u32 = 0x0b;
    /// Chunk batch start.
    pub const CHUNK_BATCH_START: u32 = 0x0c;
    /// Clientbound disconnect.
    pub const DISCONNECT: u32 = 0x20;
    /// Sync entity position.
    pub const SYNC_ENTITY_POSITION: u32 = 0x23;
    /// Game state change.
    pub const GAME_STATE_CHANGE: u32 = 0x27;
    /// Clientbound keep alive.
    pub const KEEP_ALIVE: u32 = 0x2d;
    /// Chunk data and update light.
    pub const MAP_CHUNK: u32 = 0x2e;
    /// Update light.
    pub const UPDATE_LIGHT: u32 = 0x31;
    /// Join game.
    pub const LOGIN: u32 = 0x32;
    /// Player chat (not used by Axion's simple broadcast).
    pub const PLAYER_CHAT: u32 = 0x42;
    /// Player remove.
    pub const PLAYER_REMOVE: u32 = 0x46;
    /// Player info update.
    pub const PLAYER_INFO: u32 = 0x47;
    /// Player position.
    pub const POSITION: u32 = 0x49;
    /// Update view position.
    pub const UPDATE_VIEW_POSITION: u32 = 0x60;
    /// Update view distance.
    pub const UPDATE_VIEW_DISTANCE: u32 = 0x61;
    /// Spawn position.
    pub const SPAWN_POSITION: u32 = 0x63;
    /// Update health.
    pub const UPDATE_HEALTH: u32 = 0x6a;
    /// Update time.
    pub const UPDATE_TIME: u32 = 0x73;
    /// System chat.
    pub const SYSTEM_CHAT: u32 = 0x7c;
    /// Player list header and footer.
    pub const PLAYERLIST_HEADER: u32 = 0x7d;
    /// Set ticking state.
    pub const SET_TICKING_STATE: u32 = 0x82;

    /// Serverbound accept teleportation.
    pub const TELEPORT_CONFIRM: u32 = 0x00;
    /// Serverbound chunk batch acknowledgement with the client's target rate.
    pub const CHUNK_BATCH_RECEIVED: u32 = 0x0b;
    /// Serverbound chat message.
    pub const CHAT_MESSAGE: u32 = 0x09;
    /// Serverbound client tick end.
    pub const TICK_END: u32 = 0x0d;
    /// Serverbound keep alive.
    pub const KEEP_ALIVE_IN: u32 = 0x1c;
    /// Serverbound position.
    pub const POSITION_IN: u32 = 0x1e;
    /// Serverbound position and look.
    pub const POSITION_LOOK_IN: u32 = 0x1f;
    /// Serverbound player loaded.
    pub const PLAYER_LOADED: u32 = 0x2c;
    /// Serverbound pong.
    pub const PONG_IN: u32 = 0x2d;
}

/// One packet id constant paired with its name in `data/26.3/protocol.json`.
///
/// The [`PACKET_ID_MAPPINGS`] table is consumed by the `packet_ids` verification
/// tool in `axion-tools`, which catches drift between this crate and the
/// vendored protocol document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketIdMapping {
    /// Protocol state (`handshaking`, `status`, `login`, `configuration` or `play`).
    pub state: &'static str,
    /// Wire direction (`toClient` or `toServer`).
    pub direction: &'static str,
    /// Packet name in the protocol JSON mapper.
    pub name: &'static str,
    /// Id implemented by this crate.
    pub id: u32,
    /// Source constant name, used in verification diagnostics.
    pub constant: &'static str,
}

/// Every packet id constant declared above, with its upstream JSON name.
///
/// Keep this table in sync when adding or renaming a constant: the
/// `packet_ids` tool checks each entry against the vendored protocol JSON.
pub const PACKET_ID_MAPPINGS: &[PacketIdMapping] = &[
    PacketIdMapping {
        state: "status",
        direction: "toClient",
        name: "server_info",
        id: status::SERVER_INFO,
        constant: "status::SERVER_INFO",
    },
    PacketIdMapping {
        state: "status",
        direction: "toClient",
        name: "ping",
        id: status::PONG,
        constant: "status::PONG",
    },
    PacketIdMapping {
        state: "status",
        direction: "toServer",
        name: "ping_start",
        id: status::REQUEST,
        constant: "status::REQUEST",
    },
    PacketIdMapping {
        state: "status",
        direction: "toServer",
        name: "ping",
        id: status::PING,
        constant: "status::PING",
    },
    PacketIdMapping {
        state: "login",
        direction: "toClient",
        name: "disconnect",
        id: login::DISCONNECT,
        constant: "login::DISCONNECT",
    },
    PacketIdMapping {
        state: "login",
        direction: "toClient",
        name: "encryption_begin",
        id: login::ENCRYPTION_BEGIN,
        constant: "login::ENCRYPTION_BEGIN",
    },
    PacketIdMapping {
        state: "login",
        direction: "toClient",
        name: "success",
        id: login::SUCCESS,
        constant: "login::SUCCESS",
    },
    PacketIdMapping {
        state: "login",
        direction: "toClient",
        name: "compress",
        id: login::COMPRESS,
        constant: "login::COMPRESS",
    },
    PacketIdMapping {
        state: "login",
        direction: "toServer",
        name: "login_start",
        id: login::START,
        constant: "login::START",
    },
    PacketIdMapping {
        state: "login",
        direction: "toServer",
        name: "login_acknowledged",
        id: login::ACKNOWLEDGED,
        constant: "login::ACKNOWLEDGED",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "disconnect",
        id: config::DISCONNECT,
        constant: "config::DISCONNECT",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "finish_configuration",
        id: config::FINISH,
        constant: "config::FINISH",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "keep_alive",
        id: config::KEEP_ALIVE,
        constant: "config::KEEP_ALIVE",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "ping",
        id: config::PING,
        constant: "config::PING",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "registry_data",
        id: config::REGISTRY_DATA,
        constant: "config::REGISTRY_DATA",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "tags",
        id: config::TAGS,
        constant: "config::TAGS",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "feature_flags",
        id: config::FEATURE_FLAGS,
        constant: "config::FEATURE_FLAGS",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toClient",
        name: "select_known_packs",
        id: config::KNOWN_PACKS,
        constant: "config::KNOWN_PACKS",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toServer",
        name: "settings",
        id: config::SETTINGS,
        constant: "config::SETTINGS",
    },
    PacketIdMapping {
        state: "configuration",
        direction: "toServer",
        name: "select_known_packs",
        id: config::SELECT_KNOWN_PACKS,
        constant: "config::SELECT_KNOWN_PACKS",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "spawn_entity",
        id: play::SPAWN_ENTITY,
        constant: "play::SPAWN_ENTITY",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "chunk_batch_finished",
        id: play::CHUNK_BATCH_FINISHED,
        constant: "play::CHUNK_BATCH_FINISHED",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "chunk_batch_start",
        id: play::CHUNK_BATCH_START,
        constant: "play::CHUNK_BATCH_START",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "kick_disconnect",
        id: play::DISCONNECT,
        constant: "play::DISCONNECT",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "sync_entity_position",
        id: play::SYNC_ENTITY_POSITION,
        constant: "play::SYNC_ENTITY_POSITION",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "game_state_change",
        id: play::GAME_STATE_CHANGE,
        constant: "play::GAME_STATE_CHANGE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "keep_alive",
        id: play::KEEP_ALIVE,
        constant: "play::KEEP_ALIVE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "map_chunk",
        id: play::MAP_CHUNK,
        constant: "play::MAP_CHUNK",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "update_light",
        id: play::UPDATE_LIGHT,
        constant: "play::UPDATE_LIGHT",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "login",
        id: play::LOGIN,
        constant: "play::LOGIN",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "player_chat",
        id: play::PLAYER_CHAT,
        constant: "play::PLAYER_CHAT",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "player_remove",
        id: play::PLAYER_REMOVE,
        constant: "play::PLAYER_REMOVE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "player_info",
        id: play::PLAYER_INFO,
        constant: "play::PLAYER_INFO",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "position",
        id: play::POSITION,
        constant: "play::POSITION",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "update_view_position",
        id: play::UPDATE_VIEW_POSITION,
        constant: "play::UPDATE_VIEW_POSITION",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "update_view_distance",
        id: play::UPDATE_VIEW_DISTANCE,
        constant: "play::UPDATE_VIEW_DISTANCE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "spawn_position",
        id: play::SPAWN_POSITION,
        constant: "play::SPAWN_POSITION",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "update_health",
        id: play::UPDATE_HEALTH,
        constant: "play::UPDATE_HEALTH",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "update_time",
        id: play::UPDATE_TIME,
        constant: "play::UPDATE_TIME",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "system_chat",
        id: play::SYSTEM_CHAT,
        constant: "play::SYSTEM_CHAT",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "playerlist_header",
        id: play::PLAYERLIST_HEADER,
        constant: "play::PLAYERLIST_HEADER",
    },
    PacketIdMapping {
        state: "play",
        direction: "toClient",
        name: "set_ticking_state",
        id: play::SET_TICKING_STATE,
        constant: "play::SET_TICKING_STATE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "teleport_confirm",
        id: play::TELEPORT_CONFIRM,
        constant: "play::TELEPORT_CONFIRM",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "chunk_batch_received",
        id: play::CHUNK_BATCH_RECEIVED,
        constant: "play::CHUNK_BATCH_RECEIVED",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "chat_message",
        id: play::CHAT_MESSAGE,
        constant: "play::CHAT_MESSAGE",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "tick_end",
        id: play::TICK_END,
        constant: "play::TICK_END",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "keep_alive",
        id: play::KEEP_ALIVE_IN,
        constant: "play::KEEP_ALIVE_IN",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "position",
        id: play::POSITION_IN,
        constant: "play::POSITION_IN",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "position_look",
        id: play::POSITION_LOOK_IN,
        constant: "play::POSITION_LOOK_IN",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "player_loaded",
        id: play::PLAYER_LOADED,
        constant: "play::PLAYER_LOADED",
    },
    PacketIdMapping {
        state: "play",
        direction: "toServer",
        name: "pong",
        id: play::PONG_IN,
        constant: "play::PONG_IN",
    },
];

/// Escapes a string for embedding in the server list JSON.
pub fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Builds the server list JSON response.
pub fn status_json(motd: &str, max_players: usize, online: usize) -> String {
    format!(
        concat!(
            "{{\"version\":{{\"name\":\"26.3\",\"protocol\":777}},",
            "\"players\":{{\"max\":{},\"online\":{},\"sample\":[]}},",
            "\"description\":{{\"text\":\"{}\"}}}}"
        ),
        max_players,
        online,
        json_escape(motd)
    )
}

/// Status response body.
pub fn status_server_info(motd: &str, max_players: usize, online: usize) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(&status_json(motd, max_players, online));
    out.into_inner()
}

/// Status pong body.
pub fn status_pong(time: i64) -> Vec<u8> {
    let mut out = Writer::with_capacity(8);
    out.write_i64(time);
    out.into_inner()
}

/// Login disconnect body (a JSON text component in 26.3).
pub fn login_disconnect(reason: &str) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(&format!("{{\"text\":\"{}\"}}", json_escape(reason)));
    out.into_inner()
}

/// A profile property attached to a successful online-mode login.
#[derive(Clone, Copy, Debug)]
pub struct LoginProperty<'a> {
    pub name: &'a str,
    pub value: &'a str,
    pub signature: Option<&'a str>,
}

/// Login success body with optional Mojang profile properties.
pub fn login_success_with_properties(
    uuid: &[u8; 16],
    username: &str,
    properties: &[LoginProperty<'_>],
    session_id: &[u8; 16],
) -> Vec<u8> {
    let mut out = Writer::with_capacity(128);
    out.write_uuid(uuid)
        .write_string(username)
        .write_varint(properties.len() as i32);
    for property in properties {
        out.write_string(property.name)
            .write_string(property.value)
            .write_option(property.signature, Writer::write_string);
    }
    out.write_uuid(session_id);
    out.into_inner()
}

/// Login success body with no profile properties.
pub fn login_success(uuid: &[u8; 16], username: &str, session_id: &[u8; 16]) -> Vec<u8> {
    login_success_with_properties(uuid, username, &[], session_id)
}

/// Encryption Begin body. `public_key` is a DER-encoded X.509 public key.
pub fn login_encryption_begin(
    server_id: &str,
    public_key: &[u8],
    verify_token: &[u8],
    should_authenticate: bool,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(public_key.len() + verify_token.len() + 16);
    out.write_string(server_id)
        .write_byte_array(public_key)
        .write_byte_array(verify_token)
        .write_bool(should_authenticate);
    out.into_inner()
}

/// Set Compression body. Negative thresholds disable compression.
pub fn login_compress(threshold: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(5);
    out.write_varint(threshold);
    out.into_inner()
}

/// Parses an Encryption Begin response into `(shared_secret, verify_token)`.
pub fn parse_encryption_response(body: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut cursor = crate::codec::Cursor::new(body);
    let secret = cursor.read_byte_array().ok()?;
    let token = cursor.read_byte_array().ok()?;
    if !cursor.is_empty() {
        return None;
    }
    Some((secret, token))
}

/// Configuration registry data body. The NBT bytes are already complete unnamed roots.
pub fn config_registry_data(registry: &Registry) -> Vec<u8> {
    let mut out = Writer::with_capacity(256);
    out.write_string(&registry.id)
        .write_varint(registry.entries.len() as i32);
    for entry in &registry.entries {
        out.write_string(entry.key);
        if entry.nbt.is_empty() {
            out.write_bool(false);
        } else {
            out.write_bool(true).write_bytes(entry.nbt);
        }
    }
    out.into_inner()
}

/// Builds an empty `select_known_packs` body (26.3 packet `0x0f`).
pub fn config_select_known_packs() -> Vec<u8> {
    let mut out = Writer::with_capacity(1);
    out.write_varint(0);
    out.into_inner()
}

/// Builds the configuration `update_tags` body (26.3 packet `0x0e`).
///
/// The vanilla client refuses `Finish Configuration` unless the tags used by
/// default item component values are defined. Axion has no custom items yet, so
/// the required tags are present with empty entry lists; the client resolves
/// them during configuration and does not need any member ids.
pub fn config_update_tags() -> Vec<u8> {
    const GROUPS: &[(&str, &[&str])] = &[
        (
            "minecraft:banner_pattern",
            &[
                "minecraft:pattern_item/bordure_indented",
                "minecraft:pattern_item/creeper",
                "minecraft:pattern_item/field_masoned",
                "minecraft:pattern_item/flow",
                "minecraft:pattern_item/flower",
                "minecraft:pattern_item/globe",
                "minecraft:pattern_item/guster",
                "minecraft:pattern_item/mojang",
                "minecraft:pattern_item/piglin",
                "minecraft:pattern_item/skull",
            ],
        ),
        (
            "minecraft:block_transformer",
            &["minecraft:axe", "minecraft:hoe", "minecraft:shovel"],
        ),
        (
            "minecraft:damage_type",
            &[
                "minecraft:bypasses_shield",
                "minecraft:is_explosion",
                "minecraft:is_fire",
            ],
        ),
        (
            "minecraft:jukebox_song",
            &[
                "minecraft:11",
                "minecraft:13",
                "minecraft:5",
                "minecraft:blocks",
                "minecraft:bounce",
                "minecraft:cat",
                "minecraft:chirp",
                "minecraft:creator",
                "minecraft:creator_music_box",
                "minecraft:far",
                "minecraft:lava_chicken",
                "minecraft:mall",
                "minecraft:mellohi",
                "minecraft:otherside",
                "minecraft:pigstep",
                "minecraft:precipice",
                "minecraft:relic",
                "minecraft:stal",
                "minecraft:strad",
                "minecraft:tears",
                "minecraft:wait",
                "minecraft:ward",
            ],
        ),
        (
            "minecraft:trim_material",
            &[
                "minecraft:amethyst",
                "minecraft:copper",
                "minecraft:diamond",
                "minecraft:emerald",
                "minecraft:gold",
                "minecraft:iron",
                "minecraft:lapis",
                "minecraft:netherite",
                "minecraft:quartz",
                "minecraft:redstone",
                "minecraft:resin",
            ],
        ),
        (
            "minecraft:chicken_variant",
            &["minecraft:cold", "minecraft:temperate", "minecraft:warm"],
        ),
    ];
    let mut out = Writer::with_capacity(512);
    out.write_varint(GROUPS.len() as i32);
    for (registry, tags) in GROUPS {
        out.write_string(registry).write_varint(tags.len() as i32);
        for tag in *tags {
            out.write_string(tag).write_varint(0);
        }
    }
    out.into_inner()
}

/// Configuration keep-alive body.
pub fn keep_alive(id: i64) -> Vec<u8> {
    let mut out = Writer::with_capacity(8);
    out.write_i64(id);
    out.into_inner()
}

/// Configuration ping body.
pub fn config_ping(id: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(4);
    out.write_i32(id);
    out.into_inner()
}

/// Join-game body.
#[allow(clippy::too_many_arguments)]
pub fn play_login(
    entity_id: i32,
    hardcore: bool,
    max_players: i32,
    view_distance: i32,
    simulation_distance: i32,
    dimension: i32,
    dimension_name: &str,
    hashed_seed: i64,
    gamemode: i8,
    previous_gamemode: u8,
    is_flat: bool,
    sea_level: i32,
    online_mode: bool,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(128);
    out.write_i32(entity_id).write_bool(hardcore);
    out.write_varint(3);
    for name in [
        "minecraft:overworld",
        "minecraft:the_nether",
        "minecraft:the_end",
    ] {
        out.write_string(name);
    }
    out.write_varint(max_players)
        .write_varint(view_distance)
        .write_varint(simulation_distance)
        .write_bool(false)
        .write_bool(true)
        .write_bool(false);
    // SpawnInfo
    out.write_varint(dimension)
        .write_string(dimension_name)
        .write_i64(hashed_seed)
        .write_u8(gamemode as u8)
        .write_u8(previous_gamemode)
        .write_bool(false)
        .write_bool(is_flat)
        .write_bool(false) // death location: absent
        .write_varint(0)
        .write_varint(sea_level);
    out.write_bool(online_mode).write_bool(false);
    out.into_inner()
}

/// Spawn position body using the packed X/Z/Y `GlobalPos` layout.
pub fn play_spawn_position(
    dimension: &str,
    x: i32,
    y: i32,
    z: i32,
    yaw: f32,
    pitch: f32,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(32);
    out.write_string(dimension)
        .write_u64(packed_position_xzy(x, y, z))
        .write_f32(yaw)
        .write_f32(pitch);
    out.into_inner()
}

/// Information about one tab-list entry.
#[derive(Debug, Clone)]
pub struct TabEntry<'a> {
    /// Player UUID (16 raw bytes).
    pub uuid: &'a [u8; 16],
    /// User name.
    pub name: &'a str,
    /// Survival=0, creative=1, etc.
    pub gamemode: i32,
    /// Ping in milliseconds.
    pub latency: i32,
}

/// Player info body with the `add_player`, gamemode, listed and latency actions.
pub fn play_player_info_add(entries: &[TabEntry<'_>]) -> Vec<u8> {
    const ADD_PLAYER: u8 = 1 << 0;
    const UPDATE_GAME_MODE: u8 = 1 << 2;
    const UPDATE_LISTED: u8 = 1 << 3;
    const UPDATE_LATENCY: u8 = 1 << 4;
    let mut out = Writer::with_capacity(64);
    out.write_u8(ADD_PLAYER | UPDATE_GAME_MODE | UPDATE_LISTED | UPDATE_LATENCY);
    out.write_varint(entries.len() as i32);
    for entry in entries {
        out.write_uuid(entry.uuid);
        out.write_string(entry.name).write_varint(0); // profile properties
        out.write_varint(entry.gamemode);
        out.write_varint(1); // listed (varint in 26.3)
        out.write_varint(entry.latency);
    }
    out.into_inner()
}

/// Player info body with only the remove action.
pub fn play_player_remove(uuids: &[&[u8; 16]]) -> Vec<u8> {
    let mut out = Writer::with_capacity(32);
    out.write_varint(uuids.len() as i32);
    for uuid in uuids {
        out.write_uuid(uuid);
    }
    out.into_inner()
}

/// Spawn entity body. A zero velocity is encoded as one byte.
#[allow(clippy::too_many_arguments)]
pub fn play_spawn_entity(
    entity_id: i32,
    uuid: &[u8; 16],
    entity_type: i32,
    x: f64,
    y: f64,
    z: f64,
    yaw: i8,
    pitch: i8,
    head_pitch: i8,
    object_data: i32,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(64);
    out.write_varint(entity_id)
        .write_uuid(uuid)
        .write_varint(entity_type)
        .write_f64(x)
        .write_f64(y)
        .write_f64(z)
        .write_u8(0) // zero velocity
        .write_u8(yaw as u8)
        .write_u8(pitch as u8)
        .write_u8(head_pitch as u8)
        .write_varint(object_data);
    out.into_inner()
}

/// Player position/teleport body. Flags is the `PositionUpdateRelatives` bitmask.
#[allow(clippy::too_many_arguments)]
pub fn play_position(
    teleport_id: i32,
    x: f64,
    y: f64,
    z: f64,
    yaw: f32,
    pitch: f32,
    flags: u32,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(64);
    out.write_varint(teleport_id)
        .write_f64(x)
        .write_f64(y)
        .write_f64(z)
        .write_f64(0.0)
        .write_f64(0.0)
        .write_f64(0.0)
        .write_f32(yaw)
        .write_f32(pitch)
        .write_u32(flags);
    out.into_inner()
}

/// Sync entity position body (linear variant).
pub fn play_sync_entity_position(
    entity_id: i32,
    x: f64,
    y: f64,
    z: f64,
    yaw: f32,
    pitch: f32,
    on_ground: bool,
) -> Vec<u8> {
    let mut out = Writer::with_capacity(48);
    out.write_varint(entity_id)
        .write_varint(0)
        .write_f64(x)
        .write_f64(y)
        .write_f64(z)
        .write_f32(yaw)
        .write_f32(pitch)
        .write_bool(on_ground);
    out.into_inner()
}

/// Sets the client tick rate. 20 TPS, not frozen.
pub fn play_set_ticking_state(tps: f32) -> Vec<u8> {
    let mut out = Writer::with_capacity(5);
    out.write_f32(tps).write_bool(false);
    out.into_inner()
}

/// Game state change body.
pub fn play_game_state_change(reason: u8, value: f32) -> Vec<u8> {
    let mut out = Writer::with_capacity(5);
    out.write_u8(reason).write_f32(value);
    out.into_inner()
}

/// Update time body with no custom clocks.
pub fn play_update_time(age: i64) -> Vec<u8> {
    let mut out = Writer::with_capacity(5);
    out.write_i64(age).write_varint(0);
    out.into_inner()
}

/// Update view position body.
pub fn play_update_view_position(cx: i32, cz: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(4);
    out.write_varint(cx).write_varint(cz);
    out.into_inner()
}

/// Update view distance body.
pub fn play_update_view_distance(view_distance: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(2);
    out.write_varint(view_distance);
    out.into_inner()
}

/// System chat body. A bare NBT string is a valid text component.
pub fn play_system_chat(message: &str, action_bar: bool) -> Vec<u8> {
    let mut out = Writer::with_capacity(message.len() + 8);
    Nbt::String(message.to_owned()).encode(&mut out);
    out.write_bool(action_bar);
    out.into_inner()
}

/// Kick/disconnect body (unnamed NBT text component).
pub fn play_disconnect(message: &str) -> Vec<u8> {
    Nbt::String(message.to_owned()).to_bytes()
}

/// Player list header/footer body.
pub fn play_playerlist_header(header: &str, footer: &str) -> Vec<u8> {
    let mut out = Writer::with_capacity(header.len() + footer.len() + 8);
    Nbt::String(header.to_owned()).encode(&mut out);
    Nbt::String(footer.to_owned()).encode(&mut out);
    out.into_inner()
}

/// Update health body.
pub fn play_update_health(health: f32, food: i32, saturation: f32) -> Vec<u8> {
    let mut out = Writer::with_capacity(12);
    out.write_f32(health)
        .write_varint(food)
        .write_f32(saturation);
    out.into_inner()
}

/// Empty chunk batch start body.
pub fn play_chunk_batch_start() -> Vec<u8> {
    Vec::new()
}

/// Chunk batch finished body.
pub fn play_chunk_batch_finished(size: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(2);
    out.write_varint(size);
    out.into_inner()
}

/// Serialises one empty (all-air) chunk section: non-empty count, fluid count, block
/// container (single air), biome container (single biome id 0).
fn empty_section(biome: i32) -> Vec<u8> {
    let mut out = Writer::with_capacity(8);
    out.write_u16(0) // non-air block count
        .write_u16(0) // fluid count
        .write_u8(0) // single-value block container
        .write_varint(0) // air
        .write_u8(0) // single-value biome container
        .write_varint(biome);
    out.into_inner()
}

/// Builds the inner `chunkData` byte array for a flat all-air chunk.
pub fn empty_chunk_data(sections: usize, biome: i32) -> Vec<u8> {
    let mut section_data = Writer::with_capacity(sections * 8);
    for _ in 0..sections {
        section_data.write_bytes(&empty_section(biome));
    }
    section_data.into_inner()
}

/// Builds a per-chunk `update_light` body with all generated sections lit.
///
/// 26.3 light masks are `ByteArray` bitsets covering sections `-1..=sections`.
/// Bit `n` maps to section `n - 1`, so generated sections `0..sections` occupy
/// bits `1..=sections`. Each flagged section needs one packed 4-bit-per-block
/// array of 2048 bytes.
pub fn play_update_light(cx: i32, cz: i32, sections: usize) -> Vec<u8> {
    let mask_len = (sections + 2).div_ceil(8).max(1);
    let mut sky_mask = vec![0u8; mask_len];
    let mut block_mask = vec![0u8; mask_len];
    let mut empty_sky = vec![0u8; mask_len];
    let mut empty_block = vec![0u8; mask_len];
    empty_sky[0] |= 1; // section -1
    empty_block[0] |= 1; // section -1
    for section in 0..sections {
        let bit = section + 1;
        sky_mask[bit / 8] |= 1 << (bit % 8);
        block_mask[bit / 8] |= 1 << (bit % 8);
    }
    let last_bit = sections + 1;
    empty_sky[last_bit / 8] |= 1 << (last_bit % 8);
    empty_block[last_bit / 8] |= 1 << (last_bit % 8);

    let mut out = Writer::with_capacity(sections * 4096 + mask_len * 4 + 64);
    out.write_varint(cx)
        .write_varint(cz)
        .write_byte_array(&sky_mask)
        .write_byte_array(&block_mask)
        .write_byte_array(&empty_sky)
        .write_byte_array(&empty_block);
    out.write_varint(sections as i32);
    for _ in 0..sections {
        out.write_byte_array(&[0xff; 2048]);
    }
    out.write_varint(sections as i32);
    for _ in 0..sections {
        out.write_byte_array(&[0x00; 2048]);
    }
    out.into_inner()
}

/// Builds a `map_chunk` body with no block entities and no light data.
pub fn play_map_chunk(cx: i32, cz: i32, chunk_data: &[u8]) -> Vec<u8> {
    let mut out = Writer::with_capacity(chunk_data.len() + 32);
    out.write_i32(cx).write_i32(cz);
    out.write_varint(0); // heightmaps: none (vanilla client accepts this)
    out.write_byte_array(chunk_data);
    out.write_varint(0); // block entities
    out.write_byte_array(&[]); // sky light mask
    out.write_byte_array(&[]); // block light mask
    out.write_byte_array(&[]); // empty sky light mask
    out.write_byte_array(&[]); // empty block light mask
    out.write_varint(0); // sky light arrays
    out.write_varint(0); // block light arrays
    out.into_inner()
}

/// Parses a 26.3 serverbound chat body and returns the message text.
///
/// Signature, offset, acknowledgement and checksum fields are validated but
/// ignored; Axion does not implement signed chat in 0.1.
pub fn parse_chat_message(body: &[u8]) -> Option<String> {
    let mut cursor = crate::codec::Cursor::new(body);
    let message = cursor.read_string().ok()?.to_owned();
    cursor.read_i64().ok()?; // timestamp
    cursor.read_i64().ok()?; // salt
    if cursor.read_bool().ok()? {
        cursor.read_bytes(256).ok()?; // signature
    }
    cursor.read_varint().ok()?; // offset
    cursor.read_bytes(3).ok()?; // acknowledged
    cursor.read_u8().ok()?; // checksum
    Some(message)
}

/// Parses a serverbound keep-alive body.
pub fn parse_keep_alive(body: &[u8]) -> Option<i64> {
    crate::codec::Cursor::new(body).read_i64().ok()
}

/// Parses a handshake body.
pub fn parse_handshake(body: &[u8]) -> Option<(i32, String, u16, i32)> {
    let mut cursor = crate::codec::Cursor::new(body);
    let version = cursor.read_varint().ok()?;
    let host = cursor.read_string().ok()?;
    let port = cursor.read_u16().ok()?;
    let next_state = cursor.read_varint().ok()?;
    Some((version, host, port, next_state))
}

/// Parses a login start body into username and UUID.
pub fn parse_login_start(body: &[u8]) -> Option<(String, [u8; 16])> {
    let mut cursor = crate::codec::Cursor::new(body);
    let username = cursor.read_string().ok()?;
    let uuid = cursor.read_uuid().ok()?;
    Some((username, uuid))
}

/// Parses a position or position-and-look body.
pub fn parse_position(body: &[u8], look: bool) -> Option<(f64, f64, f64, f32, f32)> {
    let mut cursor = crate::codec::Cursor::new(body);
    let x = cursor.read_f64().ok()?;
    let y = cursor.read_f64().ok()?;
    let z = cursor.read_f64().ok()?;
    let (yaw, pitch) = if look {
        (cursor.read_f32().ok()?, cursor.read_f32().ok()?)
    } else {
        (0.0, 0.0)
    };
    cursor.read_u8().ok()?; // movement flags
    Some((x, y, z, yaw, pitch))
}

/// Parses a 26.3 teleport confirmation, including the accepted position.
pub fn parse_teleport_confirm(body: &[u8]) -> Option<(i32, f64, f64, f64, f32, f32)> {
    let mut cursor = crate::codec::Cursor::new(body);
    let id = cursor.read_varint().ok()?;
    let x = cursor.read_f64().ok()?;
    let y = cursor.read_f64().ok()?;
    let z = cursor.read_f64().ok()?;
    let y_rot = cursor.read_f32().ok()?;
    let x_rot = cursor.read_f32().ok()?;
    Some((id, x, y, z, y_rot, x_rot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{frame_packet, Cursor};

    #[test]
    fn packet_id_table_has_unique_entries() {
        let mut seen = std::collections::BTreeSet::new();
        for entry in PACKET_ID_MAPPINGS {
            assert!(
                seen.insert((entry.state, entry.direction, entry.id)),
                "duplicate packet id table entry: {:?}",
                entry
            );
        }
        assert!(!seen.is_empty());
    }

    #[test]
    fn status_json_has_version() {
        let json = status_json("Axion", 20, 3);
        assert!(json.contains("\"protocol\":777"));
        assert!(json.contains("\"online\":3"));
    }

    #[test]
    fn login_success_has_four_uuids() {
        let uuid = [7u8; 16];
        let body = login_success(&uuid, "Steve", &uuid);
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_uuid().unwrap(), uuid);
        assert_eq!(cursor.read_string().unwrap(), "Steve");
        assert_eq!(cursor.read_varint().unwrap(), 0);
        assert_eq!(cursor.read_uuid().unwrap(), uuid);
        assert!(cursor.is_empty());
    }

    #[test]
    fn map_chunk_roundtrip_shape() {
        let data = empty_chunk_data(24, 0);
        let body = play_map_chunk(1, -2, &data);
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_i32().unwrap(), 1);
        assert_eq!(cursor.read_i32().unwrap(), -2);
        assert_eq!(cursor.read_varint().unwrap(), 0);
        assert_eq!(cursor.read_byte_array().unwrap().len(), data.len());
    }

    #[test]
    fn framed_packet_has_correct_length() {
        let body = vec![1, 2, 3];
        let frame = frame_packet(0x2d, &body);
        let mut cursor = Cursor::new(&frame);
        assert_eq!(cursor.read_varint().unwrap(), 4);
        assert_eq!(cursor.read_varint().unwrap(), 0x2d);
        assert_eq!(cursor.read_bytes(3).unwrap(), &[1, 2, 3]);
    }

    #[test]
    fn position_flags_are_fixed_u32() {
        let body = play_position(1, 1.0, 2.0, 3.0, 0.0, 0.0, 0x0102_0304);
        assert_eq!(&body[body.len() - 4..], &[1, 2, 3, 4]);
    }

    #[test]
    fn update_light_has_chunk_coordinates_and_four_byte_masks() {
        let body = play_update_light(-3, 7, 24);
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_varint().unwrap(), -3);
        assert_eq!(cursor.read_varint().unwrap(), 7);
        assert_eq!(cursor.read_byte_array().unwrap().len(), 4);
        assert_eq!(cursor.read_byte_array().unwrap().len(), 4);
        assert_eq!(cursor.read_byte_array().unwrap().len(), 4);
        assert_eq!(cursor.read_byte_array().unwrap().len(), 4);
    }

    #[test]
    fn chat_parser_consumes_all_fields() {
        let mut body = Writer::new();
        body.write_string("hello")
            .write_i64(1)
            .write_i64(2)
            .write_bool(false)
            .write_varint(0)
            .write_bytes(&[0, 0, 0])
            .write_u8(9);
        assert_eq!(
            parse_chat_message(&body.into_inner()).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn encryption_response_rejects_malformed_bodies() {
        assert!(parse_encryption_response(&[]).is_none());
        let mut missing_token = Writer::new();
        missing_token.write_byte_array(&[1, 2, 3]);
        assert!(parse_encryption_response(missing_token.as_slice()).is_none());

        let mut trailing = Writer::new();
        trailing
            .write_byte_array(&[1, 2, 3])
            .write_byte_array(&[4, 5, 6])
            .write_u8(0);
        assert!(parse_encryption_response(trailing.as_slice()).is_none());

        let mut valid = Writer::new();
        valid
            .write_byte_array(&[1, 2, 3])
            .write_byte_array(&[4, 5, 6]);
        assert_eq!(
            parse_encryption_response(valid.as_slice()),
            Some((vec![1, 2, 3], vec![4, 5, 6]))
        );
    }

    #[test]
    fn teleport_confirm_parser_reads_accepted_position() {
        let mut body = Writer::new();
        body.write_varint(42)
            .write_f64(1.5)
            .write_f64(64.0)
            .write_f64(-2.5)
            .write_f32(90.0)
            .write_f32(-10.0);
        let parsed = parse_teleport_confirm(&body.into_inner()).unwrap();
        assert_eq!(parsed.0, 42);
        assert_eq!(parsed.1, 1.5);
        assert_eq!(parsed.4, 90.0);
    }

    #[test]
    fn update_tags_body_declares_required_groups() {
        let body = config_update_tags();
        let mut cursor = Cursor::new(&body);
        assert_eq!(cursor.read_varint().unwrap(), 6);
        let mut damage_tags = Vec::new();
        for _ in 0..6 {
            let registry = cursor.read_string().unwrap();
            let count = cursor.read_varint().unwrap();
            assert!(count > 0);
            for _ in 0..count {
                let tag = cursor.read_string().unwrap();
                assert_eq!(cursor.read_varint().unwrap(), 0);
                if registry == "minecraft:damage_type" {
                    damage_tags.push(tag.to_owned());
                }
            }
        }
        assert!(cursor.is_empty());
        assert!(damage_tags.contains(&"minecraft:bypasses_shield".to_owned()));
        assert!(damage_tags.contains(&"minecraft:is_explosion".to_owned()));
        assert!(damage_tags.contains(&"minecraft:is_fire".to_owned()));
    }
}
