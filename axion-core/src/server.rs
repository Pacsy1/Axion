//! TCP accept loop, protocol state machine and tick loop.

use std::fs::File;
use std::io::{self, BufRead, Read};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use axion_api::{
    Plugin, EVENT_PACKET_INBOUND, EVENT_PLAYER_JOIN, EVENT_PLAYER_LEAVE, EVENT_SERVER_STARTED,
    EVENT_SERVER_STARTING, EVENT_SERVER_STOPPED, EVENT_SERVER_STOPPING, EVENT_TICK_END,
    EVENT_TICK_START,
};
use axion_protocol::crypto::constant_time_eq;
use axion_protocol::nbt::text;
use axion_protocol::packets::{self, LoginProperty, TabEntry};
use axion_protocol::registries::registries;
use axion_protocol::{offline_uuid, pseudo_uuid_v4};

use crate::auth::verify_session;
use crate::plugins::PluginManager;
use crate::state::{inbound_kind, ClientState, Connection, ReadOutcome, SharedState};
use crate::ServerConfig;

const TICK_DURATION: Duration = Duration::from_millis(50);
const OVERWORLD_SEA_LEVEL: i32 = 63;
const VANILLA_HASHED_SEED: i64 = -2_885_373_439_924_820_622;
const SURVIVAL_GAMEMODE: i8 = 0;
const PREVIOUS_GAMEMODE: u8 = 0;

/// An Axion server instance.
pub struct Server {
    shared: Arc<SharedState>,
    plugins: PluginManager,
}

impl Server {
    /// Creates a server with the supplied configuration.
    pub fn new(config: ServerConfig) -> Self {
        let shared = SharedState::new(config);
        let plugins = PluginManager::new(shared.clone());
        Self { shared, plugins }
    }

    /// Shared state, useful for embedding and tests.
    pub fn shared(&self) -> &Arc<SharedState> {
        &self.shared
    }

    /// Registers an in-process Rust plugin before the server starts.
    pub fn add_plugin(&mut self, plugin: Arc<dyn Plugin>) -> Result<(), String> {
        self.plugins.add_native(plugin)
    }

    /// Runs until shutdown is requested.
    pub fn run(&mut self) -> io::Result<()> {
        let address = self.shared.config().listen_addr();
        self.shared
            .log(2, &format!("starting Axion 26.3 on {address}"));
        self.shared
            .events()
            .emit_server(EVENT_SERVER_STARTING, self.shared.tick());

        let plugin_errors = self.plugins.load_dir(&self.shared.config().plugins_dir);
        for error in plugin_errors {
            self.shared.log(1, &error);
        }

        let listener = match TcpListener::bind(address) {
            Ok(listener) => listener,
            Err(error) => {
                self.shutdown();
                return Err(error);
            }
        };
        if let Err(error) = listener.set_nonblocking(true) {
            self.shutdown();
            return Err(error);
        }
        self.shared.log(2, &format!("listening on {address}"));

        spawn_stdin_watcher(self.shared.clone());
        self.shared
            .events()
            .emit_server(EVENT_SERVER_STARTED, self.shared.tick());

        let mut last_tick = Instant::now();
        while self.shared.running() {
            while let Ok((stream, addr)) = listener.accept() {
                let shared = self.shared.clone();
                let id = shared.next_connection_ids().0;
                match Connection::new(stream, addr, id) {
                    Ok(connection) => {
                        shared.log(2, &format!("connection from {addr} (client {id})"));
                        let connection = Arc::new(connection);
                        let name = format!("axion-client-{id}");
                        let client_shared = shared.clone();
                        let client_connection = connection.clone();
                        let _ = thread::Builder::new()
                            .name(name)
                            .spawn(move || handle_client(client_shared, client_connection));
                    }
                    Err(error) => shared.log(0, &format!("accept from {addr} failed: {error}")),
                }
            }

            let elapsed = last_tick.elapsed();
            if elapsed >= TICK_DURATION {
                last_tick = Instant::now();
                self.tick(elapsed.as_nanos() as u64);
            }
            thread::sleep(Duration::from_millis(5));
        }

        self.shutdown();
        Ok(())
    }

    /// Performs one server tick.
    fn tick(&mut self, delta_ns: u64) {
        let tick = self.shared.advance_tick();
        self.shared
            .events()
            .emit_tick(EVENT_TICK_START, tick, delta_ns);
        self.plugins.tick(tick);

        if tick % 20 == 0 {
            self.shared.broadcast(
                packets::play::UPDATE_TIME,
                packets::play_update_time(tick as i64),
            );
        }
        if tick % 100 == 0 {
            for connection in self.shared.players() {
                if connection.state() != ClientState::Play {
                    continue;
                }
                if tick.saturating_sub(connection.last_pong()) > 600 {
                    self.shared
                        .log(1, &format!("{} timed out", connection.addr));
                    disconnect(&connection, &self.shared, "Timed out");
                    continue;
                }
                let id = tick as i64;
                connection.request_keepalive(id);
                self.shared.send(
                    &connection,
                    packets::play::KEEP_ALIVE,
                    packets::keep_alive(id),
                );
            }
        }

        self.shared
            .events()
            .emit_tick(EVENT_TICK_END, tick, delta_ns);
    }

    /// Disconnects players, stops plugins and emits shutdown events.
    fn shutdown(&mut self) {
        let tick = self.shared.tick();
        self.shared
            .events()
            .emit_server(EVENT_SERVER_STOPPING, tick);
        for connection in self.shared.players() {
            disconnect(&connection, &self.shared, "Server stopping");
        }
        self.shared.events().emit_server(EVENT_SERVER_STOPPED, tick);
        self.plugins.shutdown();
        self.shared.log(2, "Axion stopped");
    }
}

fn spawn_stdin_watcher(shared: Arc<SharedState>) {
    let _ = thread::Builder::new()
        .name("axion-console".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(line) if line.trim().eq_ignore_ascii_case("stop") => {
                        shared.stop();
                        break;
                    }
                    Ok(line) if line.trim().eq_ignore_ascii_case("tps") => {
                        shared.log(2, &format!("tick {}", shared.tick()));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        shared.log(1, &format!("console read failed: {error}"));
                        break;
                    }
                }
            }
            // EOF (for example a redirected stdin) is not a shutdown request.
        });
}

fn handle_client(shared: Arc<SharedState>, connection: Arc<Connection>) {
    let mut joined = false;
    loop {
        if !shared.running() {
            break;
        }
        match connection.read_packet() {
            Ok(ReadOutcome::Packet(id, body)) => {
                let state = connection.state();
                let kind = inbound_kind(state, id);
                let player = connection.player_handle();
                let replacement = shared.events().emit_packet(
                    EVENT_PACKET_INBOUND,
                    connection.id,
                    player,
                    kind,
                    0,
                    state.as_u8(),
                    body.clone(),
                );
                let body = match replacement {
                    Some(body) => body,
                    // Plugins may cancel gameplay packets, but cancelling a
                    // handshake/login packet would strand the client.
                    None if state == ClientState::Play => continue,
                    None => body,
                };
                if let Err(reason) = handle_packet(&shared, &connection, id, &body) {
                    shared.log(1, &format!("{}: {reason}", connection.addr));
                    disconnect(&connection, &shared, &reason);
                    break;
                }
                if connection.state() == ClientState::Play {
                    joined = true;
                }
            }
            Ok(ReadOutcome::Timeout) => continue,
            Ok(ReadOutcome::Closed) => break,
            Err(error) => {
                shared.log(0, &format!("{}: packet error: {error}", connection.addr));
                disconnect(&connection, &shared, "Malformed packet");
                break;
            }
        }
    }
    if joined {
        if let Some(profile) = connection.profile() {
            shared.events().emit_player(
                EVENT_PLAYER_LEAVE,
                connection.id,
                &profile.username,
                profile.uuid,
            );
        }
    }
    shared.remove_player(connection.id);
    connection.close();
    shared.log(2, &format!("{} disconnected", connection.addr));
}

fn handle_packet(
    shared: &SharedState,
    connection: &Arc<Connection>,
    id: u32,
    body: &[u8],
) -> Result<(), String> {
    match connection.state() {
        ClientState::Handshake => {
            if id != 0x00 {
                return Err(format!("unexpected handshake packet 0x{id:02x}"));
            }
            let (version, host, port, next) =
                packets::parse_handshake(body).ok_or_else(|| "invalid handshake".to_owned())?;
            connection.set_protocol_version(version);
            let _ = (host, port);
            match next {
                1 => connection.set_state(ClientState::Status),
                2 => {
                    connection.set_state(ClientState::Login);
                    if version != packets::PROTOCOL_VERSION {
                        return Err(format!(
                            "unsupported protocol {version} (expected {})",
                            packets::PROTOCOL_VERSION
                        ));
                    }
                }
                other => return Err(format!("invalid handshake state {other}")),
            }
        }
        ClientState::Status => match id {
            packets::status::REQUEST => {
                send(
                    shared,
                    connection,
                    packets::status::SERVER_INFO,
                    packets::status_server_info(
                        &shared.config().motd,
                        shared.config().max_players,
                        shared.player_count(),
                    ),
                );
            }
            packets::status::PING => {
                let time = axion_protocol::Cursor::new(body)
                    .read_i64()
                    .map_err(|error| format!("invalid ping: {error}"))?;
                send(
                    shared,
                    connection,
                    packets::status::PONG,
                    packets::status_pong(time),
                );
            }
            other => return Err(format!("unexpected status packet 0x{other:02x}")),
        },
        ClientState::Login => match id {
            packets::login::START => {
                let (username, client_uuid) = packets::parse_login_start(body)
                    .ok_or_else(|| "invalid login start".to_owned())?;
                if !(1..=16).contains(&username.len())
                    || username.chars().any(|ch| ch.is_control() || ch == '§')
                {
                    return Err("invalid player name".to_owned());
                }
                let (_, entity_id) = shared.next_connection_ids();
                let uuid = if shared.config().online_mode {
                    client_uuid
                } else {
                    offline_uuid(&username)
                };
                connection.set_profile(crate::state::PlayerProfile {
                    username: username.clone(),
                    uuid,
                    entity_id,
                });
                if shared.encryption_enabled() {
                    begin_encryption(shared, connection)?;
                } else {
                    finish_login(shared, connection, &[])?;
                }
            }
            packets::login::ENCRYPTION_BEGIN => {
                finish_encryption(shared, connection, body)?;
            }
            packets::login::ACKNOWLEDGED => {
                connection.set_state(ClientState::Config);
                for registry in registries() {
                    send(
                        shared,
                        connection,
                        packets::config::REGISTRY_DATA,
                        packets::config_registry_data(registry),
                    );
                }
                let mut flags = axion_protocol::Writer::new();
                flags.write_varint(1).write_string("minecraft:vanilla");
                send(
                    shared,
                    connection,
                    packets::config::FEATURE_FLAGS,
                    flags.into_inner(),
                );
                send(
                    shared,
                    connection,
                    packets::config::KNOWN_PACKS,
                    packets::config_select_known_packs(),
                );
                send(shared, connection, packets::config::FINISH, Vec::new());
            }
            other => return Err(format!("unexpected login packet 0x{other:02x}")),
        },
        ClientState::Config => match id {
            packets::config::FINISH => {
                enter_play(shared, connection)?;
            }
            packets::config::KEEP_ALIVE => {
                let value = axion_protocol::Cursor::new(body)
                    .read_i64()
                    .map_err(|error| format!("invalid configuration keep-alive: {error}"))?;
                send(
                    shared,
                    connection,
                    packets::config::PING,
                    packets::config_ping(value as i32),
                );
            }
            other => return Err(format!("unexpected configuration packet 0x{other:02x}")),
        },
        ClientState::Play => handle_play(shared, connection, id, body)?,
    }
    Ok(())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let from_urandom = File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !from_urandom {
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0)
            ^ 0x9e37_79b9_7f4a_7c15;
        for chunk in bytes.chunks_mut(8) {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            let value = seed.wrapping_mul(0x2545_f491_4f6c_dd1d);
            chunk.copy_from_slice(&value.to_be_bytes()[..chunk.len()]);
        }
    }
    bytes
}

fn begin_encryption(shared: &SharedState, connection: &Arc<Connection>) -> Result<(), String> {
    let key = shared.rsa_key()?;
    let server_id: String = random_bytes::<4>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let token = random_bytes::<4>();
    connection.begin_login_verification(server_id.clone(), token);
    send_protocol(
        shared,
        connection,
        packets::login::ENCRYPTION_BEGIN,
        packets::login_encryption_begin(
            &server_id,
            &key.public_der,
            &token,
            shared.config().online_mode,
        ),
    );
    Ok(())
}

fn finish_encryption(
    shared: &SharedState,
    connection: &Arc<Connection>,
    body: &[u8],
) -> Result<(), String> {
    let (encrypted_secret, encrypted_token) = packets::parse_encryption_response(body)
        .ok_or_else(|| "invalid encryption response".to_owned())?;
    let (server_id, expected_token) = connection
        .take_login_verification()
        .ok_or_else(|| "unexpected encryption response".to_owned())?;
    let key = shared.rsa_key()?;
    // Both fields of the Encryption Response are RSA-encrypted with the
    // public key sent in Encryption Begin.
    let secret = key.decrypt(&encrypted_secret)?;
    let token = key.decrypt(&encrypted_token)?;
    if !constant_time_eq(&token, &expected_token) {
        return Err("invalid verify token".to_owned());
    }
    if secret.len() != 16 {
        return Err("invalid shared secret length".to_owned());
    }
    connection
        .enable_encryption(&secret)
        .map_err(|error| format!("could not enable encryption: {error}"))?;

    let mut profile = connection
        .profile()
        .ok_or_else(|| "login profile missing".to_owned())?;
    let mut verified_properties = Vec::new();
    if shared.config().online_mode {
        let verified = verify_session(&profile.username, &server_id, &secret, &key.public_der)
            .map_err(|error| format!("authentication failed: {error}"))?;
        profile.username = verified.username;
        profile.uuid = verified.uuid;
        verified_properties = verified.properties;
        connection.set_profile(profile);
    }
    let properties: Vec<LoginProperty<'_>> = verified_properties
        .iter()
        .map(|property| LoginProperty {
            name: &property.name,
            value: &property.value,
            signature: property.signature.as_deref(),
        })
        .collect();
    finish_login(shared, connection, &properties)
}

fn finish_login(
    shared: &SharedState,
    connection: &Arc<Connection>,
    properties: &[LoginProperty<'_>],
) -> Result<(), String> {
    let threshold = shared.config().compression_threshold;
    if threshold >= 0 {
        send_protocol(
            shared,
            connection,
            packets::login::COMPRESS,
            packets::login_compress(threshold),
        );
    }
    connection.enable_compression(threshold);
    let profile = connection
        .profile()
        .ok_or_else(|| "login profile missing".to_owned())?;
    let seed = u64::from_be_bytes(random_bytes::<8>());
    let session_id = pseudo_uuid_v4(seed);
    send_protocol(
        shared,
        connection,
        packets::login::SUCCESS,
        packets::login_success_with_properties(
            &profile.uuid,
            &profile.username,
            properties,
            &session_id,
        ),
    );
    Ok(())
}

fn send(shared: &SharedState, connection: &Connection, id: u32, body: Vec<u8>) {
    shared.send(connection, id, body);
}

/// Sends a packet that the client requires to complete a protocol transition.
fn send_protocol(shared: &SharedState, connection: &Connection, id: u32, body: Vec<u8>) {
    shared.send_protocol(connection, id, body);
}

fn enter_play(shared: &SharedState, connection: &Arc<Connection>) -> Result<(), String> {
    let Some(profile) = connection.profile() else {
        return Err("login profile missing".to_owned());
    };
    connection.set_state(ClientState::Play);
    shared.add_player(connection.clone());
    if shared.events().emit_player(
        EVENT_PLAYER_JOIN,
        connection.id,
        &profile.username,
        profile.uuid,
    ) {
        shared.remove_player(connection.id);
        connection.set_state(ClientState::Config);
        return Err("connection rejected by a plugin".to_owned());
    }

    let config = shared.config();
    send(
        shared,
        connection,
        packets::play::LOGIN,
        packets::play_login(
            profile.entity_id,
            false,
            config.max_players as i32,
            config.view_distance,
            config.simulation_distance,
            0,
            "minecraft:overworld",
            VANILLA_HASHED_SEED,
            SURVIVAL_GAMEMODE,
            PREVIOUS_GAMEMODE,
            false,
            OVERWORLD_SEA_LEVEL,
            shared.config().online_mode,
        ),
    );
    send(
        shared,
        connection,
        packets::play::SPAWN_POSITION,
        packets::play_spawn_position("minecraft:overworld", 0, 64, 0, 0.0, 0.0),
    );
    connection.set_position(0.5, 64.0, 0.5, 0.0, 0.0);
    send(
        shared,
        connection,
        packets::play::POSITION,
        packets::play_position(1, 0.5, 64.0, 0.5, 0.0, 0.0, 0),
    );
    send(
        shared,
        connection,
        packets::play::UPDATE_HEALTH,
        packets::play_update_health(20.0, 20, 5.0),
    );
    send(
        shared,
        connection,
        packets::play::SET_TICKING_STATE,
        packets::play_set_ticking_state(20.0),
    );
    send(
        shared,
        connection,
        packets::play::PLAYERLIST_HEADER,
        packets::play_playerlist_header("Axion 26.3", "Powered by Rust"),
    );
    send(
        shared,
        connection,
        packets::play::SYSTEM_CHAT,
        packets::play_system_chat("Welcome to Axion!", false),
    );

    let sections = 24;
    let chunk_data = packets::empty_chunk_data(sections, 0);
    let radius = config.spawn_chunk_radius.clamp(0, 8);
    send(
        shared,
        connection,
        packets::play::CHUNK_BATCH_START,
        packets::play_chunk_batch_start(),
    );
    let mut chunks = 0i32;
    for cx in -radius..=radius {
        for cz in -radius..=radius {
            send(
                shared,
                connection,
                packets::play::MAP_CHUNK,
                packets::play_map_chunk(cx, cz, &chunk_data),
            );
            send(
                shared,
                connection,
                packets::play::UPDATE_LIGHT,
                packets::play_update_light(cx, cz, sections),
            );
            chunks += 1;
        }
    }
    send(
        shared,
        connection,
        packets::play::CHUNK_BATCH_FINISHED,
        packets::play_chunk_batch_finished(chunks),
    );
    connection.set_view_position(0, 0);
    send(
        shared,
        connection,
        packets::play::UPDATE_VIEW_POSITION,
        packets::play_update_view_position(0, 0),
    );

    broadcast_player_info(shared);
    for other in shared.players() {
        if other.id == connection.id || other.state() != ClientState::Play {
            continue;
        }
        let other_profile = other.profile().expect("online players have profiles");
        let (x, y, z, yaw, pitch) = other.position();
        send(
            shared,
            connection,
            packets::play::SYNC_ENTITY_POSITION,
            packets::play_sync_entity_position(other_profile.entity_id, x, y, z, yaw, pitch, true),
        );
        let (x, y, z, yaw, pitch) = connection.position();
        send(
            shared,
            &other,
            packets::play::SYNC_ENTITY_POSITION,
            packets::play_sync_entity_position(profile.entity_id, x, y, z, yaw, pitch, true),
        );
    }
    shared.log(
        2,
        &format!(
            "{} joined as {} (entity {})",
            connection.addr, profile.username, profile.entity_id
        ),
    );
    Ok(())
}

fn broadcast_player_info(shared: &SharedState) {
    let players = shared.players();
    let owned: Vec<([u8; 16], String)> = players
        .iter()
        .filter_map(|connection| {
            let profile = connection.profile()?;
            Some((profile.uuid, profile.username))
        })
        .collect();
    if owned.is_empty() {
        return;
    }
    let entries: Vec<TabEntry<'_>> = owned
        .iter()
        .map(|(uuid, name)| TabEntry {
            uuid,
            name,
            gamemode: 0,
            latency: 0,
        })
        .collect();
    shared.broadcast(
        packets::play::PLAYER_INFO,
        packets::play_player_info_add(&entries),
    );
}

fn handle_play(
    shared: &SharedState,
    connection: &Connection,
    id: u32,
    body: &[u8],
) -> Result<(), String> {
    match id {
        packets::play::TELEPORT_CONFIRM => {
            let Some((_, x, y, z, y_rot, x_rot)) = packets::parse_teleport_confirm(body) else {
                return Err("invalid teleport confirmation".to_owned());
            };
            connection.set_position(x, y, z, y_rot, x_rot);
        }
        packets::play::CHAT_MESSAGE => {
            let message = packets::parse_chat_message(body)
                .ok_or_else(|| "invalid chat message".to_owned())?;
            let profile = connection
                .profile()
                .ok_or_else(|| "profile missing".to_owned())?;
            let Some(message) =
                shared
                    .events()
                    .emit_chat(connection.id, &profile.username, profile.uuid, &message)
            else {
                return Ok(());
            };
            if !message.is_empty() {
                shared.broadcast_message(&format!("<{}> {}", profile.username, message));
            }
        }
        packets::play::TICK_END | packets::play::PLAYER_LOADED => {}
        packets::play::KEEP_ALIVE_IN => {
            let value = axion_protocol::Cursor::new(body)
                .read_i64()
                .map_err(|error| format!("invalid keep-alive: {error}"))?;
            connection.acknowledge_keepalive(value, shared.tick());
        }
        packets::play::POSITION_IN | packets::play::POSITION_LOOK_IN => {
            let look = id == packets::play::POSITION_LOOK_IN;
            let (x, y, z, yaw, pitch) = packets::parse_position(body, look)
                .ok_or_else(|| "invalid position packet".to_owned())?;
            connection.set_position(x, y, z, yaw, pitch);
            let profile = connection
                .profile()
                .ok_or_else(|| "profile missing".to_owned())?;
            for other in shared.players() {
                if other.id == connection.id || other.state() != ClientState::Play {
                    continue;
                }
                send(
                    shared,
                    &other,
                    packets::play::SYNC_ENTITY_POSITION,
                    packets::play_sync_entity_position(
                        profile.entity_id,
                        x,
                        y,
                        z,
                        yaw,
                        pitch,
                        true,
                    ),
                );
            }
        }
        packets::play::PONG_IN => {}
        0x07 => {} // chat command (unsigned)
        0x10 => {} // configuration acknowledged
        other => {
            shared.log(2, &format!("ignoring play packet 0x{other:02x}"));
        }
    }
    Ok(())
}

fn disconnect(connection: &Connection, shared: &SharedState, reason: &str) {
    let state = connection.state();
    let (id, body) = match state {
        ClientState::Login => (
            packets::login::DISCONNECT,
            packets::login_disconnect(reason),
        ),
        ClientState::Config => (packets::config::DISCONNECT, text(reason).to_bytes()),
        ClientState::Play => (packets::play::DISCONNECT, packets::play_disconnect(reason)),
        ClientState::Status | ClientState::Handshake => return,
    };
    if state == ClientState::Login {
        shared.send_protocol(connection, id, body);
    } else {
        shared.send(connection, id, body);
    }
    connection.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn server_starts_with_no_plugins() {
        let mut config = ServerConfig::default();
        config.plugins_dir = std::path::PathBuf::from("/nonexistent/axion/plugins");
        let server = Server::new(config);
        assert_eq!(server.plugins.plugin_count(), 0);
        assert_eq!(server.shared().tick(), 0);
        assert!(server.shared().config().online_mode == false);
    }

    #[test]
    fn teleport_and_position_ids_are_distinct() {
        assert_ne!(packets::play::TELEPORT_CONFIRM, packets::play::POSITION_IN);
    }

    struct ServerThread(Server);

    // Test-only: the server stays on a single thread; the wrapper simply lets
    // it be moved into a spawned thread for the integration handshake below.
    unsafe impl Send for ServerThread {}

    impl ServerThread {
        fn run(&mut self) {
            self.0.run().unwrap();
        }
    }

    struct TestClient {
        stream: std::net::TcpStream,
        cipher: Option<axion_protocol::crypto::CipherStream>,
        threshold: i32,
    }

    impl TestClient {
        fn connect(port: u16) -> Self {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(stream) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return Self {
                        stream,
                        cipher: None,
                        threshold: -1,
                    };
                }
                assert!(Instant::now() < deadline, "server did not start listening");
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn read_byte(&mut self) -> u8 {
            let mut byte = [0u8];
            self.stream.read_exact(&mut byte).unwrap();
            if let Some(cipher) = self.cipher.as_mut() {
                cipher.decrypt(&mut byte).unwrap();
            }
            byte[0]
        }

        fn read_varint(&mut self) -> i32 {
            let mut value = 0u32;
            for index in 0..5 {
                let byte = self.read_byte();
                value |= u32::from(byte & 0x7f) << (7 * index);
                if byte & 0x80 == 0 {
                    return value as i32;
                }
            }
            panic!("malformed frame length");
        }

        fn read_frame(&mut self) -> (u32, Vec<u8>) {
            let len = self.read_varint();
            assert!(len > 0);
            let mut data = vec![0u8; len as usize];
            self.stream.read_exact(&mut data).unwrap();
            if let Some(cipher) = self.cipher.as_mut() {
                cipher.decrypt(&mut data).unwrap();
            }
            let payload = if self.threshold >= 0 {
                axion_protocol::compression::decode_compressed(&data, axion_protocol::MAX_FRAME_LEN)
                    .unwrap()
            } else {
                data
            };
            let mut cursor = axion_protocol::Cursor::new(&payload);
            let id = cursor.read_varint().unwrap() as u32;
            (id, cursor.read_rest().to_vec())
        }

        fn send(&mut self, id: u32, body: Vec<u8>) {
            let mut frame =
                axion_protocol::compression::frame_packet_compressed(id, &body, self.threshold);
            if let Some(cipher) = self.cipher.as_mut() {
                cipher.encrypt(&mut frame).unwrap();
            }
            self.stream.write_all(&frame).unwrap();
        }
    }

    #[test]
    fn encrypted_and_compressed_login_reaches_play() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let plugins_dir = std::env::temp_dir().join(format!("axion-audit-login-{port}"));
        std::fs::create_dir_all(&plugins_dir).unwrap();
        let config = ServerConfig {
            bind: "127.0.0.1".parse().unwrap(),
            port,
            plugins_dir: plugins_dir.clone(),
            encryption: true,
            compression_threshold: 256,
            spawn_chunk_radius: 0,
            ..ServerConfig::default()
        };
        let server = Server::new(config);
        let key = server.shared().rsa_key().unwrap();
        let shared = server.shared().clone();
        let mut server_thread = ServerThread(server);
        let handle = thread::spawn(move || server_thread.run());

        let mut client = TestClient::connect(port);
        let mut handshake = axion_protocol::Writer::new();
        handshake
            .write_varint(packets::PROTOCOL_VERSION)
            .write_string("127.0.0.1")
            .write_u16(port)
            .write_varint(2);
        client.send(0x00, handshake.into_inner());

        let mut login_start = axion_protocol::Writer::new();
        login_start
            .write_string("AuditClient")
            .write_bytes(&[0u8; 16]);
        client.send(0x00, login_start.into_inner());

        let (id, body) = client.read_frame();
        assert_eq!(id, 0x01, "expected Encryption Begin");
        let mut cursor = axion_protocol::Cursor::new(&body);
        cursor.read_string().unwrap();
        assert_eq!(cursor.read_byte_array().unwrap(), key.public_der);
        let token = cursor.read_byte_array().unwrap();
        assert!(!cursor.read_bool().unwrap());

        let secret = [0x5au8; 16];
        let mut response = axion_protocol::Writer::new();
        response
            .write_byte_array(&key.encrypt_public(&secret).unwrap())
            .write_byte_array(&key.encrypt_public(&token).unwrap());
        client.send(0x01, response.into_inner());
        client.cipher = Some(axion_protocol::crypto::CipherStream::new(&secret).unwrap());

        let (id, body) = client.read_frame();
        assert_eq!(id, 0x03, "expected Set Compression");
        let threshold = axion_protocol::Cursor::new(&body).read_varint().unwrap();
        assert_eq!(threshold, 256);
        client.threshold = threshold;

        let (id, body) = client.read_frame();
        assert_eq!(id, 0x02, "expected Login Success");
        let mut success = axion_protocol::Cursor::new(&body);
        assert_eq!(success.read_uuid().unwrap(), offline_uuid("AuditClient"));
        assert_eq!(success.read_string().unwrap(), "AuditClient");
        assert_eq!(success.read_varint().unwrap(), 0);

        client.send(0x03, Vec::new());
        let mut registry_count = 0;
        loop {
            let (id, _) = client.read_frame();
            if id == packets::config::REGISTRY_DATA {
                registry_count += 1;
            }
            if id == packets::config::FINISH {
                break;
            }
        }
        assert_eq!(registry_count, registries().len());

        client.send(packets::config::FINISH, Vec::new());
        let (id, _) = client.read_frame();
        assert_eq!(
            id,
            packets::play::LOGIN,
            "expected Join Game after config finish"
        );

        shared.stop();
        handle.join().unwrap();
        std::fs::remove_dir_all(&plugins_dir).unwrap();
    }
}
