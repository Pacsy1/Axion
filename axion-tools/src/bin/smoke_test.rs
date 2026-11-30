//! End-to-end smoke test for the Axion server binary, written in Rust.
//!
//! Each scenario starts the release server with a temporary config, drives the
//! real Minecraft 26.3 wire format as a client, then stops the server and
//! checks its log. Scenarios cover uncompressed login, compressed login and
//! encrypted + compressed login, plus disconnect paths for a rejected protocol
//! version, a packet sent in the wrong login state and malformed Encryption
//! Response bodies. No third-party crates or Python are needed.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use axion_protocol::compression::decode_compressed;
use axion_protocol::crypto::CipherStream;
use axion_protocol::nbt::Nbt;
use axion_protocol::packets::{config, login, play, status};
use axion_protocol::registries::registries;
use axion_protocol::{
    frame_packet_compressed, offline_uuid, Cursor, Writer, MAX_FRAME_LEN, PROTOCOL_VERSION,
};
use axion_tools::rsa::encrypt_public_der;

const BASE_PORT: u16 = 25599;
const DISCONNECT_BASE_PORT: u16 = BASE_PORT - 3;
const COMPRESSION_THRESHOLD: i32 = 256;
const REGISTRY_COUNT: usize = 32;
const CONFIG_CUSTOM_PAYLOAD: u32 = 0x02;
const MAX_CHAT_CHARS: usize = 256;
const PLUGIN_NAMES: [&str; 2] = [
    "libaxion_example_hello_plugin.so",
    "libaxion_example_event_plugin.so",
];

/// One decoded clientbound frame.
struct Frame {
    id: u32,
    body: Vec<u8>,
    compressed: bool,
}

struct Scenario {
    name: &'static str,
    port: u16,
    encryption: bool,
    threshold: i32,
    username: &'static str,
}

impl Scenario {
    fn expect_compression(&self) -> bool {
        self.threshold >= 0
    }
}

#[derive(Clone, Copy)]
enum DisconnectKind {
    HandshakeProtocol,
    BadLoginState,
    MalformedEncryptionResponse,
}

struct DisconnectScenario {
    name: &'static str,
    port: u16,
    encryption: bool,
    kind: DisconnectKind,
    expected_logs: &'static [&'static str],
}

struct TestClient {
    stream: TcpStream,
    buffer: Vec<u8>,
    cipher: Option<CipherStream>,
    threshold: i32,
    deadline: Instant,
    compressed_sent: usize,
    compressed_received: usize,
}

impl TestClient {
    fn connect(port: u16, server: &mut Child) -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_millis(100)))
                        .map_err(|e| e.to_string())?;
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .map_err(|e| e.to_string())?;
                    return Ok(Self {
                        stream,
                        buffer: Vec::with_capacity(8 * 1024),
                        cipher: None,
                        threshold: -1,
                        deadline: Instant::now() + Duration::from_secs(15),
                        compressed_sent: 0,
                        compressed_received: 0,
                    });
                }
                Err(error) => {
                    if server.try_wait().map_err(|e| e.to_string())?.is_some() {
                        return Err("server exited before accepting connections".to_owned());
                    }
                    if Instant::now() >= deadline {
                        return Err(format!("could not connect to port {port}: {error}"));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn send(&mut self, id: u32, body: &[u8]) -> Result<(), String> {
        let payload_len = Writer::with_capacity(body.len() + 1)
            .write_varint(id as i32)
            .write_bytes(body)
            .len();
        let compressed = self.threshold >= 0 && payload_len >= self.threshold as usize;
        let mut frame = frame_packet_compressed(id, body, self.threshold);
        if let Some(cipher) = self.cipher.as_mut() {
            cipher
                .encrypt(&mut frame)
                .map_err(|error| format!("AES encryption failed: {error}"))?;
        }
        self.stream.write_all(&frame).map_err(|e| e.to_string())?;
        if compressed {
            self.compressed_sent += 1;
        }
        Ok(())
    }

    fn read_frame(&mut self) -> Result<Frame, String> {
        loop {
            if let Some(frame) = self.take_frame()? {
                return Ok(frame);
            }
            if Instant::now() >= self.deadline {
                return Err("timed out waiting for a packet".to_owned());
            }
            let mut chunk = [0u8; 8 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err("server closed the connection".to_owned()),
                Ok(count) => {
                    if let Some(cipher) = self.cipher.as_mut() {
                        cipher
                            .decrypt(&mut chunk[..count])
                            .map_err(|error| format!("AES decryption failed: {error}"))?;
                    }
                    self.buffer.extend_from_slice(&chunk[..count]);
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    fn take_frame(&mut self) -> Result<Option<Frame>, String> {
        let Some((length, header)) = peek_varint(&self.buffer) else {
            return Ok(None);
        };
        if length == 0 || length > MAX_FRAME_LEN {
            return Err(format!("invalid frame length {length}"));
        }
        if self.buffer.len() < header + length {
            return Ok(None);
        }
        // The length VarInt is framing overhead, not part of the frame body.
        let frame: Vec<u8> = self.buffer[header..header + length].to_vec();
        self.buffer.drain(..header + length);
        let (payload, compressed) = if self.threshold >= 0 {
            let mut wrapper = Cursor::new(&frame);
            let uncompressed_len = wire(wrapper.read_varint())?;
            if uncompressed_len < 0 {
                return Err("negative uncompressed frame length".to_owned());
            }
            if uncompressed_len == 0 {
                (wrapper.read_rest().to_vec(), false)
            } else {
                (
                    decode_compressed(&frame, MAX_FRAME_LEN).map_err(|e| e.to_string())?,
                    true,
                )
            }
        } else {
            (frame, false)
        };
        let mut packet = Cursor::new(&payload);
        let id = wire(packet.read_varint())? as u32;
        if compressed {
            self.compressed_received += 1;
        }
        Ok(Some(Frame {
            id,
            body: packet.read_rest().to_vec(),
            compressed,
        }))
    }

    fn expect(&mut self, id: u32) -> Result<Vec<u8>, String> {
        let frame = self.read_frame()?;
        if frame.id != id {
            return Err(format!(
                "expected packet 0x{id:02x}, received 0x{:02x} ({} body bytes: {})",
                frame.id,
                frame.body.len(),
                hex(&frame.body[..frame.body.len().min(16)])
            ));
        }
        Ok(frame.body)
    }

    fn enable_encryption(&mut self, secret: &[u8]) -> Result<(), String> {
        self.cipher = Some(CipherStream::new(secret)?);
        Ok(())
    }

    fn set_compression(&mut self, threshold: i32) {
        self.threshold = threshold;
    }

    fn expect_eof(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut byte = [0u8; 1];
        loop {
            match self.stream.read(&mut byte) {
                Ok(0) => return Ok(()),
                Ok(_) => return Err("server sent extra bytes after disconnect".to_owned()),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err("connection was not closed after disconnect".to_owned());
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

fn peek_varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for index in 0..5 {
        let byte = *bytes.get(index)?;
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

fn wire<T>(result: axion_protocol::Result<T>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

fn ensure(condition: bool, message: impl Into<String>) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn expect_empty(cursor: &Cursor<'_>, label: &str) -> Result<(), String> {
    ensure(
        cursor.is_empty(),
        format!("{label} has {} trailing bytes", cursor.remaining()),
    )
}

/// Reads one unnamed NBT tag by finding the shortest decodable prefix.
fn read_nbt(cursor: &mut Cursor<'_>, body: &[u8], label: &str) -> Result<Nbt, String> {
    let start = cursor.position();
    let remaining = &body[start..];
    for len in 1..=remaining.len() {
        if let Ok(tag) = Nbt::decode(&remaining[..len]) {
            for _ in 0..len {
                wire(cursor.read_u8())?;
            }
            return Ok(tag);
        }
    }
    Err(format!("{label} is not a valid NBT tag"))
}

fn read_byte_array(cursor: &mut Cursor<'_>, label: &str) -> Result<Vec<u8>, String> {
    wire(cursor.read_byte_array()).map_err(|error| format!("{label}: {error}"))
}

/// Vanilla 26.3 encodes `BitSet` as a VarInt byte length followed by Java
/// `BitSet.toByteArray()` bytes, covering sections `-1..=24`.
fn read_light_bitset(cursor: &mut Cursor<'_>, label: &str) -> Result<Vec<u8>, String> {
    read_byte_array(cursor, label)
}

fn bitset_has(bytes: &[u8], bit: usize) -> bool {
    bytes
        .get(bit / 8)
        .is_some_and(|byte| byte & (1u8 << (bit % 8)) != 0)
}

fn assert_section_bitset(bytes: &[u8], label: &str) -> Result<(), String> {
    ensure(
        bytes.len() == 4,
        format!("{label} has {} bytes, expected 4", bytes.len()),
    )?;
    ensure(!bitset_has(bytes, 0), format!("{label} sets section -1"))?;
    for section in 0..24 {
        ensure(
            bitset_has(bytes, section + 1),
            format!("{label} is missing section {section}"),
        )?;
    }
    ensure(!bitset_has(bytes, 25), format!("{label} sets section 24"))?;
    Ok(())
}

fn assert_empty_section_bitset(bytes: &[u8], label: &str) -> Result<(), String> {
    ensure(
        bytes.len() == 4,
        format!("{label} has {} bytes, expected 4", bytes.len()),
    )?;
    ensure(
        bitset_has(bytes, 0),
        format!("{label} is missing section -1"),
    )?;
    for section in 0..24 {
        ensure(
            !bitset_has(bytes, section + 1),
            format!("{label} sets section {section}"),
        )?;
    }
    ensure(
        bitset_has(bytes, 25),
        format!("{label} is missing section 24"),
    )?;
    Ok(())
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("axion-tools must live in the workspace root")
        .to_path_buf()
}

fn wait_for_free_port(port: u16) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(_) => return Ok(()),
            Err(error) if Instant::now() >= deadline => {
                return Err(format!("port {port} is still in use: {error}"));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn stop_server(mut server: Child) -> Result<String, String> {
    if let Some(stdin) = server.stdin.as_mut() {
        let _ = writeln!(stdin, "stop");
        let _ = stdin.flush();
    }
    // Closing stdin prevents the console watcher from blocking `wait`.
    server.stdin.take();
    let output = server.wait_with_output().map_err(|e| e.to_string())?;
    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(log)
}

fn test_status(client: &mut TestClient, port: u16) -> Result<(), String> {
    client.send(0x00, &handshake(port, 1))?;
    client.send(status::REQUEST, &[])?;
    let body = client.expect(status::SERVER_INFO)?;
    let info = wire(Cursor::new(&body).read_string())?;
    ensure(
        info.contains("\"protocol\":777"),
        format!("bad status JSON: {info}"),
    )?;
    ensure(
        info.contains("\"name\":\"26.3\""),
        format!("bad status JSON: {info}"),
    )?;
    client.send(status::PING, &123456789i64.to_be_bytes())?;
    let body = client.expect(status::PONG)?;
    ensure(
        wire(Cursor::new(&body).read_i64())? == 123456789,
        "pong did not echo the ping payload",
    )
}

fn handshake(port: u16, next_state: i32) -> Vec<u8> {
    handshake_version(port, next_state, PROTOCOL_VERSION)
}

fn handshake_version(port: u16, next_state: i32, version: i32) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_varint(version)
        .write_string("127.0.0.1")
        .write_u16(port)
        .write_varint(next_state);
    out.into_inner()
}

fn login_start(name: &str) -> Vec<u8> {
    // A deliberately wrong client UUID: offline mode must derive the identity
    // from the username instead of trusting this value.
    let mut out = Writer::new();
    out.write_string(name).write_bytes(&[0xaa; 16]);
    out.into_inner()
}

fn verify_login_success(body: &[u8], name: &str) -> Result<(), String> {
    let mut cursor = Cursor::new(body);
    let uuid = wire(cursor.read_uuid())?;
    let expected = offline_uuid(name);
    ensure(
        uuid == expected,
        format!(
            "expected offline UUID {}, got {}",
            hex(&expected),
            hex(&uuid)
        ),
    )?;
    ensure(
        wire(cursor.read_string())? == name,
        "login username mismatch",
    )?;
    ensure(
        wire(cursor.read_varint())? == 0,
        "unexpected profile properties",
    )?;
    let session = wire(cursor.read_uuid())?;
    ensure(session[6] & 0xf0 == 0x40, "session UUID is not version 4")?;
    ensure(session[8] & 0xc0 == 0x80, "session UUID has a bad variant")?;
    ensure(cursor.is_empty(), "trailing login success bytes")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn encryption_begin(client: &mut TestClient) -> Result<(Vec<u8>, Vec<u8>), String> {
    let body = client.expect(login::ENCRYPTION_BEGIN)?;
    let mut cursor = Cursor::new(&body);
    let _server_id = wire(cursor.read_string())?;
    let public_der = wire(cursor.read_byte_array())?;
    let token = wire(cursor.read_byte_array())?;
    let authenticate = wire(cursor.read_bool())?;
    ensure(!authenticate, "offline mode must not request Mojang auth")?;
    ensure(!token.is_empty(), "empty verify token")?;
    Ok((public_der, token))
}

fn encrypted_login(client: &mut TestClient) -> Result<(), String> {
    let (public_der, token) = encryption_begin(client)?;
    let secret = [0x5au8; 16];
    let mut response = Writer::new();
    response
        .write_byte_array(&encrypt_public_der(&public_der, &secret)?)
        .write_byte_array(&encrypt_public_der(&public_der, &token)?);
    // The response itself is sent in the clear; encryption starts afterwards.
    client.send(login::ENCRYPTION_BEGIN, response.as_slice())?;
    client.enable_encryption(&secret)
}

fn chat_body(message: &str) -> Vec<u8> {
    let mut out = Writer::new();
    out.write_string(message)
        .write_i64(0) // timestamp
        .write_i64(0) // salt
        .write_bool(false) // no signature
        .write_varint(0) // message count
        .write_bytes(&[0, 0, 0]) // acknowledged
        .write_u8(0); // checksum
    out.into_inner()
}

fn system_chat_text(body: &[u8]) -> Result<String, String> {
    let mut cursor = Cursor::new(body);
    let tag = wire(cursor.read_u8())?;
    ensure(tag == 8, format!("expected NBT string tag, got {tag}"))?;
    let length = wire(cursor.read_u16())? as usize;
    let bytes = wire(cursor.read_bytes(length))?;
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| error.to_string())
}

fn wait_for_system_chat(client: &mut TestClient, expected: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if Instant::now() >= deadline {
            return Err(format!("system chat `{expected}` was not received"));
        }
        let frame = client.read_frame()?;
        if frame.id == play::SYSTEM_CHAT && system_chat_text(&frame.body)? == expected {
            return Ok(());
        }
    }
}

/// Strictly validates the full initial play packet stream a vanilla client
/// receives after configuration. Any extra field, missing field or wrong
/// value fails the smoke test with the offending packet named.
fn validate_play_handshake(client: &mut TestClient, name: &str) -> Result<(), String> {
    let body = client.expect(play::SPAWN_POSITION)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_string())? == "minecraft:overworld",
        "unexpected spawn dimension",
    )?;
    wire(cursor.read_i64())?; // packed block position
    wire(cursor.read_f32())?;
    wire(cursor.read_f32())?;
    expect_empty(&cursor, "spawn_position")?;

    let body = client.expect(play::POSITION)?;
    let mut cursor = Cursor::new(&body);
    wire(cursor.read_varint())?; // teleport id
    for _ in 0..6 {
        wire(cursor.read_f64())?;
    }
    wire(cursor.read_f32())?;
    wire(cursor.read_f32())?;
    wire(cursor.read_u32())?; // relative flags
    expect_empty(&cursor, "position")?;

    let body = client.expect(play::UPDATE_HEALTH)?;
    let mut cursor = Cursor::new(&body);
    wire(cursor.read_f32())?;
    wire(cursor.read_varint())?;
    wire(cursor.read_f32())?;
    expect_empty(&cursor, "update_health")?;

    let body = client.expect(play::SET_TICKING_STATE)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_f32())? == 20.0,
        "server did not advertise 20 TPS",
    )?;
    ensure(!wire(cursor.read_bool())?, "server tick rate is frozen")?;
    expect_empty(&cursor, "set_ticking_state")?;

    let body = client.expect(play::PLAYERLIST_HEADER)?;
    let mut cursor = Cursor::new(&body);
    let _header = read_nbt(&mut cursor, &body, "playerlist header")?;
    let _footer = read_nbt(&mut cursor, &body, "playerlist footer")?;
    expect_empty(&cursor, "playerlist_header")?;

    let body = client.expect(play::SYSTEM_CHAT)?;
    let mut cursor = Cursor::new(&body);
    let _content = read_nbt(&mut cursor, &body, "system chat content")?;
    ensure(
        !wire(cursor.read_bool())?,
        "welcome chat was sent as an action-bar message",
    )?;
    expect_empty(&cursor, "system_chat")?;

    let body = client.expect(play::GAME_STATE_CHANGE)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_u8())? == 13,
        "unexpected level chunks load start event",
    )?;
    ensure(
        wire(cursor.read_f32())? == 0.0,
        "level chunks load start value must be zero",
    )?;
    expect_empty(&cursor, "game_state_change")?;

    let body = client.expect(play::UPDATE_VIEW_DISTANCE)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_varint())? == 8,
        "unexpected advertised view distance",
    )?;
    expect_empty(&cursor, "update_view_distance")?;

    let body = client.expect(play::UPDATE_VIEW_POSITION)?;
    let mut cursor = Cursor::new(&body);
    ensure(wire(cursor.read_varint())? == 0, "unexpected view chunk x")?;
    ensure(wire(cursor.read_varint())? == 0, "unexpected view chunk z")?;
    expect_empty(&cursor, "update_view_position")?;

    let body = client.expect(play::CHUNK_BATCH_START)?;
    ensure(body.is_empty(), "chunk_batch_start has a body")?;

    let body = client.expect(play::MAP_CHUNK)?;
    validate_map_chunk(&body, 0, 0)?;

    let body = client.expect(play::UPDATE_LIGHT)?;
    validate_update_light(&body, 0, 0)?;

    let body = client.expect(play::CHUNK_BATCH_FINISHED)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_varint())? == 1,
        "spawn chunk batch size is not 1",
    )?;
    expect_empty(&cursor, "chunk_batch_finished")?;

    let body = client.expect(play::PLAYER_INFO)?;
    validate_player_info(&body, name)?;

    // A vanilla client acknowledges the first batch and expects the server
    // to keep filling its view distance. Without this the client stays on
    // "Loading world..." forever even though play packets are flowing.
    let mut ack = Writer::new();
    ack.write_f32(8.0);
    client.send(play::CHUNK_BATCH_RECEIVED, &ack.into_inner())?;
    let body = client.expect(play::CHUNK_BATCH_START)?;
    ensure(body.is_empty(), "streamed chunk_batch_start has a body")?;
    let streamed_chunks = [
        (-1, -1),
        (-1, 0),
        (-1, 1),
        (0, -1),
        (0, 1),
        (1, -1),
        (1, 0),
        (1, 1),
    ];
    for &(chunk_x, chunk_z) in &streamed_chunks {
        let body = client.expect(play::MAP_CHUNK)?;
        validate_map_chunk(&body, chunk_x, chunk_z)?;
        let body = client.expect(play::UPDATE_LIGHT)?;
        validate_update_light(&body, chunk_x, chunk_z)?;
    }
    let body = client.expect(play::CHUNK_BATCH_FINISHED)?;
    let mut cursor = Cursor::new(&body);
    ensure(
        wire(cursor.read_varint())? == 8,
        "streamed chunk batch size is not 8",
    )?;
    expect_empty(&cursor, "streamed chunk_batch_finished")?;
    Ok(())
}

fn validate_map_chunk(body: &[u8], expected_x: i32, expected_z: i32) -> Result<(), String> {
    let mut cursor = Cursor::new(body);
    ensure(wire(cursor.read_i32())? == expected_x, "unexpected chunk x")?;
    ensure(wire(cursor.read_i32())? == expected_z, "unexpected chunk z")?;
    ensure(
        wire(cursor.read_varint())? == 2,
        "map_chunk is missing typed heightmaps",
    )?;
    for expected in [1, 4] {
        let mapper = wire(cursor.read_varint())?;
        ensure(
            mapper == expected,
            format!("expected heightmap mapper {expected}, got {mapper}"),
        )?;
        let longs = wire(cursor.read_varint())?;
        // 256 columns at 9 bits each; 1.21.5+ packs 7 per long with padding.
        ensure(
            longs == 37,
            format!("expected 37 heightmap longs, got {longs}"),
        )?;
        for _ in 0..longs {
            wire(cursor.read_i64())?;
        }
    }

    let data = read_byte_array(&mut cursor, "chunk data")?;
    let mut sections = Cursor::new(&data);
    for index in 0..24 {
        let label = format!("chunk section {index}");
        ensure(
            wire(sections.read_u16())? == 0,
            format!("{label} non-air count"),
        )?;
        ensure(
            wire(sections.read_u16())? == 0,
            format!("{label} fluid count"),
        )?;
        ensure(
            wire(sections.read_u8())? == 0,
            format!("{label} block palette"),
        )?;
        ensure(
            wire(sections.read_varint())? == 0,
            format!("{label} block id"),
        )?;
        ensure(
            wire(sections.read_u8())? == 0,
            format!("{label} biome palette"),
        )?;
        ensure(
            wire(sections.read_varint())? == 0,
            format!("{label} biome id"),
        )?;
    }
    expect_empty(&sections, "chunk data")?;

    ensure(
        wire(cursor.read_varint())? == 0,
        "map_chunk has unexpected block entities",
    )?;
    for label in [
        "sky light mask",
        "block light mask",
        "empty sky light mask",
        "empty block light mask",
    ] {
        ensure(
            read_light_bitset(&mut cursor, label)?.is_empty(),
            format!("map_chunk {label} is not empty"),
        )?;
    }
    for label in ["sky light arrays", "block light arrays"] {
        ensure(
            wire(cursor.read_varint())? == 0,
            format!("map_chunk {label} are not empty"),
        )?;
    }
    expect_empty(&cursor, "map_chunk")?;
    Ok(())
}

fn validate_update_light(body: &[u8], expected_x: i32, expected_z: i32) -> Result<(), String> {
    let mut cursor = Cursor::new(body);
    ensure(
        wire(cursor.read_varint())? == expected_x,
        "unexpected light chunk x",
    )?;
    ensure(
        wire(cursor.read_varint())? == expected_z,
        "unexpected light chunk z",
    )?;
    let sky_mask = read_light_bitset(&mut cursor, "sky light mask")?;
    let block_mask = read_light_bitset(&mut cursor, "block light mask")?;
    let empty_sky = read_light_bitset(&mut cursor, "empty sky light mask")?;
    let empty_block = read_light_bitset(&mut cursor, "empty block light mask")?;
    assert_section_bitset(&sky_mask, "update_light sky light mask")?;
    assert_section_bitset(&block_mask, "update_light block light mask")?;
    assert_empty_section_bitset(&empty_sky, "update_light empty sky light mask")?;
    assert_empty_section_bitset(&empty_block, "update_light empty block light mask")?;
    for label in ["sky light", "block light"] {
        let arrays = wire(cursor.read_varint())?;
        ensure(
            arrays == 24,
            format!("update_light {label} has {arrays} arrays"),
        )?;
        for index in 0..24 {
            let bytes = read_byte_array(&mut cursor, label)?;
            ensure(
                bytes.len() == 2048,
                format!(
                    "update_light {label} array {index} has {} bytes",
                    bytes.len()
                ),
            )?;
        }
    }
    expect_empty(&cursor, "update_light")?;
    Ok(())
}

fn validate_player_info(body: &[u8], name: &str) -> Result<(), String> {
    let mut cursor = Cursor::new(body);
    let action = wire(cursor.read_u8())?;
    ensure(
        action == 0x1d,
        format!("unexpected player info action mask 0x{action:02x}"),
    )?;
    ensure(
        wire(cursor.read_varint())? == 1,
        "player info entry count is not 1",
    )?;
    wire(cursor.read_uuid())?;
    ensure(
        wire(cursor.read_string())? == name,
        "unexpected player info name",
    )?;
    ensure(
        wire(cursor.read_varint())? == 0,
        "unexpected player info properties",
    )?;
    ensure(
        wire(cursor.read_varint())? == 0,
        "unexpected player info gamemode",
    )?;
    ensure(
        wire(cursor.read_varint())? == 1,
        "player is not listed in tab list",
    )?;
    ensure(
        wire(cursor.read_varint())? == 0,
        "unexpected player info latency",
    )?;
    expect_empty(&cursor, "player_info")?;
    Ok(())
}

/// Verifies the update-tags packet the vanilla client requires before it will
/// accept Finish Configuration.
fn validate_config_tags(body: &[u8]) -> Result<(), String> {
    let mut cursor = Cursor::new(body);
    let groups = wire(cursor.read_varint())?;
    ensure(
        groups >= 12,
        format!("expected at least 12 tagged registries, got {groups}"),
    )?;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..groups {
        let registry = wire(cursor.read_string())?;
        let count = wire(cursor.read_varint())?;
        ensure(count > 0, format!("tagged registry {registry} has no tags"))?;
        for _ in 0..count {
            let tag = wire(cursor.read_string())?;
            let entries = wire(cursor.read_varint())?;
            ensure(
                entries == 0,
                format!("tag {tag} unexpectedly has {entries} entries"),
            )?;
            seen.insert((registry.to_owned(), tag.to_owned()));
        }
    }
    expect_empty(&cursor, "update_tags")?;

    const REQUIRED: &[(&str, &[&str])] = &[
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
                "minecraft:bypasses_invulnerability",
                "minecraft:bypasses_shield",
                "minecraft:burn_from_stepping",
                "minecraft:is_explosion",
                "minecraft:is_fall",
                "minecraft:is_fire",
                "minecraft:is_projectile",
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
        (
            "minecraft:block",
            &[
                "minecraft:blocks_wind_charge_explosions",
                "minecraft:infiniburn_end",
                "minecraft:infiniburn_nether",
                "minecraft:infiniburn_overworld",
                "minecraft:lightning_rods",
                "minecraft:soul_speed_blocks",
            ],
        ),
        (
            "minecraft:dialog",
            &[
                "minecraft:pause_screen_additions",
                "minecraft:quick_actions",
            ],
        ),
        (
            "minecraft:enchantment",
            &[
                "minecraft:exclusive_set/damage",
                "minecraft:exclusive_set/riptide",
            ],
        ),
        (
            "minecraft:entity_type",
            &[
                "minecraft:arrows",
                "minecraft:sensitive_to_bane_of_arthropods",
                "minecraft:sensitive_to_impaling",
                "minecraft:sensitive_to_smite",
            ],
        ),
        (
            "minecraft:item",
            &[
                "minecraft:enchantable/armor",
                "minecraft:enchantable/bow",
                "minecraft:enchantable/crossbow",
                "minecraft:enchantable/melee_weapon",
                "minecraft:sulfur_cube_archetype/bouncy",
                "minecraft:sulfur_cube_archetype/sticky",
            ],
        ),
        (
            "minecraft:timeline",
            &[
                "minecraft:in_end",
                "minecraft:in_nether",
                "minecraft:in_overworld",
            ],
        ),
    ];
    for (registry, tags) in REQUIRED {
        for tag in *tags {
            ensure(
                seen.contains(&((*registry).to_owned(), (*tag).to_owned())),
                format!("missing required tag {registry}:{tag}"),
            )?;
        }
    }
    Ok(())
}

fn finish_login_and_play(
    client: &mut TestClient,
    name: &str,
    expect_compression: bool,
) -> Result<(), String> {
    client.send(login::ACKNOWLEDGED, &[])?;
    let mut registry_ids = Vec::new();
    let mut compressed_registries = 0usize;
    let mut flags = false;
    let mut packs = false;
    let mut answered_packs = false;
    let mut tags = false;
    loop {
        let frame = client.read_frame()?;
        match frame.id {
            config::REGISTRY_DATA => {
                let mut cursor = Cursor::new(&frame.body);
                let registry = wire(cursor.read_string())?;
                registry_ids.push(registry);
                if frame.compressed {
                    compressed_registries += 1;
                }
            }
            config::FEATURE_FLAGS => flags = true,
            config::KNOWN_PACKS => {
                packs = true;
                // The vanilla server waits for this answer before it sends
                // registries, tags and Finish Configuration.
                client.send(config::SELECT_KNOWN_PACKS, &[])?;
                answered_packs = true;
            }
            config::TAGS => {
                validate_config_tags(&frame.body)?;
                tags = true;
            }
            config::FINISH => break,
            other => return Err(format!("unexpected configuration packet 0x{other:02x}")),
        }
    }
    ensure(
        registry_ids.len() == REGISTRY_COUNT && flags && packs && answered_packs && tags,
        format!(
            "expected {REGISTRY_COUNT} registries, flags, packs, pack answer and tags; got {}/{flags}/{packs}/{answered_packs}/{tags}",
            registry_ids.len()
        ),
    )?;
    let expected_registry_ids: Vec<String> = registries()
        .iter()
        .map(|registry| registry.id.to_owned())
        .collect();
    ensure(
        registry_ids == expected_registry_ids,
        format!("registry ids or order differ from vanilla: {registry_ids:?}"),
    )?;
    if expect_compression {
        ensure(
            compressed_registries > 0,
            "registry frames should be zlib-compressed at threshold 256",
        )?;
    }

    // Vanilla sends its brand during configuration. Sending the same packet
    // here proves the server no longer disconnects a client for 0x02.
    let mut brand = Writer::new();
    brand
        .write_string("minecraft:brand")
        .write_bytes(b"vanilla");
    client.send(CONFIG_CUSTOM_PAYLOAD, &brand.into_inner())?;
    client.send(config::FINISH, &[])?;
    let body = client.expect(play::LOGIN)?;
    let mut login = Cursor::new(&body);
    ensure(wire(login.read_i32())? > 0, "invalid entity id")?;
    ensure(!wire(login.read_bool())?, "server reported hardcore mode")?;
    let worlds = wire(login.read_varint())?;
    ensure(worlds == 3, format!("unexpected world count: {worlds}"))?;
    for _ in 0..worlds {
        wire(login.read_string())?;
    }
    wire(login.read_varint())?; // max players
    wire(login.read_varint())?; // view distance
    wire(login.read_varint())?; // simulation distance
    wire(login.read_bool())?; // reduced debug info
    wire(login.read_bool())?; // enable respawn screen
    wire(login.read_bool())?; // do limited crafting
    wire(login.read_varint())?; // spawn dimension id
    ensure(
        wire(login.read_string())? == "minecraft:overworld",
        "unexpected spawn dimension name",
    )?;
    wire(login.read_i64())?; // hashed seed
    ensure(wire(login.read_i8())? == 0, "unexpected game mode")?;
    wire(login.read_u8())?; // previous game mode
    wire(login.read_bool())?; // debug world
    wire(login.read_bool())?; // flat world
    ensure(!wire(login.read_bool())?, "unexpected death location")?;
    wire(login.read_varint())?; // portal cooldown
    wire(login.read_varint())?; // sea level
    wire(login.read_bool())?; // online mode
    wire(login.read_bool())?; // enforces secure chat
    expect_empty(&login, "login")?;

    validate_play_handshake(client, name)?;

    // Long enough that the 256-byte threshold compresses the client's frame,
    // proving the server accepts compressed serverbound packets after login.
    let message = format!("hello from {name} Rust smoke test {}", "x".repeat(320));
    let expected: String = format!("<{name}> {message}")
        .chars()
        .take(MAX_CHAT_CHARS)
        .collect();
    let before = client.compressed_sent;
    client.send(play::CHAT_MESSAGE, &chat_body(&message))?;
    if expect_compression {
        ensure(
            client.compressed_sent > before,
            "serverbound chat frame was not compressed",
        )?;
    }

    wait_for_system_chat(client, &expected)?;

    // Slash commands use the same dispatcher as console input, but replies go
    // back to the player through the private system-chat sink.
    client.send(play::CHAT_MESSAGE, &chat_body("/helloplugin"))?;
    let command_reply = format!("hello-plugin command handled for {name}");
    wait_for_system_chat(client, &command_reply)?;

    if expect_compression {
        ensure(
            client.compressed_received > 0,
            "no compressed clientbound frames were received",
        )?;
    }
    Ok(())
}

fn test_login(client: &mut TestClient, scenario: &Scenario) -> Result<(), String> {
    client.send(login::START, &login_start(scenario.username))?;
    if scenario.encryption {
        encrypted_login(client)?;
    }
    if scenario.expect_compression() {
        let body = client.expect(login::COMPRESS)?;
        let threshold = wire(Cursor::new(&body).read_varint())?;
        ensure(
            threshold == scenario.threshold,
            format!(
                "Set Compression advertised {threshold}, expected {}",
                scenario.threshold
            ),
        )?;
        client.set_compression(threshold);
    }
    let body = client.expect(login::SUCCESS)?;
    verify_login_success(&body, scenario.username)?;
    finish_login_and_play(client, scenario.username, scenario.expect_compression())
}

fn run_scenario(binary: &Path, plugins: &[PathBuf], scenario: &Scenario) -> Result<(), String> {
    let directory = env::temp_dir().join(format!(
        "axion-smoke-{}-{}",
        std::process::id(),
        scenario.name
    ));
    if directory.exists() {
        fs::remove_dir_all(&directory).map_err(|e| e.to_string())?;
    }
    let plugin_dir = directory.join("plugins");
    fs::create_dir_all(&plugin_dir).map_err(|e| e.to_string())?;
    for plugin in plugins {
        let name = plugin.file_name().ok_or("plugin has no file name")?;
        fs::copy(plugin, plugin_dir.join(name)).map_err(|e| e.to_string())?;
    }
    let config = directory.join("server.toml");
    fs::write(
        &config,
        format!(
            "config-version = 1\n\
             port = {}\n\
             motd = \"Axion Rust smoke test\"\n\
             plugins-dir = \"plugins\"\n\
             online-mode = false\n\
             encryption = {}\n\
             compression-threshold = {}\n\
             spawn-chunk-radius = 0\n\
             autosave-ticks = 0\n\
             audit-log = false\n\
             debug-mode = true\n",
            scenario.port, scenario.encryption, scenario.threshold
        ),
    )
    .map_err(|e| e.to_string())?;
    fs::write(
        directory.join("permissions.json"),
        r#"{"version":1,"default":["axion.command.health","axion.command.help","axion.command.list","axion.command.tps","axion.command.helloplugin"]}"#,
    )
    .map_err(|e| e.to_string())?;

    wait_for_free_port(scenario.port)?;
    let mut server = Command::new(binary)
        .arg("--config")
        .arg(&config)
        .current_dir(&directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", binary.display()))?;

    {
        let stdin = server.stdin.as_mut().ok_or("server stdin was not piped")?;
        writeln!(stdin, "helloplugin console smoke").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
    }

    let tests = (|| {
        let mut status_client = TestClient::connect(scenario.port, &mut server)?;
        test_status(&mut status_client, scenario.port)?;
        drop(status_client);

        let mut client = TestClient::connect(scenario.port, &mut server)?;
        client.send(0x00, &handshake(scenario.port, 2))?;
        test_login(&mut client, scenario)
    })();

    let log = stop_server(server)?;
    let _ = fs::remove_dir_all(&directory);
    if let Err(error) = tests {
        return Err(format!(
            "{} scenario failed: {error}\n--- server log ---\n{log}",
            scenario.name
        ));
    }

    for needle in [
        "loaded plugin hello-plugin".to_owned(),
        "loaded plugin event-plugin".to_owned(),
        "hello-plugin command handled on console".to_owned(),
        format!("event-plugin saw join: {}", scenario.username),
        format!("listening on 0.0.0.0:{}", scenario.port),
        "direction=C->S".to_owned(),
        "direction=S->C".to_owned(),
    ] {
        ensure(
            log.contains(&needle),
            format!("server log is missing `{needle}`:\n{log}"),
        )?;
    }
    if scenario.encryption {
        ensure(
            log.contains("<redacted>"),
            format!("encrypted scenario did not redact secrets:\n{log}"),
        )?;
    }
    println!("{} scenario OK", scenario.name);
    Ok(())
}

fn expect_login_disconnect(client: &mut TestClient, reason: &str) -> Result<(), String> {
    let body = client.expect(login::DISCONNECT)?;
    let json = wire(Cursor::new(&body).read_string())?;
    ensure(
        json.contains(reason),
        format!("unexpected disconnect reason: {json} (wanted `{reason}`)"),
    )
}

fn test_handshake_protocol_rejection(client: &mut TestClient, port: u16) -> Result<(), String> {
    client.send(0x00, &handshake_version(port, 2, PROTOCOL_VERSION + 1))?;
    expect_login_disconnect(client, "unsupported protocol 778")?;
    client.expect_eof()
}

fn test_bad_login_state(client: &mut TestClient, port: u16) -> Result<(), String> {
    client.send(0x00, &handshake(port, 2))?;
    // 0x7f is not a serverbound login packet in 26.3.
    client.send(0x7f, &[])?;
    expect_login_disconnect(client, "unexpected login packet 0x7f")?;
    client.expect_eof()
}

fn test_malformed_encryption_response(port: u16, server: &mut Child) -> Result<(), String> {
    let username = "MalformedCrypto";
    let secret = [0x5au8; 16];
    for attempt in 0..2 {
        let mut client = TestClient::connect(port, server)?;
        client.send(0x00, &handshake(port, 2))?;
        client.send(login::START, &login_start(username))?;
        let (public_der, _token) = encryption_begin(&mut client)?;

        let mut response = Writer::new();
        response.write_byte_array(&encrypt_public_der(&public_der, &secret)?);
        if attempt == 1 {
            // A well-formed body with a token that does not match the one the
            // server sent in Encryption Begin.
            response.write_byte_array(&encrypt_public_der(&public_der, &[0x11u8; 4])?);
        }
        client.send(login::ENCRYPTION_BEGIN, response.as_slice())?;
        expect_login_disconnect(
            &mut client,
            if attempt == 0 {
                "invalid encryption response"
            } else {
                "invalid verify token"
            },
        )?;
        client.expect_eof()?;
    }
    Ok(())
}

fn run_disconnect_case(binary: &Path, scenario: DisconnectScenario) -> Result<(), String> {
    let directory = env::temp_dir().join(format!(
        "axion-smoke-disconnect-{}-{}",
        std::process::id(),
        scenario.name
    ));
    if directory.exists() {
        fs::remove_dir_all(&directory).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let config = directory.join("server.toml");
    fs::write(
        &config,
        format!(
            "config-version = 1\n\
             port = {}\n\
             motd = \"Axion disconnect smoke test\"\n\
             plugins-dir = \"plugins\"\n\
             online-mode = false\n\
             encryption = {}\n\
             compression-threshold = -1\n\
             spawn-chunk-radius = 0\n\
             autosave-ticks = 0\n\
             audit-log = false\n",
            scenario.port, scenario.encryption
        ),
    )
    .map_err(|e| e.to_string())?;

    wait_for_free_port(scenario.port)?;
    let mut server = Command::new(binary)
        .arg("--config")
        .arg(&config)
        .current_dir(&directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", binary.display()))?;

    let tests = (|| match scenario.kind {
        DisconnectKind::HandshakeProtocol => {
            let mut client = TestClient::connect(scenario.port, &mut server)?;
            test_handshake_protocol_rejection(&mut client, scenario.port)
        }
        DisconnectKind::BadLoginState => {
            let mut client = TestClient::connect(scenario.port, &mut server)?;
            test_bad_login_state(&mut client, scenario.port)
        }
        DisconnectKind::MalformedEncryptionResponse => {
            test_malformed_encryption_response(scenario.port, &mut server)
        }
    })();

    let log = stop_server(server)?;
    let _ = fs::remove_dir_all(&directory);
    if let Err(error) = tests {
        return Err(format!(
            "{} disconnect scenario failed: {error}\n--- server log ---\n{log}",
            scenario.name
        ));
    }
    for needle in scenario.expected_logs {
        ensure(
            log.contains(needle),
            format!("server log is missing `{needle}`:\n{log}"),
        )?;
    }
    println!("{} disconnect scenario OK", scenario.name);
    Ok(())
}

fn run() -> Result<(), String> {
    let root = workspace_root();
    let binary = root.join("target/release/axion");
    let plugins: Vec<PathBuf> = PLUGIN_NAMES
        .iter()
        .map(|name| root.join("target/release").join(name))
        .collect();
    for path in std::iter::once(&binary).chain(plugins.iter()) {
        ensure(
            path.is_file(),
            format!(
                "missing {}; run `cargo build --release --workspace` first",
                path.display()
            ),
        )?;
    }

    let scenarios = [
        Scenario {
            name: "uncompressed",
            port: BASE_PORT,
            encryption: false,
            threshold: -1,
            username: "SmokeTest",
        },
        Scenario {
            name: "compressed",
            port: BASE_PORT + 1,
            encryption: false,
            threshold: COMPRESSION_THRESHOLD,
            username: "CompressedTest",
        },
        Scenario {
            name: "encrypted-compressed",
            port: BASE_PORT + 2,
            encryption: true,
            threshold: COMPRESSION_THRESHOLD,
            username: "EncryptedTest",
        },
    ];
    for scenario in &scenarios {
        run_scenario(&binary, &plugins, scenario)?;
    }

    let disconnects = [
        DisconnectScenario {
            name: "protocol-rejected",
            port: DISCONNECT_BASE_PORT,
            encryption: false,
            kind: DisconnectKind::HandshakeProtocol,
            expected_logs: &["unsupported protocol 778 (expected 777)"],
        },
        DisconnectScenario {
            name: "bad-login-state",
            port: DISCONNECT_BASE_PORT + 1,
            encryption: false,
            kind: DisconnectKind::BadLoginState,
            expected_logs: &["unexpected login packet 0x7f"],
        },
        DisconnectScenario {
            name: "malformed-encryption-response",
            port: DISCONNECT_BASE_PORT + 2,
            encryption: true,
            kind: DisconnectKind::MalformedEncryptionResponse,
            expected_logs: &["invalid encryption response", "invalid verify token"],
        },
    ];
    for scenario in disconnects {
        run_disconnect_case(&binary, scenario)?;
    }
    println!("all Rust smoke tests passed");
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("smoke_test: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
