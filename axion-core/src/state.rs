//! Shared server state and per-connection wire I/O.

use std::collections::VecDeque;
use std::fmt;
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use axion_api::{
    EventRegistry, PluginServices, EVENT_PACKET_OUTBOUND, EVENT_SERVER_STARTED,
    EVENT_SERVER_STARTING, EVENT_SERVER_STOPPED, EVENT_SERVER_STOPPING, PK_CHAT, PK_FINISH_CONFIG,
    PK_KEEP_ALIVE, PK_LOGIN_ACK, PK_LOGIN_START, PK_MOVEMENT, PK_PING, PK_PLAYER_LOADED,
    PK_STATUS_REQUEST, PK_UNKNOWN,
};
use axion_protocol::crypto::{CipherStream, RsaKeyPair};
use axion_protocol::{
    frame_packet_compressed, packets, Cursor, DecodeError, FrameDecoder, MAX_FRAME_LEN,
};

use crate::auth::parse_player_uuid;
use crate::config::{plan_reload, ReloadReport, ReloadableConfig};
use crate::console::{CommandDispatcher, CommandOutcome, CommandSource};
use crate::observability::{
    HealthMonitor, LogDestination, LogLevel, LogSink, LogWriter, RotatingFileWriter, StderrWriter,
    StdoutWriter,
};
use crate::permissions::{AuditEntry, AuditLog, PermissionDecision, PermissionState};
use crate::persistence::{recover_corrupt_files, BackupStore};
use crate::player::{EntityKind, EntityRegistry};
use crate::security::{ConnectionLimiter, IdentityGate, LoginThrottle, ThrottleDecision};
use crate::timing::TimingSummary;
use crate::world::{EmptyWorldGenerator, WorldGenerator};
use crate::ServerConfig;

/// Maximum number of characters kept from one chat or system message.
pub const MAX_CHAT_MESSAGE_LEN: usize = 256;

/// Maximum number of body bytes rendered as hex by wire debug logging.
const DEBUG_BODY_HEX_LIMIT: usize = 128;

/// Removes control characters and legacy colour codes from chat text.
///
/// Messages are trimmed before filtering and truncated to
/// [`MAX_CHAT_MESSAGE_LEN`] characters so plugin replacements cannot smuggle
/// oversized or terminal-unsafe text into broadcast packets.
pub fn sanitize_chat_text(input: &str) -> String {
    let mut chars = input.trim().chars().peekable();
    let mut output = String::new();
    while let Some(ch) = chars.next() {
        if ch == '§' {
            if chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric())
            {
                chars.next();
            }
            continue;
        }
        if ch.is_control() || output.chars().count() >= MAX_CHAT_MESSAGE_LEN {
            continue;
        }
        output.push(ch);
    }
    output
}

/// Client particle preference from `packet_common_settings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticleStatus {
    /// Render all particles.
    All,
    /// Render fewer particles.
    Decreased,
    /// Render minimal particles.
    Minimal,
}

impl ParticleStatus {
    /// Decodes the protocol 777 particle-status id.
    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            0 => Some(Self::All),
            1 => Some(Self::Decreased),
            2 => Some(Self::Minimal),
            _ => None,
        }
    }

    /// Returns the protocol 777 particle-status id.
    pub fn id(self) -> i32 {
        match self {
            Self::All => 0,
            Self::Decreased => 1,
            Self::Minimal => 2,
        }
    }
}

/// Parsed `packet_common_settings` shared by configuration and play states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientSettings {
    /// Client locale, such as `en_us`.
    pub locale: String,
    /// Requested view distance clamped to `1..=32`.
    pub view_distance: i32,
    /// Chat flags from the client.
    pub chat_flags: i32,
    /// Whether the client accepts chat colours.
    pub chat_colors: bool,
    /// Bitmask of displayed skin parts.
    pub skin_parts: u8,
    /// Main hand: `0` for left, `1` for right.
    pub main_hand: i32,
    /// Whether text filtering is enabled.
    pub text_filtering: bool,
    /// Whether the client allows server listing.
    pub server_listing: bool,
    /// Requested particle density.
    pub particle_status: ParticleStatus,
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            locale: "en_us".to_owned(),
            view_distance: 10,
            chat_flags: 0,
            chat_colors: true,
            skin_parts: 0x7f,
            main_hand: 1,
            text_filtering: false,
            server_listing: true,
            particle_status: ParticleStatus::All,
        }
    }
}

impl ClientSettings {
    /// Decodes one protocol 777 `packet_common_settings` body.
    pub fn decode(body: &[u8]) -> Result<Self, String> {
        let mut cursor = axion_protocol::Cursor::new(body);
        let settings = Self {
            locale: cursor
                .read_string()
                .map_err(|error| format!("invalid locale: {error}"))?,
            view_distance: i32::from(
                cursor
                    .read_i8()
                    .map_err(|error| format!("invalid view distance: {error}"))?,
            ),
            chat_flags: cursor
                .read_varint()
                .map_err(|error| format!("invalid chat flags: {error}"))?,
            chat_colors: cursor
                .read_bool()
                .map_err(|error| format!("invalid chat colour flag: {error}"))?,
            skin_parts: cursor
                .read_u8()
                .map_err(|error| format!("invalid skin parts: {error}"))?,
            main_hand: cursor
                .read_varint()
                .map_err(|error| format!("invalid main hand: {error}"))?,
            text_filtering: cursor
                .read_bool()
                .map_err(|error| format!("invalid text-filtering flag: {error}"))?,
            server_listing: cursor
                .read_bool()
                .map_err(|error| format!("invalid server-listing flag: {error}"))?,
            particle_status: ParticleStatus::from_id(
                cursor
                    .read_varint()
                    .map_err(|error| format!("invalid particle status: {error}"))?,
            )
            .ok_or_else(|| "unknown particle status".to_owned())?,
        };
        if settings.locale.is_empty()
            || settings.locale.chars().any(|ch| ch.is_control())
            || settings.locale.len() > 16
        {
            return Err("invalid locale".to_owned());
        }
        if !(1..=32).contains(&settings.view_distance) {
            return Err("view distance is outside 1..=32".to_owned());
        }
        if !(0..=2).contains(&settings.chat_flags) || !(0..=1).contains(&settings.main_hand) {
            return Err("invalid settings enum".to_owned());
        }
        Ok(settings)
    }
}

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

/// Observable server lifecycle phase.
///
/// The normal path is [`LifecycleState::Loading`] → [`LifecycleState::Starting`]
/// → [`LifecycleState::Running`] → [`LifecycleState::Stopping`] →
/// [`LifecycleState::Stopped`]. Cancelling before the listener is up moves
/// directly from `Loading`/`Starting` to `Stopping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecycleState {
    /// Configuration and data directories are being prepared.
    Loading = 0,
    /// Plugins and the listener are being started.
    Starting = 1,
    /// Accepting connections and ticking.
    Running = 2,
    /// Disconnecting clients and disabling plugins.
    Stopping = 3,
    /// Shutdown is complete.
    Stopped = 4,
}

impl LifecycleState {
    /// Stable numeric phase, useful for diagnostics.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a numeric phase, rejecting unknown values.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Loading),
            1 => Some(Self::Starting),
            2 => Some(Self::Running),
            3 => Some(Self::Stopping),
            4 => Some(Self::Stopped),
            _ => None,
        }
    }

    /// Short label used in log and error messages.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
        }
    }

    /// Whether `next` is a legal successor of this phase.
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Loading, Self::Starting)
                | (Self::Loading, Self::Stopping)
                | (Self::Starting, Self::Running)
                | (Self::Starting, Self::Stopping)
                | (Self::Running, Self::Stopping)
                | (Self::Stopping, Self::Stopped)
        )
    }
}

/// A rejected lifecycle transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LifecycleError {
    /// Phase the server was in.
    pub from: LifecycleState,
    /// Phase that was requested.
    pub to: LifecycleState,
}

impl fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid lifecycle transition {} -> {}",
            self.from.label(),
            self.to.label()
        )
    }
}

impl std::error::Error for LifecycleError {}

/// Atomic lifecycle state machine.
///
/// Transitions use a compare-and-swap so concurrent stop requests cannot both
/// win; the loser receives a [`LifecycleError`] instead of emitting a second
/// shutdown event.
#[derive(Debug)]
pub struct Lifecycle {
    state: AtomicU8,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl Lifecycle {
    /// Creates a lifecycle in [`LifecycleState::Loading`].
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(LifecycleState::Loading as u8),
        }
    }

    /// Current lifecycle phase.
    pub fn state(&self) -> LifecycleState {
        LifecycleState::from_u8(self.state.load(Ordering::SeqCst))
            .unwrap_or(LifecycleState::Stopped)
    }

    /// Attempts a transition from the current phase.
    ///
    /// Returns the previous phase on success. Rejected transitions leave the
    /// phase unchanged.
    pub fn transition(&self, to: LifecycleState) -> Result<LifecycleState, LifecycleError> {
        self.compare_and_transition(self.state(), to)
    }

    /// Attempts a transition only if the current phase is `from`.
    pub fn compare_and_transition(
        &self,
        from: LifecycleState,
        to: LifecycleState,
    ) -> Result<LifecycleState, LifecycleError> {
        if !from.can_transition_to(to) {
            return Err(LifecycleError { from, to });
        }
        self.state
            .compare_exchange(from as u8, to as u8, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| from)
            .map_err(|actual| LifecycleError {
                from: LifecycleState::from_u8(actual).unwrap_or(LifecycleState::Stopped),
                to,
            })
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

/// Maximum bytes queued for one client before it is disconnected.
pub const MAX_OUTBOUND_QUEUE_BYTES: usize = MAX_FRAME_LEN;

/// One serialized, already compressed/encrypted outbound frame.
#[derive(Debug)]
struct OutboundFrame {
    bytes: std::sync::Arc<Vec<u8>>,
    offset: usize,
}

/// Bounded FIFO of outbound frames for one connection.
///
/// Producers append complete frames and never touch the socket, so a slow
/// reader cannot block the tick loop or another client. The owning client
/// task drains the queue with `Connection::flush_outbound`.
#[derive(Debug, Default)]
struct WriteQueue {
    frames: VecDeque<OutboundFrame>,
    queued_bytes: usize,
}

impl WriteQueue {
    fn push(&mut self, frame: Vec<u8>) -> io::Result<()> {
        let len = frame.len();
        if len == 0 {
            return Ok(());
        }
        if len > MAX_OUTBOUND_QUEUE_BYTES
            || self.queued_bytes.saturating_add(len) > MAX_OUTBOUND_QUEUE_BYTES
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "outbound queue is full",
            ));
        }
        self.queued_bytes += len;
        self.frames.push_back(OutboundFrame {
            bytes: std::sync::Arc::new(frame),
            offset: 0,
        });
        Ok(())
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.queued_bytes = 0;
    }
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
    pending_teleport: Mutex<Option<i32>>,
    next_teleport_id: AtomicI32,
    protocol_version: AtomicI32,
    /// Single lock so the server id and verify token cannot be observed or
    /// consumed independently by concurrent tasks.
    pending_login: RwLock<Option<(String, [u8; 4])>>,
    compression_threshold: AtomicI32,
    cipher: Mutex<Option<CipherStream>>,
    closed: AtomicBool,
    known_packs_received: AtomicBool,
    view_position: RwLock<(i32, i32)>,
    position: RwLock<(f64, f64, f64, f32, f32)>,
    settings: RwLock<Option<ClientSettings>>,
    pending_chunks: Mutex<VecDeque<(i32, i32)>>,
    write_queue: Mutex<WriteQueue>,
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
            pending_teleport: Mutex::new(None),
            next_teleport_id: AtomicI32::new(1),
            protocol_version: AtomicI32::new(0),
            pending_login: RwLock::new(None),
            compression_threshold: AtomicI32::new(-1),
            cipher: Mutex::new(None),
            closed: AtomicBool::new(false),
            known_packs_received: AtomicBool::new(false),
            view_position: RwLock::new((i32::MAX, i32::MAX)),
            position: RwLock::new((0.5, 64.0, 0.5, 0.0, 0.0)),
            settings: RwLock::new(None),
            pending_chunks: Mutex::new(VecDeque::new()),
            write_queue: Mutex::new(WriteQueue::default()),
        })
    }

    /// Current protocol state.
    pub fn state(&self) -> ClientState {
        *self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Compression threshold currently applied to outbound frames.
    ///
    /// A negative value means compression is disabled.
    pub fn compression_threshold(&self) -> i32 {
        self.compression_threshold.load(Ordering::Relaxed)
    }

    /// Whether encryption is active on this connection.
    pub fn is_encrypted(&self) -> bool {
        self.cipher
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    /// Records the client's Known Packs response once.
    ///
    /// Returns `true` only for the first response so duplicated packets cannot
    /// send the registry burst twice.
    pub fn acknowledge_known_packs(&self) -> bool {
        !self.known_packs_received.swap(true, Ordering::AcqRel)
    }

    /// Whether the client has answered Clientbound Known Packs.
    pub fn known_packs_received(&self) -> bool {
        self.known_packs_received.load(Ordering::Acquire)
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

    /// Stores the latest client settings, replacing any earlier value.
    pub fn set_settings(&self, settings: ClientSettings) {
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = Some(settings);
    }

    /// Returns the latest parsed client settings.
    pub fn settings(&self) -> Option<ClientSettings> {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Records a player position update.
    pub fn set_position(&self, x: f64, y: f64, z: f64, yaw: f32, pitch: f32) {
        *self.position.write().unwrap_or_else(|e| e.into_inner()) = (x, y, z, yaw, pitch);
    }

    /// Issues a new server teleport id and records it as pending.
    pub fn issue_teleport(&self) -> i32 {
        let mut current = self.next_teleport_id.load(Ordering::Relaxed);
        loop {
            let id = if current > 0 { current } else { 1 };
            let next = if id == i32::MAX { 1 } else { id + 1 };
            if self
                .next_teleport_id
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                *self
                    .pending_teleport
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(id);
                return id;
            }
            current = self.next_teleport_id.load(Ordering::Relaxed);
        }
    }

    /// Consumes a teleport id issued by the server, rejecting stale responses.
    pub fn confirm_teleport(&self, id: i32) -> bool {
        let mut pending = self
            .pending_teleport
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *pending == Some(id) {
            *pending = None;
            true
        } else {
            false
        }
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

    /// Replaces the columns still waiting to be streamed to this client.
    pub(crate) fn set_pending_chunks(&self, chunks: impl IntoIterator<Item = (i32, i32)>) {
        *self
            .pending_chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = chunks.into_iter().collect();
    }

    /// Takes up to `limit` pending columns for the next chunk batch.
    pub(crate) fn take_chunk_batch(&self, limit: usize) -> Vec<(i32, i32)> {
        let mut pending = self
            .pending_chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = pending.len().min(limit);
        pending.drain(..count).collect()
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
        let pushed = self
            .write_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(frame);
        if let Err(error) = pushed {
            // A producer must never block on a slow reader. Overflow is a
            // protocol-level backpressure signal: disconnect that client.
            self.close();
            return Err(error);
        }
        Ok(())
    }

    /// Writes queued frames from the owning client task.
    ///
    /// Returns early on `WouldBlock`/`TimedOut`; the caller retries on its
    /// next loop iteration. Other threads may keep enqueueing while this runs.
    pub fn flush_outbound(&self) -> io::Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        for _ in 0..256 {
            let (bytes, offset) = {
                let queue = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
                match queue.frames.front() {
                    Some(frame) => (frame.bytes.clone(), frame.offset),
                    None => return Ok(()),
                }
            };
            if offset >= bytes.len() {
                let mut queue = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(frame) = queue.frames.pop_front() {
                    queue.queued_bytes = queue.queued_bytes.saturating_sub(frame.bytes.len());
                }
                continue;
            }
            let written = {
                let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
                stream.write(&bytes[offset..])
            };
            match written {
                Ok(0) => {
                    self.close();
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "client socket accepted no bytes",
                    ));
                }
                Ok(count) => {
                    let mut queue = self.write_queue.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(frame) = queue.frames.front_mut() {
                        frame.offset += count;
                        let frame_len = frame.bytes.len();
                        if frame.offset >= frame_len {
                            queue.queued_bytes = queue.queued_bytes.saturating_sub(frame_len);
                            queue.frames.pop_front();
                        }
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => {
                    self.close();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Number of bytes currently waiting for the client task to write.
    pub fn queued_outbound_bytes(&self) -> usize {
        self.write_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queued_bytes
    }

    /// Closes the underlying socket and discards queued frames.
    pub fn close(&self) {
        self.mark_closed();
        self.write_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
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
    config_path: Mutex<Option<PathBuf>>,
    config_mtime: Mutex<Option<SystemTime>>,
    runtime: RwLock<ReloadableConfig>,
    events: Arc<EventRegistry>,
    commands: Arc<CommandDispatcher>,
    lifecycle: Lifecycle,
    tick: AtomicU64,
    started: Instant,
    next_id: AtomicU64,
    entities: EntityRegistry,
    players: RwLock<Vec<Arc<Connection>>>,
    encryption_key: OnceLock<Result<Arc<RsaKeyPair>, String>>,
    log_sink: Arc<LogSink>,
    log_file_writer: Option<Arc<RotatingFileWriter>>,
    health: Arc<HealthMonitor>,
    metrics_text: RwLock<String>,
    timing: Mutex<TimingSummary>,
    login_throttle: Mutex<LoginThrottle>,
    accept_throttle: Mutex<LoginThrottle>,
    connection_limiter: ConnectionLimiter,
    identity_gate: IdentityGate,
    permissions: Mutex<PermissionState>,
    audit: Arc<AuditLog>,
    world_generator: RwLock<Arc<dyn WorldGenerator>>,
}

impl SharedState {
    /// Builds a fresh shared state in [`LifecycleState::Loading`].
    pub fn new(config: ServerConfig) -> Arc<Self> {
        let mut writer_warnings = Vec::new();
        let mut log_file_writer = None;
        let writer: Arc<dyn LogWriter> = match config.log_destination {
            LogDestination::Stdout => Arc::new(StdoutWriter),
            LogDestination::Stderr => Arc::new(StderrWriter),
            LogDestination::File => match config.resolve_data_path(&config.log_file) {
                Ok(path) => match RotatingFileWriter::with_rotation(
                    path,
                    config.log_max_bytes,
                    config.log_keep,
                ) {
                    Ok(file_writer) => {
                        let file_writer = Arc::new(file_writer);
                        log_file_writer = Some(Arc::clone(&file_writer));
                        file_writer
                    }
                    Err(error) => {
                        writer_warnings.push(format!("could not open log file: {error}"));
                        Arc::new(StdoutWriter)
                    }
                },
                Err(error) => {
                    writer_warnings.push(format!("could not resolve log file: {error}"));
                    Arc::new(StdoutWriter)
                }
            },
        };
        let color = config
            .log_destination
            .terminal_fd()
            .is_some_and(|fd| config.color.enabled_on(fd));
        let min_level = if config.debug_mode && config.log_level.as_u8() < LogLevel::Debug.as_u8() {
            LogLevel::Debug
        } else {
            config.log_level
        };
        let log_sink = Arc::new(
            LogSink::builder(writer)
                .min_level(min_level)
                .format(config.log_format)
                .color(color)
                .history_capacity(config.log_history)
                .build(),
        );
        for warning in writer_warnings {
            log_sink.warn("logs", &warning);
        }
        let health = Arc::new(HealthMonitor::new());
        let initial_metrics = health.snapshot().prometheus(&config.metrics_prefix);
        let login_throttle = Mutex::new(LoginThrottle::new(
            Duration::from_secs(config.login_window_seconds),
            config.login_max_attempts,
            config.login_max_failures,
            Duration::from_secs(config.login_backoff_seconds),
            config.security_max_tracked_ips,
        ));
        // Raw accepts use a separate short-window throttle so a rapid
        // connect/disconnect flood is rejected before a client task spawns.
        let accept_throttle = Mutex::new(LoginThrottle::new(
            Duration::from_secs(config.connection_rate_window_seconds),
            config.connection_rate_per_ip,
            1,
            Duration::ZERO,
            config.security_max_tracked_ips,
        ));
        let connection_limiter = ConnectionLimiter::new(config.max_connections_per_ip);
        let mut identity_gate = IdentityGate::new();
        for value in config.allowlist_uuids.split(',') {
            let _ = identity_gate.allow_uuid_text(value.trim());
        }
        for value in config.allowlist_usernames.split(',') {
            identity_gate.allow_username(value.trim());
        }
        for value in config.denylist_uuids.split(',') {
            let _ = identity_gate.deny_uuid_text(value.trim());
        }
        for value in config.denylist_usernames.split(',') {
            identity_gate.deny_username(value.trim());
        }
        let data_root = config
            .resolve_data_path(Path::new("."))
            .unwrap_or_else(|_| config.data_root.clone());
        let recovery_warnings = recover_corrupt_files(&data_root, config.backup_keep);
        for warning in recovery_warnings {
            log_sink.warn("recovery", &warning);
        }
        let (permissions, warnings) = PermissionState::load(&data_root);
        for warning in warnings {
            log_sink.warn("permissions", &warning);
        }
        let audit_path = config
            .resolve_data_path(Path::new("logs/audit.jsonl"))
            .ok()
            .filter(|_| config.audit_log);
        let audit = Arc::new(AuditLog::new(audit_path));
        let runtime = config.reloadable();
        Arc::new(Self {
            config,
            config_path: Mutex::new(None),
            config_mtime: Mutex::new(None),
            runtime: RwLock::new(runtime),
            events: Arc::new(EventRegistry::new()),
            commands: Arc::new(CommandDispatcher::new()),
            lifecycle: Lifecycle::new(),
            tick: AtomicU64::new(0),
            started: Instant::now(),
            next_id: AtomicU64::new(0),
            players: RwLock::new(Vec::new()),
            entities: EntityRegistry::default(),
            encryption_key: OnceLock::new(),
            log_sink,
            log_file_writer,
            health,
            metrics_text: RwLock::new(initial_metrics),
            timing: Mutex::new(TimingSummary::default()),
            login_throttle,
            accept_throttle,
            connection_limiter,
            identity_gate,
            permissions: Mutex::new(permissions),
            audit,
            world_generator: RwLock::new(Arc::new(EmptyWorldGenerator)),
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

    /// Installs the generator used for every column streamed to players.
    pub fn set_world_generator(&self, generator: Arc<dyn WorldGenerator>) {
        *self
            .world_generator
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = generator;
    }

    /// The generator used for every column streamed to players.
    pub fn world_generator(&self) -> Arc<dyn WorldGenerator> {
        self.world_generator
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Last-good startup configuration; safe reloads never mutate it.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Whether per-packet wire debug logging is enabled.
    pub fn debug_mode(&self) -> bool {
        self.config.debug_mode
    }

    /// Logs one decoded packet when `debug-mode` is enabled.
    pub(crate) fn debug_packet(
        &self,
        direction: &str,
        connection: &Connection,
        state: ClientState,
        id: u32,
        body: &[u8],
    ) {
        if !self.debug_mode() {
            return;
        }
        // Encryption Begin carries the RSA public key and verify token in both
        // directions, and the response carries the encrypted shared secret.
        let redacted = state == ClientState::Login && id == packets::login::ENCRYPTION_BEGIN;
        self.log_sink.debug(
            "wire",
            &format!(
                "client={} direction={} state={:?} id=0x{:02x} body_len={} compressed={} encrypted={} body={}",
                connection.id,
                direction,
                state,
                id,
                body.len(),
                connection.compression_threshold() >= 0,
                connection.is_encrypted(),
                debug_body_hex(body, redacted),
            ),
        );
    }

    /// Path of the configuration file used for reloads, when known.
    pub fn config_path(&self) -> Option<PathBuf> {
        self.config_path
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Records the configuration file path and its current modification time.
    pub fn set_config_path(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        *self
            .config_mtime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = modified;
        *self
            .config_path
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(path);
    }

    /// Safe values currently applied to the running server.
    pub fn reloadable_config(&self) -> ReloadableConfig {
        self.runtime
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Current server list message, including safe reloads.
    pub fn motd(&self) -> String {
        self.reloadable_config().motd
    }

    /// Current backup retention, including safe reloads.
    pub fn backup_keep(&self) -> usize {
        self.reloadable_config().backup_keep
    }

    /// Applies a validated safe reload from configuration text.
    ///
    /// Invalid input leaves the current runtime values untouched. Unsafe
    /// changes are reported for logging but never copied into runtime state.
    pub fn reload_config_text(&self, text: &str) -> Result<ReloadReport, String> {
        let (_candidate, report) = plan_reload(&self.config, text)?;
        {
            let mut runtime = self
                .runtime
                .write()
                .unwrap_or_else(|error| error.into_inner());
            *runtime = report.applied.clone();
        }
        self.log_sink.set_min_level(report.applied.log_level);
        self.log_sink.set_format(report.applied.log_format);
        for warning in &report.warnings {
            self.log_sink.warn("config", warning);
        }
        for key in &report.restart_required {
            self.log_sink
                .warn("config", &format!("{key} changed; restart required"));
        }
        Ok(report)
    }

    /// Reloads the active configuration file, if one was registered.
    pub fn reload_config(&self) -> Result<ReloadReport, String> {
        let path = self
            .config_path()
            .ok_or_else(|| "no configuration file registered for reload".to_owned())?;
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let report = self.reload_config_text(&text)?;
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        *self
            .config_mtime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = modified;
        Ok(report)
    }

    /// Polls the configuration file's modification time and reloads if needed.
    ///
    /// Returns `None` when nothing changed. A failed reload is returned as
    /// `Some(Err(..))` so the caller can log it without aborting the tick loop.
    pub fn poll_config_reload(&self) -> Option<Result<ReloadReport, String>> {
        let path = self.config_path()?;
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())?;
        let previous = *self
            .config_mtime
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if previous == Some(modified) {
            return None;
        }
        *self
            .config_mtime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(modified);
        Some(self.reload_config())
    }

    /// Shared structured log sink.
    pub fn log_sink(&self) -> &Arc<LogSink> {
        &self.log_sink
    }

    /// Reopens the current log file after an external rotation or config reload.
    ///
    /// Returns `Ok(())` for terminal destinations, which have no file handle.
    pub fn reopen_log(&self) -> io::Result<()> {
        match &self.log_file_writer {
            Some(writer) => writer.reopen(),
            None => Ok(()),
        }
    }

    /// Shared health monitor and metrics.
    pub fn health(&self) -> &Arc<HealthMonitor> {
        &self.health
    }

    /// Most recent Prometheus text shared with the loopback endpoint.
    pub fn metrics_text(&self) -> String {
        self.metrics_text
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Publishes the same metrics text written to `logs/metrics.txt`.
    pub fn set_metrics_text(&self, text: &str) {
        *self
            .metrics_text
            .write()
            .unwrap_or_else(|error| error.into_inner()) = text.to_owned();
    }

    /// Records one startup or shutdown phase duration.
    pub fn record_timing(&self, phase: &'static str, duration: Duration) {
        self.timing
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(phase, duration);
    }

    /// Snapshot of all recorded phase durations.
    pub fn timing_summary(&self) -> TimingSummary {
        self.timing
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Per-IP login throttle.
    pub fn login_throttle(&self) -> &Mutex<LoginThrottle> {
        &self.login_throttle
    }

    /// Short-window throttle for raw TCP accepts, shared with the accept loop.
    pub fn accept_throttle(&self) -> &Mutex<LoginThrottle> {
        &self.accept_throttle
    }

    /// Simultaneous connection limiter.
    pub fn connection_limiter(&self) -> &ConnectionLimiter {
        &self.connection_limiter
    }

    /// Identity allowlist/denylist gate.
    pub fn identity_gate(&self) -> &IdentityGate {
        &self.identity_gate
    }

    /// Snapshot/restore store rooted at the configured data directory.
    pub fn backup_store(&self) -> BackupStore {
        let root = self
            .config
            .resolve_data_path(Path::new("."))
            .unwrap_or_else(|_| self.config.data_root.clone());
        BackupStore::new(root)
    }

    /// Shared permission graph and operator store.
    pub fn permissions(&self) -> &Mutex<PermissionState> {
        &self.permissions
    }

    /// Shared privileged-action audit log.
    pub fn audit(&self) -> &Arc<AuditLog> {
        &self.audit
    }

    /// Runs a mutation against the permission state under one lock.
    pub fn with_permissions<T>(&self, action: impl FnOnce(&mut PermissionState) -> T) -> T {
        let mut permissions = self
            .permissions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        action(&mut permissions)
    }

    /// Checks whether a command source may execute `node`.
    pub fn has_permission(&self, source: &CommandSource, node: &str) -> PermissionDecision {
        let uuid = match source {
            CommandSource::Console => None,
            CommandSource::Player { player, .. } => self.player_uuid(*player),
        };
        let permissions = self
            .permissions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        permissions.check(source, node, uuid)
    }

    /// Appends one privileged-action record and reports write failures.
    pub fn audit_action(&self, entry: &AuditEntry) {
        if let Err(error) = self.audit().append(entry) {
            self.log(
                LogLevel::Warn.as_u8() as u32,
                &format!("audit write failed: {error}"),
            );
        }
    }

    /// Admits one login attempt from `ip`, returning a kick reason on rejection.
    pub fn admit_login(&self, ip: std::net::IpAddr) -> Result<(), String> {
        let mut throttle = self
            .login_throttle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        throttle.admit(ip).map_err(ThrottleDecision::message)
    }

    /// Records a failed authentication from `ip`.
    pub fn record_auth_failure(&self, ip: std::net::IpAddr) {
        self.health.metrics().auth_failures.increment();
        let mut throttle = self
            .login_throttle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        throttle.record_failure(ip);
    }

    /// Clears throttling state after a successful authentication.
    pub fn record_auth_success(&self, ip: std::net::IpAddr) {
        let mut throttle = self
            .login_throttle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        throttle.record_success(ip);
    }

    /// Shared event registry.
    pub fn events(&self) -> &Arc<EventRegistry> {
        &self.events
    }

    /// Shared console/chat command dispatcher.
    pub fn commands(&self) -> &Arc<CommandDispatcher> {
        &self.commands
    }

    /// Dispatches one console or chat command line.
    pub fn dispatch_command(&self, input: &str, source: CommandSource) -> CommandOutcome {
        self.commands.execute(self, input, source)
    }

    /// Lifecycle state machine for this server.
    pub fn lifecycle(&self) -> &Lifecycle {
        &self.lifecycle
    }

    /// Current lifecycle phase.
    pub fn lifecycle_state(&self) -> LifecycleState {
        self.lifecycle.state()
    }

    /// Advances the lifecycle and emits the matching server event when one
    /// exists for `target`.
    ///
    /// `Loading` has no event id in the frozen plugin API, so that transition
    /// is silent. Rejected transitions are returned as [`LifecycleError`] and
    /// never emit an event.
    pub fn transition_lifecycle(
        &self,
        target: LifecycleState,
    ) -> Result<LifecycleState, LifecycleError> {
        let from = self.lifecycle.transition(target)?;
        let tick = self.tick();
        let event = match target {
            LifecycleState::Loading => None,
            LifecycleState::Starting => Some(EVENT_SERVER_STARTING),
            LifecycleState::Running => Some(EVENT_SERVER_STARTED),
            LifecycleState::Stopping => Some(EVENT_SERVER_STOPPING),
            LifecycleState::Stopped => Some(EVENT_SERVER_STOPPED),
        };
        if let Some(event) = event {
            self.events().emit_server(event, tick);
        }
        match target {
            LifecycleState::Running => self.health.begin_running(),
            LifecycleState::Stopping | LifecycleState::Stopped => self
                .health
                .set_status(crate::observability::HealthStatus::Stopping),
            LifecycleState::Loading | LifecycleState::Starting => {}
        }
        Ok(from)
    }

    /// Whether the server should keep accepting and ticking.
    pub fn running(&self) -> bool {
        self.lifecycle_state() == LifecycleState::Running
    }

    /// Requests graceful shutdown.
    ///
    /// A server in `Loading`, `Starting` or `Running` moves to `Stopping`, which
    /// emits `EVENT_SERVER_STOPPING`. Repeated requests are ignored because the
    /// transition can only succeed once.
    pub fn stop(&self) {
        if matches!(
            self.lifecycle_state(),
            LifecycleState::Loading | LifecycleState::Starting | LifecycleState::Running
        ) {
            let _ = self.transition_lifecycle(LifecycleState::Stopping);
        }
    }

    /// Current tick.
    pub fn tick(&self) -> u64 {
        self.tick.load(Ordering::Relaxed)
    }

    /// Advances the tick counter.
    pub fn advance_tick(&self) -> u64 {
        let tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
        self.health.record_tick();
        tick
    }

    /// Uptime in milliseconds.
    pub fn uptime_ms(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Allocates a connection id and player entity id.
    pub fn next_connection_ids(&self) -> (u64, i32) {
        let id = self.next_connection_id();
        (id, id as i32)
    }

    /// Allocates the next connection id.
    pub fn next_connection_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Authoritative entity registry shared by players and future gameplay.
    pub fn entities(&self) -> &EntityRegistry {
        &self.entities
    }

    /// Spawns a player entity and returns its unique positive id.
    pub fn spawn_player_entity(
        &self,
        uuid: [u8; 16],
        position: (f64, f64, f64),
    ) -> Result<i32, String> {
        self.entities
            .spawn(EntityKind::new(EntityKind::PLAYER), Some(uuid), position)
    }

    /// Registers a connection as an online player.
    pub fn add_player(&self, connection: Arc<Connection>) {
        let mut players = self.players.write().unwrap_or_else(|e| e.into_inner());
        if !players.iter().any(|player| player.id == connection.id) {
            players.push(connection);
        }
        self.health
            .metrics()
            .connected_players
            .set(players.len() as i64);
    }

    /// Removes a player by connection id.
    pub fn remove_player(&self, id: u64) {
        let mut players = self.players.write().unwrap_or_else(|e| e.into_inner());
        players.retain(|player| player.id != id);
        self.health
            .metrics()
            .connected_players
            .set(players.len() as i64);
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

    /// Log through the shared structured sink.
    ///
    /// Legacy levels `0/1/2/3+` map to error/warn/info/debug/trace. Plugin
    /// callers use `3+` and are tagged as such so their lines remain attributable
    /// without changing the frozen plugin ABI.
    pub fn log(&self, level: u32, message: &str) {
        let mapped = LogLevel::from_legacy(level);
        if level >= 3 {
            self.log_sink
                .emit(mapped, "plugin", message, &[("source", "plugin")]);
        } else {
            self.log_sink.log(mapped, "axion", message);
        }
    }

    /// Sends a packet to one connection.
    pub fn send(&self, connection: &Connection, id: u32, body: Vec<u8>) -> bool {
        let bytes = 1 + body.len();
        self.debug_packet("S->C", connection, connection.state(), id, &body);
        match connection.send(self, id, body) {
            Ok(()) => {
                let metrics = self.health.metrics();
                metrics.packets_out.increment();
                metrics.bytes_out.add(bytes as u64);
                true
            }
            Err(error) => {
                self.log(
                    LogLevel::Error.as_u8() as u32,
                    &format!("write to {} failed: {error}", connection.addr),
                );
                connection.close();
                false
            }
        }
    }

    /// Sends a handshake-critical packet without plugin interception.
    pub fn send_protocol(&self, connection: &Connection, id: u32, body: Vec<u8>) -> bool {
        let bytes = 1 + body.len();
        self.debug_packet("S->C", connection, connection.state(), id, &body);
        match connection.send_protocol(id, body) {
            Ok(()) => {
                let metrics = self.health.metrics();
                metrics.packets_out.increment();
                metrics.bytes_out.add(bytes as u64);
                true
            }
            Err(error) => {
                self.log(0, &format!("write to {} failed: {error}", connection.addr));
                connection.close();
                false
            }
        }
    }

    /// Broadcasts a sanitised system message in normal chat position.
    pub fn broadcast_system(&self, message: &str) {
        let message = sanitize_chat_text(message);
        if message.is_empty() {
            return;
        }
        self.broadcast(
            packets::play::SYSTEM_CHAT,
            packets::play_system_chat(&message, false),
        );
    }

    /// Broadcasts a sanitised action-bar message without a player prefix.
    pub fn broadcast_action_bar(&self, message: &str) {
        let message = sanitize_chat_text(message);
        if message.is_empty() {
            return;
        }
        self.broadcast(
            packets::play::SYSTEM_CHAT,
            packets::play_system_chat(&message, true),
        );
    }

    /// Broadcasts a sanitised player chat message with its `<name>` prefix.
    pub fn broadcast_chat(&self, username: &str, message: &str) -> bool {
        let name = sanitize_chat_text(username);
        let message = sanitize_chat_text(message);
        if name.is_empty() || message.is_empty() {
            return false;
        }
        self.broadcast_system(&format!("<{name}> {message}"));
        true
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

    /// Canonical UUID of an online player.
    pub fn player_uuid(&self, player: u64) -> Option<[u8; 16]> {
        self.players()
            .iter()
            .find(|connection| connection.id == player)
            .and_then(|connection| connection.profile())
            .map(|profile| profile.uuid)
    }

    /// Finds an online player by UUID, connection id, exact name or name prefix.
    pub fn resolve_player(&self, query: &str) -> Option<Arc<Connection>> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        let uuid = parse_player_uuid(query);
        let lowered = query.to_ascii_lowercase();
        self.players().into_iter().find(|connection| {
            if uuid.is_some_and(|uuid| {
                connection
                    .profile()
                    .is_some_and(|profile| profile.uuid == uuid)
            }) {
                return true;
            }
            connection.id.to_string() == query
                || connection.profile().is_some_and(|profile| {
                    let name = profile.username.to_ascii_lowercase();
                    name == lowered || name.starts_with(&lowered)
                })
        })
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

    /// Backwards-compatible alias for [`SharedState::broadcast_system`].
    pub fn broadcast_message(&self, message: &str) {
        self.broadcast_system(message);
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

/// Renders a bounded body preview, or a redaction marker for secret packets.
fn debug_body_hex(body: &[u8], redacted: bool) -> String {
    if redacted {
        return "<redacted>".to_owned();
    }
    // Space-separated pairs keep the generic secret redactor from treating a
    // long contiguous hex token as a credential and hiding the whole line.
    let mut out = String::with_capacity(DEBUG_BODY_HEX_LIMIT * 3 + 3);
    for byte in body.iter().take(DEBUG_BODY_HEX_LIMIT) {
        if !out.is_empty() {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02x}");
    }
    if body.len() > DEBUG_BODY_HEX_LIMIT {
        out.push_str("...");
    }
    if out.is_empty() {
        out.push_str("<empty>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_api::EventPayload;
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = TcpStream::connect(address).unwrap();
        let (socket, _) = listener.accept().unwrap();
        (socket, peer)
    }

    fn lifecycle_at(state: LifecycleState) -> Lifecycle {
        let lifecycle = Lifecycle::new();
        if state == LifecycleState::Loading {
            return lifecycle;
        }
        for target in [
            LifecycleState::Starting,
            LifecycleState::Running,
            LifecycleState::Stopping,
            LifecycleState::Stopped,
        ] {
            lifecycle.transition(target).unwrap();
            if lifecycle.state() == state {
                break;
            }
        }
        assert_eq!(lifecycle.state(), state);
        lifecycle
    }

    #[test]
    fn sanitize_chat_text_strips_unsafe_characters_and_bounds_length() {
        assert_eq!(sanitize_chat_text("  hello§c world\n"), "hello world");
        let long = "x".repeat(MAX_CHAT_MESSAGE_LEN + 50);
        assert_eq!(
            sanitize_chat_text(&long).chars().count(),
            MAX_CHAT_MESSAGE_LEN
        );
        assert_eq!(
            sanitize_chat_text(&format!("a\u{7}b\u{1b}[31mc\u{0}d")),
            "ab[31mcd"
        );
        assert!(sanitize_chat_text("§c§l").is_empty());
    }

    #[test]
    fn system_chat_bodies_round_trip_the_action_bar_flag() {
        for action_bar in [false, true] {
            let message = "server notice";
            let body = axion_protocol::packets::play_system_chat(message, action_bar);
            let nbt_len = 1 + 2 + message.len();
            assert_eq!(
                axion_protocol::nbt::Nbt::decode(&body[..nbt_len]).unwrap(),
                axion_protocol::nbt::Nbt::String(message.to_owned())
            );
            assert_eq!(body[nbt_len], u8::from(action_bar));
            assert_eq!(body.len(), nbt_len + 1);
        }
    }

    #[test]
    fn chat_broadcasts_keep_player_prefix_and_drop_empty_text() {
        let shared = SharedState::new(ServerConfig::default());
        assert!(shared.broadcast_chat("Alex", "hello"));
        assert!(!shared.broadcast_chat("Alex", "§c§l"));
        assert!(!shared.broadcast_chat("", "hello"));
        shared.broadcast_system("§7server notice\n");
        shared.broadcast_action_bar("§7action bar\n");
    }

    #[test]
    fn lifecycle_accepts_the_documented_sequence() {
        let lifecycle = Lifecycle::new();
        assert_eq!(lifecycle.state(), LifecycleState::Loading);
        for (from, to) in [
            (LifecycleState::Loading, LifecycleState::Starting),
            (LifecycleState::Starting, LifecycleState::Running),
            (LifecycleState::Running, LifecycleState::Stopping),
            (LifecycleState::Stopping, LifecycleState::Stopped),
        ] {
            assert_eq!(lifecycle.transition(to).unwrap(), from);
            assert_eq!(lifecycle.state(), to);
        }
        assert_eq!(LifecycleState::Running.as_u8(), 2);
        assert_eq!(LifecycleState::from_u8(4), Some(LifecycleState::Stopped));
        assert_eq!(LifecycleState::from_u8(99), None);
    }

    #[test]
    fn invalid_lifecycle_transitions_are_rejected() {
        let cases = [
            (LifecycleState::Loading, LifecycleState::Running),
            (LifecycleState::Loading, LifecycleState::Stopped),
            (LifecycleState::Starting, LifecycleState::Stopped),
            (LifecycleState::Running, LifecycleState::Loading),
            (LifecycleState::Running, LifecycleState::Running),
            (LifecycleState::Running, LifecycleState::Stopped),
            (LifecycleState::Stopping, LifecycleState::Starting),
            (LifecycleState::Stopping, LifecycleState::Running),
            (LifecycleState::Stopped, LifecycleState::Starting),
            (LifecycleState::Stopped, LifecycleState::Stopped),
        ];
        for (from, to) in cases {
            let lifecycle = lifecycle_at(from);
            let error = lifecycle.transition(to).unwrap_err();
            assert_eq!(error.from, from);
            assert_eq!(error.to, to);
            assert_eq!(
                lifecycle.state(),
                from,
                "failed transition {from:?} -> {to:?}"
            );
            assert!(error.to_string().contains(from.label()));
            assert!(error.to_string().contains(to.label()));
        }
    }

    #[test]
    fn lifecycle_events_follow_transitions() {
        let shared = SharedState::new(ServerConfig::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut subscriptions = Vec::new();
        for event in [
            EVENT_SERVER_STARTING,
            EVENT_SERVER_STARTED,
            EVENT_SERVER_STOPPING,
            EVENT_SERVER_STOPPED,
        ] {
            let seen = Arc::clone(&seen);
            subscriptions.push(shared.events().subscribe(event, 0, move |payload, _| {
                assert!(matches!(payload, EventPayload::Server { .. }));
                seen.lock().unwrap().push(event);
            }));
        }

        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Stopping)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Stopped)
            .unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                EVENT_SERVER_STARTING,
                EVENT_SERVER_STARTED,
                EVENT_SERVER_STOPPING,
                EVENT_SERVER_STOPPED
            ]
        );
    }

    #[test]
    fn stop_is_idempotent_and_rejects_duplicate_events() {
        let shared = SharedState::new(ServerConfig::default());
        let stopping = Arc::new(Mutex::new(0));
        let stopped = Arc::new(Mutex::new(0));
        let stop_counter = Arc::clone(&stopping);
        let _stopping = shared
            .events()
            .subscribe(EVENT_SERVER_STOPPING, 0, move |_, _| {
                *stop_counter.lock().unwrap() += 1;
            });
        let stop_counter = Arc::clone(&stopped);
        let _stopped = shared
            .events()
            .subscribe(EVENT_SERVER_STOPPED, 0, move |_, _| {
                *stop_counter.lock().unwrap() += 1;
            });

        shared
            .transition_lifecycle(LifecycleState::Starting)
            .unwrap();
        shared
            .transition_lifecycle(LifecycleState::Running)
            .unwrap();
        assert!(shared.running());
        shared.stop();
        assert_eq!(shared.lifecycle_state(), LifecycleState::Stopping);
        assert!(!shared.running());
        shared.stop();
        assert_eq!(*stopping.lock().unwrap(), 1);
        shared
            .transition_lifecycle(LifecycleState::Stopped)
            .unwrap();
        shared.stop();
        assert_eq!(*stopped.lock().unwrap(), 1);
    }

    #[test]
    fn file_log_destination_writes_and_reopens() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("axion-state-log-{}-{nonce}", std::process::id()));
        let mut config = ServerConfig::default();
        config.data_root = root.clone();
        config.audit_log = false;
        config.log_destination = LogDestination::File;
        config.log_file = PathBuf::from("logs/server.log");
        let shared = SharedState::new(config);
        shared.log_sink().info("test", "first line");
        let path = root.join("logs/server.log");
        assert!(fs::read_to_string(&path).unwrap().contains("first line"));

        fs::write(&path, "external rotation\n").unwrap();
        shared.reopen_log().unwrap();
        shared.log_sink().info("test", "second line");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("external rotation"));
        assert!(text.contains("second line"));
        drop(shared);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_transitions_have_a_single_winner() {
        let lifecycle = Arc::new(lifecycle_at(LifecycleState::Starting));
        let successes = Arc::new(Mutex::new(0));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let lifecycle = Arc::clone(&lifecycle);
            let successes = Arc::clone(&successes);
            threads.push(thread::spawn(move || {
                if lifecycle.transition(LifecycleState::Running).is_ok() {
                    *successes.lock().unwrap() += 1;
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*successes.lock().unwrap(), 1);
        assert_eq!(lifecycle.state(), LifecycleState::Running);
    }

    #[test]
    fn safe_reload_updates_runtime_without_mutating_last_good_config() {
        let root = std::env::temp_dir().join(format!(
            "axion-reload-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut config = ServerConfig::default();
        fs::create_dir_all(&root).unwrap();
        config.data_root = root.clone();
        config.audit_log = false;
        let baseline_motd = config.motd.clone();
        let shared = SharedState::new(config);
        let text = "motd = \"Reloaded\"\nport = 25566\nbackup-keep = 9\nlog-level = \"debug\"\nlog-format = \"json\"\n";
        let report = shared.reload_config_text(text).unwrap();
        assert_eq!(shared.motd(), "Reloaded");
        assert_eq!(shared.backup_keep(), 9);
        assert_eq!(shared.config().motd, baseline_motd);
        assert_eq!(shared.config().port, 25565);
        assert!(report.restart_required.contains(&"port"));

        let applied = shared.motd();
        assert!(shared.reload_config_text("port = 70000\n").is_err());
        assert_eq!(shared.motd(), applied);
        for _ in 0..3 {
            assert_eq!(
                shared.reload_config_text(text).unwrap().applied,
                report.applied
            );
        }
        drop(shared);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn config_mtime_poll_applies_changes_once() {
        let root = std::env::temp_dir().join(format!(
            "axion-reload-poll-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("server.toml");
        fs::write(&path, "motd = \"First\"\n").unwrap();
        let mut config = ServerConfig::default();
        config.data_root = root.clone();
        config.audit_log = false;
        let shared = SharedState::new(config);
        shared.set_config_path(&path);
        assert!(shared.poll_config_reload().is_none());

        thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "motd = \"Second\"\n").unwrap();
        let report = shared
            .poll_config_reload()
            .expect("changed mtime should be detected")
            .unwrap();
        assert_eq!(report.applied.motd, "Second");
        assert_eq!(shared.motd(), "Second");
        assert!(shared.poll_config_reload().is_none());
        drop(shared);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn write_queue_rejects_frames_beyond_its_budget() {
        let mut queue = WriteQueue::default();
        queue
            .push(vec![0xab; MAX_OUTBOUND_QUEUE_BYTES])
            .expect("one full-budget frame fits");
        assert_eq!(queue.queued_bytes, MAX_OUTBOUND_QUEUE_BYTES);
        assert_eq!(queue.frames.len(), 1);

        let error = queue.push(vec![1]).expect_err("queue is full");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(queue.frames.len(), 1);
        assert_eq!(queue.queued_bytes, MAX_OUTBOUND_QUEUE_BYTES);

        queue.clear();
        assert!(queue.frames.is_empty());
        assert_eq!(queue.queued_bytes, 0);
    }

    #[test]
    fn flush_outbound_writes_queued_frames_in_order() {
        let (socket, mut peer) = tcp_pair();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let connection = Connection::new(socket, "127.0.0.1:41".parse().unwrap(), 41).unwrap();

        connection.write_frame(0x01, b"first").unwrap();
        connection.write_frame(0x02, b"second").unwrap();
        assert!(connection.queued_outbound_bytes() > 0);
        connection.flush_outbound().unwrap();
        assert_eq!(connection.queued_outbound_bytes(), 0);

        let mut decoder = axion_protocol::FrameDecoder::new(MAX_FRAME_LEN);
        let mut buffer = [0u8; 128];
        let mut bodies = Vec::new();
        while bodies.len() < 2 {
            if let Some((id, body)) = decoder.next_frame().unwrap() {
                bodies.push((id, body));
                continue;
            }
            let count = peer.read(&mut buffer).unwrap();
            assert!(count > 0, "peer received no frames");
            decoder.push(&buffer[..count]);
        }
        assert_eq!(bodies[0], (0x01, b"first".to_vec()));
        assert_eq!(bodies[1], (0x02, b"second".to_vec()));
    }

    #[test]
    fn flush_outbound_resumes_a_partially_written_frame() {
        let (socket, mut peer) = tcp_pair();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut server_writer = socket.try_clone().unwrap();
        let connection = Connection::new(socket, "127.0.0.1:42".parse().unwrap(), 42).unwrap();
        connection.write_frame(0x03, b"partial").unwrap();

        // Simulate an earlier short write: the first two bytes already
        // reached the peer, so only the remainder should be written now.
        {
            let mut queue = connection
                .write_queue
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let frame = queue.frames.front().unwrap();
            server_writer.write_all(&frame.bytes[..2]).unwrap();
            queue.frames.front_mut().unwrap().offset = 2;
        }
        connection.flush_outbound().unwrap();

        let mut decoder = axion_protocol::FrameDecoder::new(MAX_FRAME_LEN);
        let mut buffer = [0u8; 128];
        let frame = loop {
            if let Some(frame) = decoder.next_frame().unwrap() {
                break frame;
            }
            let count = peer.read(&mut buffer).unwrap();
            decoder.push(&buffer[..count]);
        };
        assert_eq!(frame.0, 0x03);
        assert_eq!(frame.1, b"partial".to_vec());
        assert_eq!(connection.queued_outbound_bytes(), 0);
    }

    #[test]
    fn producer_thread_enqueues_and_owner_flushes_to_the_peer() {
        let (socket, mut peer) = tcp_pair();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let connection = Connection::new(socket, "127.0.0.1:44".parse().unwrap(), 44).unwrap();
        let enqueued = AtomicBool::new(false);

        thread::scope(|scope| {
            let producer = scope.spawn(|| {
                connection.write_frame(0x05, b"from-producer").unwrap();
                enqueued.store(true, Ordering::Release);
            });
            while !enqueued.load(Ordering::Acquire) {
                thread::yield_now();
            }
            connection.flush_outbound().unwrap();
            producer.join().unwrap();

            let mut decoder = axion_protocol::FrameDecoder::new(MAX_FRAME_LEN);
            let mut buffer = [0u8; 128];
            let frame = loop {
                if let Some(frame) = decoder.next_frame().unwrap() {
                    break frame;
                }
                let count = peer.read(&mut buffer).unwrap();
                assert!(count > 0, "peer received no frames");
                decoder.push(&buffer[..count]);
            };
            assert_eq!(frame, (0x05, b"from-producer".to_vec()));
        });
        assert_eq!(connection.queued_outbound_bytes(), 0);
    }

    #[test]
    fn outbound_overflow_closes_and_drops_the_queue() {
        let (socket, _peer) = tcp_pair();
        let connection = Connection::new(socket, "127.0.0.1:43".parse().unwrap(), 43).unwrap();
        let mut rejected = None;
        for _ in 0..4096 {
            if let Err(error) = connection.write_frame(0x04, &vec![0; 1024]) {
                rejected = Some(error);
                break;
            }
        }
        let error = rejected.expect("bounded queue must eventually reject a frame");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(connection.is_closed());
        assert_eq!(connection.queued_outbound_bytes(), 0);
    }

    #[test]
    fn debug_body_preview_bounds_hex_and_redacts_secrets() {
        assert_eq!(debug_body_hex(&[], false), "<empty>");
        assert_eq!(debug_body_hex(&[0x01, 0xab], false), "01 ab");
        assert_eq!(debug_body_hex(&[0xff], true), "<redacted>");
        let long = vec![0x5a; DEBUG_BODY_HEX_LIMIT + 1];
        let preview = debug_body_hex(&long, false);
        assert!(preview.ends_with("..."));
        assert_eq!(preview.len(), DEBUG_BODY_HEX_LIMIT * 3 + 2);
        let line = format!("body={}", debug_body_hex(&[0xab; 32], false));
        assert_eq!(crate::auth::redact_secrets(&line), line);
    }
}
