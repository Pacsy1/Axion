//! Shared server state and per-connection wire I/O.

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axion_api::{
    EventRegistry, PluginServices, EVENT_PACKET_OUTBOUND, PK_CHAT, PK_FINISH_CONFIG, PK_KEEP_ALIVE,
    PK_LOGIN_ACK, PK_LOGIN_START, PK_MOVEMENT, PK_PING, PK_PLAYER_LOADED, PK_STATUS_REQUEST,
    PK_UNKNOWN,
};
use axion_protocol::crypto::{CipherStream, RsaKeyPair};
use axion_protocol::{
    frame_packet_compressed, packets, Cursor, DecodeError, FrameDecoder, MAX_FRAME_LEN,
};

use crate::ServerConfig;

/// Protocol state of one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ClientState {
    /// Handshake has not been processed yet.
    Handshake = 0,
    /// Server-list status and ping.
    Status = 1,
    /// Login and session setup.
    Login = 2,
    /// Configuration (registries, feature flags, known packs).
    Config = 3,
    /// In-world play.
    Play = 4,
}

impl ClientState {
    /// Stable numeric phase reported to plugins.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Identity assigned after login.
#[derive(Clone, Debug)]
pub struct PlayerProfile {
    /// User name.
    pub username: String,
    /// 16-byte big-endian UUID.
    pub uuid: [u8; 16],
    /// Entity id used in play packets.
    pub entity_id: i32,
}

/// Result of polling a client socket.
pub enum ReadOutcome {
    /// A complete packet was decoded.
    Packet(u32, Vec<u8>),
    /// The socket would block; call again later.
    Timeout,
    /// The peer closed the connection.
    Closed,
}

/// One TCP client connection.
pub struct Connection {
    /// Stable connection handle used by the plugin API.
    pub id: u64,
    /// Remote address.
    pub addr: SocketAddr,
    stream: Mutex<std::net::TcpStream>,
    decoder: Mutex<FrameDecoder>,
    state: RwLock<ClientState>,
    profile: RwLock<Option<PlayerProfile>>,
    last_pong: AtomicU64,
    pending_keepalive: AtomicI64,
    protocol_version: AtomicI32,
    /// Single lock so the server id and verify token cannot be observed or
    /// consumed independently by concurrent tasks.
    pending_login: RwLock<Option<(String, [u8; 4])>>,
    compression_threshold: AtomicI32,
    cipher: Mutex<Option<CipherStream>>,
    closed: AtomicBool,
    view_position: RwLock<(i32, i32)>,
    position: RwLock<(f64, f64, f64, f32, f32)>,
}

impl Connection {
    /// Wraps an accepted socket.
    pub fn new(stream: std::net::TcpStream, addr: SocketAddr, id: u64) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(50)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Self {
            id,
            addr,
            stream: Mutex::new(stream),
            decoder: Mutex::new(FrameDecoder::new(MAX_FRAME_LEN)),
            state: RwLock::new(ClientState::Handshake),
            profile: RwLock::new(None),
            last_pong: AtomicU64::new(0),
            pending_keepalive: AtomicI64::new(0),
            protocol_version: AtomicI32::new(0),
            pending_login: RwLock::new(None),
            compression_threshold: AtomicI32::new(-1),
            cipher: Mutex::new(None),
            closed: AtomicBool::new(false),
            view_position: RwLock::new((i32::MAX, i32::MAX)),
            position: RwLock::new((0.5, 64.0, 0.5, 0.0, 0.0)),
        })
    }

    /// Current protocol state.
    pub fn state(&self) -> ClientState {
        *self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes the protocol state.
    pub fn set_state(&self, state: ClientState) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = state;
    }

    /// Player handle for events: zero until the client reaches the play state.
    pub fn player_handle(&self) -> u64 {
        if self.state() == ClientState::Play {
            self.id
        } else {
            0
        }
    }

    /// Profile assigned after login, if any.
    pub fn profile(&self) -> Option<PlayerProfile> {
        self.profile
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Assigns the login profile.
    pub fn set_profile(&self, profile: PlayerProfile) {
        *self.profile.write().unwrap_or_else(|e| e.into_inner()) = Some(profile);
    }

    /// Records the server id and verify token for a pending encryption handshake.
    pub fn begin_login_verification(&self, server_id: String, token: [u8; 4]) {
        *self
            .pending_login
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((server_id, token));
    }

    /// Takes and clears the pending encryption verification challenge.
    pub fn take_login_verification(&self) -> Option<(String, [u8; 4])> {
        self.pending_login
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Protocol version sent in the handshake.
    pub fn protocol_version(&self) -> i32 {
        self.protocol_version.load(Ordering::Relaxed)
    }

    /// Records the handshake protocol version.
    pub fn set_protocol_version(&self, version: i32) {
        self.protocol_version.store(version, Ordering::Relaxed);
    }

    /// Enables AES-128-CFB8 for all subsequent traffic on this connection.
    pub fn enable_encryption(&self, secret: &[u8]) -> Result<(), String> {
        let cipher = CipherStream::new(secret)?;
        *self.cipher.lock().unwrap_or_else(|e| e.into_inner()) = Some(cipher);
        Ok(())
    }

    /// Enables packet compression from this point onwards.
    pub fn enable_compression(&self, threshold: i32) {
        self.compression_threshold
            .store(threshold, Ordering::Relaxed);
        self.decoder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_compression_threshold(threshold);
    }

    /// Latest known player position and rotation.
    pub fn position(&self) -> (f64, f64, f64, f32, f32) {
        *self.position.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a player position update.
    pub fn set_position(&self, x: f64, y: f64, z: f64, yaw: f32, pitch: f32) {
        *self.position.write().unwrap_or_else(|e| e.into_inner()) = (x, y, z, yaw, pitch);
    }

    /// Last chunk centre sent to this client.
    pub fn view_position(&self) -> (i32, i32) {
        *self.view_position.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Records the last chunk centre sent to this client.
    pub fn set_view_position(&self, x: i32, z: i32) {
        *self
            .view_position
            .write()
            .unwrap_or_else(|e| e.into_inner()) = (x, z);
    }

    /// Tick of the last keep-alive response.
    pub fn last_pong(&self) -> u64 {
        self.last_pong.load(Ordering::Relaxed)
    }

    /// Records a keep-alive response.
    pub fn acknowledge_keepalive(&self, id: i64, tick: u64) -> bool {
        let pending = self.pending_keepalive.swap(0, Ordering::SeqCst);
        if pending == id {
            self.last_pong.store(tick, Ordering::Relaxed);
            true
        } else {
            self.pending_keepalive.store(pending, Ordering::SeqCst);
            false
        }
    }

    /// Sends a keep-alive and records its id.
    pub fn request_keepalive(&self, id: i64) {
        self.pending_keepalive.store(id, Ordering::SeqCst);
    }

    /// Whether this connection has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Marks the connection as closed.
    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    /// Reads socket data until one framed packet is available.
    pub fn read_packet(&self) -> io::Result<ReadOutcome> {
        if self.is_closed() {
            return Ok(ReadOutcome::Closed);
        }
        let mut buffer = [0u8; 8192];
        loop {
            let frame = self
                .decoder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next_frame();
            match frame {
                Ok(Some((id, body))) => return Ok(ReadOutcome::Packet(id, body)),
                Ok(None) => {}
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
            }
            // Read at most one frame's worth of bytes. Otherwise a single
            // `read` could swallow bytes sent after Set Compression or
            // Encryption Response and decrypt/decode them with the old
            // settings, permanently desynchronising the connection.
            let wanted = self
                .decoder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .needed_bytes()
                .clamp(1, buffer.len());
            let read = {
                let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                stream.read(&mut buffer[..wanted])
            };
            match read {
                Ok(0) => {
                    self.mark_closed();
                    return Ok(ReadOutcome::Closed);
                }
                Ok(count) => {
                    let bytes = &mut buffer[..count];
                    let mut cipher = self.cipher.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cipher) = cipher.as_mut() {
                        if let Err(error) = cipher.decrypt(bytes) {
                            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
                        }
                    }
                    drop(cipher);
                    self.decoder
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(bytes);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(ReadOutcome::Timeout);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Sends one packet body, after giving plugins a chance to modify or cancel it.
    pub fn send(&self, shared: &SharedState, id: u32, body: Vec<u8>) -> io::Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        let mut body = body;
        if let Some(_guard) = OutboundEventGuard::enter() {
            let replacement = shared.events().emit_packet(
                EVENT_PACKET_OUTBOUND,
                self.id,
                self.player_handle(),
                outbound_kind(self.state(), id),
                1,
                self.state().as_u8(),
                body.clone(),
            );
            match replacement {
                Some(replaced) => body = replaced,
                None => return Ok(()),
            }
        }
        self.write_frame(id, &body)
    }

    /// Sends a handshake-critical packet bypassing plugin events.
    ///
    /// Cancelling Encryption Begin, Set Compression or Login Success would
    /// leave the client waiting forever on a protocol transition, so those
    /// packets are written directly.
    pub fn send_protocol(&self, id: u32, body: Vec<u8>) -> io::Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        self.write_frame(id, &body)
    }

    fn write_frame(&self, id: u32, body: &[u8]) -> io::Result<()> {
        let threshold = self.compression_threshold.load(Ordering::Relaxed);
        let mut frame = frame_packet_compressed(id, body, threshold);
        {
            let mut cipher = self.cipher.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cipher) = cipher.as_mut() {
                cipher
                    .encrypt(&mut frame)
                    .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;
            }
        }
        let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        stream.write_all(&frame)?;
        stream.flush()
    }

    /// Closes the underlying socket.
    pub fn close(&self) {
        self.mark_closed();
        let stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("id", &self.id)
            .field("addr", &self.addr)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

thread_local! {
    static OUTBOUND_EVENT_DEPTH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

struct OutboundEventGuard;

impl OutboundEventGuard {
    fn enter() -> Option<Self> {
        OUTBOUND_EVENT_DEPTH.with(|depth| {
            if depth.get() >= 2 {
                None
            } else {
                depth.set(depth.get() + 1);
                Some(Self)
            }
        })
    }
}

impl Drop for OutboundEventGuard {
    fn drop(&mut self) {
        OUTBOUND_EVENT_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

fn outbound_kind(state: ClientState, id: u32) -> u32 {
    // Packet ids overlap between states, so classification must be state-aware.
    match (state, id) {
        (ClientState::Status, packets::status::SERVER_INFO) => PK_STATUS_REQUEST,
        (ClientState::Status, packets::status::PONG) => PK_PING,
        (
            ClientState::Login,
            packets::login::SUCCESS
            | packets::login::DISCONNECT
            | packets::login::ENCRYPTION_BEGIN
            | packets::login::COMPRESS,
        ) => PK_LOGIN_START,
        (ClientState::Config, packets::config::FINISH | packets::config::DISCONNECT) => {
            PK_FINISH_CONFIG
        }
        (ClientState::Config, packets::config::KEEP_ALIVE | packets::config::PING) => PK_KEEP_ALIVE,
        (ClientState::Play, packets::play::KEEP_ALIVE) => PK_KEEP_ALIVE,
        (ClientState::Play, packets::play::PLAYER_CHAT | packets::play::SYSTEM_CHAT) => PK_CHAT,
        (ClientState::Play, packets::play::POSITION | packets::play::SYNC_ENTITY_POSITION) => {
            PK_MOVEMENT
        }
        _ => PK_UNKNOWN,
    }
}

/// Map an inbound packet id to a plugin packet kind.
pub fn inbound_kind(state: ClientState, id: u32) -> u32 {
    match (state, id) {
        (ClientState::Handshake, _) => axion_api::PK_HANDSHAKE,
        (ClientState::Status, packets::status::REQUEST) => PK_STATUS_REQUEST,
        (ClientState::Status, packets::status::PING) => PK_PING,
        (ClientState::Login, packets::login::START | packets::login::ENCRYPTION_BEGIN) => {
            PK_LOGIN_START
        }
        (ClientState::Login, packets::login::ACKNOWLEDGED) => PK_LOGIN_ACK,
        (ClientState::Config, packets::config::FINISH) => PK_FINISH_CONFIG,
        (ClientState::Config, packets::config::KEEP_ALIVE) => PK_KEEP_ALIVE,
        (ClientState::Config, packets::config::PING) => axion_api::PK_PING,
        (ClientState::Play, packets::play::CHAT_MESSAGE) => PK_CHAT,
        (ClientState::Play, packets::play::KEEP_ALIVE_IN) => PK_KEEP_ALIVE,
        (ClientState::Play, packets::play::POSITION_IN | packets::play::POSITION_LOOK_IN) => {
            PK_MOVEMENT
        }
        (ClientState::Play, packets::play::PLAYER_LOADED) => PK_PLAYER_LOADED,
        _ => PK_UNKNOWN,
    }
}

/// State shared by the accept loop, client threads and plugins.
pub struct SharedState {
    config: ServerConfig,
    events: Arc<EventRegistry>,
    running: AtomicBool,
    tick: AtomicU64,
    started: Instant,
    next_id: AtomicU64,
    players: RwLock<Vec<Arc<Connection>>>,
    encryption_key: OnceLock<Result<Arc<RsaKeyPair>, String>>,
}

impl SharedState {
    /// Builds a fresh shared state.
    pub fn new(config: ServerConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            events: Arc::new(EventRegistry::new()),
            running: AtomicBool::new(true),
            tick: AtomicU64::new(0),
            started: Instant::now(),
            next_id: AtomicU64::new(0),
            players: RwLock::new(Vec::new()),
            encryption_key: OnceLock::new(),
        })
    }

    /// Whether this server performs an encrypted login handshake.
    pub fn encryption_enabled(&self) -> bool {
        self.config.online_mode || self.config.encryption
    }

    /// Shared RSA key used by encryption handshakes, generated on first use.
    pub fn rsa_key(&self) -> Result<Arc<RsaKeyPair>, String> {
        self.encryption_key
            .get_or_init(|| RsaKeyPair::generate().map(Arc::new))
            .clone()
    }

    /// Runtime configuration.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Shared event registry.
    pub fn events(&self) -> &Arc<EventRegistry> {
        &self.events
    }

    /// Whether the server should keep accepting and ticking.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Requests server shutdown.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }

    /// Current tick.
    pub fn tick(&self) -> u64 {
        self.tick.load(Ordering::Relaxed)
    }

    /// Advances the tick counter.
    pub fn advance_tick(&self) -> u64 {
        self.tick.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Uptime in milliseconds.
    pub fn uptime_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Allocates a connection id and player entity id.
    pub fn next_connection_ids(&self) -> (u64, i32) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        (id, id as i32)
    }

    /// Registers a connection as an online player.
    pub fn add_player(&self, connection: Arc<Connection>) {
        let mut players = self.players.write().unwrap_or_else(|e| e.into_inner());
        if !players.iter().any(|player| player.id == connection.id) {
            players.push(connection);
        }
    }

    /// Removes a player by connection id.
    pub fn remove_player(&self, id: u64) {
        let mut players = self.players.write().unwrap_or_else(|e| e.into_inner());
        players.retain(|player| player.id != id);
    }

    /// Snapshot of online player connections.
    pub fn players(&self) -> Vec<Arc<Connection>> {
        self.players
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Number of online players.
    pub fn player_count(&self) -> usize {
        self.players.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Log through the shared sink (prefixed with a wall-clock timestamp).
    pub fn log(&self, level: u32, message: &str) {
        let label = match level {
            0 => "ERROR",
            1 => "WARN",
            2 => "INFO",
            _ => "PLUGIN",
        };
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        println!("[{seconds}] [{label}] {message}");
    }

    /// Sends a packet to one connection.
    pub fn send(&self, connection: &Connection, id: u32, body: Vec<u8>) -> bool {
        match connection.send(self, id, body) {
            Ok(()) => true,
            Err(error) => {
                self.log(0, &format!("write to {} failed: {error}", connection.addr));
                connection.close();
                false
            }
        }
    }

    /// Sends a handshake-critical packet without plugin interception.
    pub fn send_protocol(&self, connection: &Connection, id: u32, body: Vec<u8>) -> bool {
        match connection.send_protocol(id, body) {
            Ok(()) => true,
            Err(error) => {
                self.log(0, &format!("write to {} failed: {error}", connection.addr));
                connection.close();
                false
            }
        }
    }

    /// Sends a packet to every online player.
    pub fn broadcast(&self, id: u32, body: Vec<u8>) {
        for connection in self.players() {
            if connection.state() == ClientState::Play {
                self.send(&connection, id, body.clone());
            }
        }
    }

    /// Resolves an online player's name.
    pub fn player_name(&self, player: u64) -> Option<String> {
        self.players()
            .iter()
            .find(|connection| connection.id == player)
            .and_then(|connection| connection.profile())
            .map(|profile| profile.username)
    }

    /// Sends a system chat message to one player.
    pub fn send_message(&self, player: u64, message: &str) -> bool {
        let Some(connection) = self.players().into_iter().find(|c| c.id == player) else {
            return false;
        };
        if connection.state() != ClientState::Play {
            return false;
        }
        self.send(
            &connection,
            packets::play::SYSTEM_CHAT,
            packets::play_system_chat(message, false),
        )
    }

    /// Broadcasts a system chat message to all players.
    pub fn broadcast_message(&self, message: &str) {
        self.broadcast(
            packets::play::SYSTEM_CHAT,
            packets::play_system_chat(message, false),
        );
    }

    /// Kicks an online player with a reason.
    pub fn disconnect_player(&self, player: u64, reason: &str) -> bool {
        let Some(connection) = self.players().into_iter().find(|c| c.id == player) else {
            return false;
        };
        self.send(
            &connection,
            packets::play::DISCONNECT,
            packets::play_disconnect(reason),
        );
        connection.close();
        true
    }
}

impl PluginServices for SharedState {
    fn log(&self, level: u32, msg: &str) {
        SharedState::log(self, level, msg);
    }

    fn tick(&self) -> u64 {
        SharedState::tick(self)
    }

    fn player_name(&self, player: u64) -> Option<String> {
        SharedState::player_name(self, player)
    }

    fn send_message(&self, player: u64, msg: &str) -> bool {
        SharedState::send_message(self, player, msg)
    }

    fn disconnect(&self, player: u64, reason: &str) -> bool {
        SharedState::disconnect_player(self, player, reason)
    }
}

/// Length-prefixed body helper used when parsing inbound packet bodies.
pub fn body_cursor(body: &[u8]) -> Cursor<'_> {
    Cursor::new(body)
}

/// Converts a decode error into a human-readable kick reason.
pub fn decode_reason(error: DecodeError) -> String {
    format!("Invalid packet: {error}")
}
