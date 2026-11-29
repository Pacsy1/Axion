//! Local player-data persistence for Axion.
//!
//! Records are hand-encoded with `axion-protocol::Writer`/`Cursor`, protected by
//! a magic header, format version, payload length and CRC-32, and committed with
//! [`crate::config::atomic_write`]. The data root is resolved through
//! [`ServerConfig::resolve_data_path`] so no mutable file can escape it.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use axion_protocol::{Cursor, Writer};

use crate::config::atomic_write;
use crate::player::{GameMode, ItemStack, PlayerInventory, TOTAL_SLOTS};
use crate::state::Connection;
use crate::ServerConfig;

/// Magic prefix of a player-data file.
pub const PLAYER_MAGIC: &[u8; 8] = b"AXIONPLR";
/// Version of the hand-encoded player record layout.
pub const PLAYER_FORMAT_VERSION: u32 = 1;
/// Directory inside the data root that holds player records.
pub const PLAYERS_DIR: &str = "players";

const HEADER_LEN: usize = 8 + 4 + 4 + 4;
const MAX_PLAYER_FILE_LEN: usize = 4 * 1024 * 1024;
const MAX_COMPONENTS_LEN: usize = 64 * 1024;
const MAX_STATS: usize = 1024;

/// One authoritative player snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerRecord {
    /// Last known user name.
    pub username: String,
    /// 16-byte big-endian UUID.
    pub uuid: [u8; 16],
    /// Namespaced dimension key.
    pub dimension: String,
    /// Last validated `(x, y, z, yaw, pitch)`.
    pub position: (f64, f64, f64, f32, f32),
    /// Health in `0.0..=20.0`.
    pub health: f32,
    /// Food level in `0..=20`.
    pub food: i32,
    /// Saturation level.
    pub saturation: f32,
    /// Current gamemode.
    pub gamemode: GameMode,
    /// Inventory snapshot.
    pub inventory: PlayerInventory,
    /// Sorted statistic counters.
    pub stats: Vec<(String, i64)>,
    /// Server tick when this snapshot was taken.
    pub last_seen_tick: i64,
}

impl PlayerRecord {
    /// Encodes a versioned, CRC-protected byte buffer.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut payload = Writer::with_capacity(256);
        payload.write_string(&self.username);
        payload.write_uuid(&self.uuid);
        payload.write_string(&self.dimension);
        payload.write_f64(self.position.0);
        payload.write_f64(self.position.1);
        payload.write_f64(self.position.2);
        payload.write_f32(self.position.3);
        payload.write_f32(self.position.4);
        payload.write_f32(self.health);
        payload.write_i32(self.food);
        payload.write_f32(self.saturation);
        payload.write_u8(gamemode_byte(self.gamemode));
        payload.write_varuint(self.inventory.slots().len() as u32);
        for stack in self.inventory.slots() {
            payload.write_i32(stack.item_id);
            payload.write_u8(stack.count);
            payload.write_option(stack.components.clone(), |writer, bytes| {
                writer.write_byte_array(&bytes)
            });
        }
        payload.write_varuint(self.stats.len() as u32);
        for (name, value) in &self.stats {
            payload.write_string(name);
            payload.write_i64(*value);
        }
        payload.write_i64(self.last_seen_tick);

        let bytes = payload.as_slice();
        let mut out = Writer::with_capacity(HEADER_LEN + bytes.len());
        out.write_bytes(PLAYER_MAGIC);
        out.write_u32(PLAYER_FORMAT_VERSION);
        out.write_u32(bytes.len() as u32);
        out.write_u32(crc32(bytes));
        out.write_bytes(bytes);
        Ok(out.into_inner())
    }

    /// Decodes and validates a player record, rejecting any trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < HEADER_LEN {
            return Err("player file is truncated".to_owned());
        }
        if &bytes[..8] != PLAYER_MAGIC {
            return Err("player file has an invalid magic header".to_owned());
        }
        let mut header = Cursor::new(&bytes[8..HEADER_LEN]);
        let version = header
            .read_u32()
            .map_err(|error| format!("player file header: {error}"))?;
        if version != PLAYER_FORMAT_VERSION {
            return Err(format!(
                "player file version {version} is not supported (expected {PLAYER_FORMAT_VERSION})"
            ));
        }
        let payload_len = header
            .read_u32()
            .map_err(|error| format!("player file header: {error}"))?
            as usize;
        if payload_len > MAX_PLAYER_FILE_LEN {
            return Err(format!(
                "player file payload {payload_len} exceeds {MAX_PLAYER_FILE_LEN} bytes"
            ));
        }
        let expected_crc = header
            .read_u32()
            .map_err(|error| format!("player file header: {error}"))?;
        if bytes.len() != HEADER_LEN + payload_len {
            return Err("player file length does not match its header".to_owned());
        }
        let payload = &bytes[HEADER_LEN..];
        if crc32(payload) != expected_crc {
            return Err("player file CRC-32 mismatch".to_owned());
        }

        let mut cursor = Cursor::new(payload);
        let username = cursor
            .read_string()
            .map_err(|error| format!("player username: {error}"))?;
        let uuid = cursor
            .read_uuid()
            .map_err(|error| format!("player uuid: {error}"))?;
        let dimension = cursor
            .read_string()
            .map_err(|error| format!("player dimension: {error}"))?;
        let position = (
            read_f64(&mut cursor, "x")?,
            read_f64(&mut cursor, "y")?,
            read_f64(&mut cursor, "z")?,
            read_f32(&mut cursor, "yaw")?,
            read_f32(&mut cursor, "pitch")?,
        );
        let health = read_f32(&mut cursor, "health")?;
        let food = cursor
            .read_i32()
            .map_err(|error| format!("player food: {error}"))?;
        let saturation = read_f32(&mut cursor, "saturation")?;
        let gamemode = decode_gamemode(
            cursor
                .read_u8()
                .map_err(|error| format!("player gamemode: {error}"))?,
        )?;

        let slot_count = read_count(&mut cursor, "slot")?;
        if slot_count != TOTAL_SLOTS {
            return Err(format!(
                "player file has {slot_count} slots (expected {TOTAL_SLOTS})"
            ));
        }
        let mut slots = Vec::with_capacity(TOTAL_SLOTS);
        for index in 0..TOTAL_SLOTS {
            let item_id = cursor
                .read_i32()
                .map_err(|error| format!("slot {index} item id: {error}"))?;
            let count = cursor
                .read_u8()
                .map_err(|error| format!("slot {index} count: {error}"))?;
            let components = cursor
                .read_option(|reader| reader.read_byte_array())
                .map_err(|error| format!("slot {index} components: {error}"))?;
            if let Some(bytes) = &components {
                if bytes.len() > MAX_COMPONENTS_LEN {
                    return Err(format!("slot {index} components are too large"));
                }
            }
            slots.push(ItemStack {
                item_id,
                count,
                components,
            });
        }

        let stat_count = read_count(&mut cursor, "stat")?;
        if stat_count > MAX_STATS {
            return Err("player file has too many stats".to_owned());
        }
        let mut stats = Vec::with_capacity(stat_count);
        for index in 0..stat_count {
            let name = cursor
                .read_string()
                .map_err(|error| format!("stat {index} name: {error}"))?;
            let value = cursor
                .read_i64()
                .map_err(|error| format!("stat {index} value: {error}"))?;
            stats.push((name, value));
        }
        let last_seen_tick = cursor
            .read_i64()
            .map_err(|error| format!("player last-seen tick: {error}"))?;
        if !cursor.read_rest().is_empty() {
            return Err("player file has trailing bytes".to_owned());
        }

        let mut inventory = PlayerInventory::default();
        for (index, stack) in slots.into_iter().enumerate() {
            inventory
                .set(index, stack)
                .map_err(|error| format!("slot {index}: {error}"))?;
        }
        let record = Self {
            username,
            uuid,
            dimension,
            position,
            health,
            food,
            saturation,
            gamemode,
            inventory,
            stats,
            last_seen_tick,
        };
        record.validate()?;
        Ok(record)
    }

    /// Rejects impossible values before encoding or after decoding.
    pub fn validate(&self) -> Result<(), String> {
        if self.username.is_empty() || self.username.len() > 64 {
            return Err("player name must be 1..=64 bytes".to_owned());
        }
        if self.username.chars().any(|ch| ch.is_control()) {
            return Err("player name contains control characters".to_owned());
        }
        if self.dimension.is_empty() || self.dimension.len() > 128 {
            return Err("player dimension must be 1..=128 bytes".to_owned());
        }
        if !is_finite_position((self.position.0, self.position.1, self.position.2)) {
            return Err("player position must be finite".to_owned());
        }
        if !(-180.0..=180.0).contains(&self.position.3)
            || !(-90.0..=90.0).contains(&self.position.4)
        {
            return Err("player yaw/pitch is out of range".to_owned());
        }
        if !self.health.is_finite() || !(0.0..=20.0).contains(&self.health) {
            return Err("player health is out of range".to_owned());
        }
        if !(0..=20).contains(&self.food) {
            return Err("player food is out of range".to_owned());
        }
        if !self.saturation.is_finite() || !(0.0..=10.0).contains(&self.saturation) {
            return Err("player saturation is out of range".to_owned());
        }
        if self.last_seen_tick < 0 {
            return Err("player last-seen tick cannot be negative".to_owned());
        }
        if self.stats.len() > MAX_STATS {
            return Err("player has too many stats".to_owned());
        }
        self.inventory.validate()?;
        Ok(())
    }
}

/// CRC-32 (IEEE 802.3) used to detect corrupt player files.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Lowercase hex file stem for a UUID.
pub fn uuid_file_name(uuid: &[u8; 16]) -> String {
    let mut name = String::with_capacity(32);
    for byte in uuid {
        name.push_str(&format!("{byte:02x}"));
    }
    name
}

/// Path of the player record inside the data root.
pub fn player_path(root: &Path, uuid: &[u8; 16]) -> PathBuf {
    root.join(PLAYERS_DIR)
        .join(format!("{}.bin", uuid_file_name(uuid)))
}

/// Atomically writes a player record with mode `0600` on Unix.
pub fn save_player(root: &Path, record: &PlayerRecord) -> Result<(), String> {
    let bytes = record.encode()?;
    atomic_write(&player_path(root, &record.uuid), &bytes)
        .map_err(|error| format!("could not save player {}: {error}", record.username))
}

/// Loads a player record, returning `None` when no file exists.
///
/// A corrupt or version-mismatched file is returned as an error so callers can
/// quarantine it without affecting other players.
pub fn load_player(root: &Path, uuid: &[u8; 16]) -> Result<Option<PlayerRecord>, String> {
    let path = player_path(root, uuid);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect {}: {error}", path.display())),
    };
    if metadata.len() as usize > MAX_PLAYER_FILE_LEN {
        return Err(format!("player file {} is too large", path.display()));
    }
    let bytes =
        fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    PlayerRecord::decode(&bytes).map(Some)
}

/// Creates the mutable data tree under the configured data root.
///
/// Every directory is checked for symlinks before creation and created with
/// mode `0700` on Unix. The vendored `data/26.3/` tree is never touched.
pub fn prepare_data_paths(config: &ServerConfig) -> Result<(), String> {
    if config.data_root.is_absolute()
        || config
            .data_root
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("data-root must be relative and must not contain `..`".to_owned());
    }
    if is_symlink(&config.data_root) {
        return Err(format!(
            "data root {} is a symlink",
            config.data_root.display()
        ));
    }
    for name in ["world", PLAYERS_DIR, "plugins", "logs", "backups"] {
        let relative = Path::new(name);
        config.resolve_data_path(relative)?;
        reject_symlinks(&config.data_root, relative)?;
        ensure_directory(&config.data_root.join(relative))?;
    }
    Ok(())
}

/// In-memory cache of player snapshots keyed by UUID.
#[derive(Debug, Default)]
pub struct PlayerStore {
    root: PathBuf,
    records: Mutex<HashMap<[u8; 16], PlayerRecord>>,
}

impl PlayerStore {
    /// Creates a store rooted at `root`.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            records: Mutex::new(HashMap::new()),
        }
    }

    /// Saves a snapshot to disk and caches it.
    pub fn save(&self, record: PlayerRecord) -> Result<(), String> {
        save_player(&self.root, &record)?;
        self.records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(record.uuid, record);
        Ok(())
    }

    /// Loads and caches a snapshot by UUID.
    pub fn load(&self, uuid: &[u8; 16]) -> Result<Option<PlayerRecord>, String> {
        if let Some(record) = load_player(&self.root, uuid)? {
            self.records
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(*uuid, record.clone());
            return Ok(Some(record));
        }
        Ok(self
            .records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(uuid)
            .cloned())
    }

    /// Writes all cached snapshots, returning the number saved.
    pub fn flush(&self) -> Result<usize, String> {
        let records = self
            .records
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut errors = Vec::new();
        let mut saved = 0;
        for record in records.values() {
            match save_player(&self.root, record) {
                Ok(()) => saved += 1,
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            Ok(saved)
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Builds a snapshot from the currently wired connection state.
///
/// Health, gamemode and inventory are baseline values until `Connection` owns
/// the full gameplay state from §7.
pub fn record_from_connection(connection: &Connection, tick: u64) -> Option<PlayerRecord> {
    let profile = connection.profile()?;
    let (x, y, z, yaw, pitch) = connection.position();
    Some(PlayerRecord {
        username: profile.username,
        uuid: profile.uuid,
        dimension: "minecraft:overworld".to_owned(),
        position: (x, y, z, yaw, pitch),
        health: 20.0,
        food: 20,
        saturation: 5.0,
        gamemode: GameMode::Survival,
        inventory: PlayerInventory::default(),
        stats: Vec::new(),
        last_seen_tick: tick as i64,
    })
}

fn read_count(cursor: &mut Cursor<'_>, name: &str) -> Result<usize, String> {
    let count = cursor
        .read_varint()
        .map_err(|error| format!("player {name} count: {error}"))?;
    if count < 0 {
        return Err(format!("player {name} count cannot be negative"));
    }
    Ok(count as usize)
}

fn read_f64(cursor: &mut Cursor<'_>, name: &str) -> Result<f64, String> {
    let value = cursor
        .read_f64()
        .map_err(|error| format!("player {name}: {error}"))?;
    if !value.is_finite() {
        return Err(format!("player {name} is not finite"));
    }
    Ok(value)
}

fn read_f32(cursor: &mut Cursor<'_>, name: &str) -> Result<f32, String> {
    let value = cursor
        .read_f32()
        .map_err(|error| format!("player {name}: {error}"))?;
    if !value.is_finite() {
        return Err(format!("player {name} is not finite"));
    }
    Ok(value)
}

fn is_finite_position(position: (f64, f64, f64)) -> bool {
    crate::player::is_finite_position(position)
}

fn gamemode_byte(mode: GameMode) -> u8 {
    match mode {
        GameMode::Survival => 0,
        GameMode::Creative => 1,
        GameMode::Adventure => 2,
        GameMode::Spectator => 3,
    }
}

fn decode_gamemode(byte: u8) -> Result<GameMode, String> {
    match byte {
        0 => Ok(GameMode::Survival),
        1 => Ok(GameMode::Creative),
        2 => Ok(GameMode::Adventure),
        3 => Ok(GameMode::Spectator),
        other => Err(format!("unknown gamemode byte {other}")),
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn reject_symlinks(root: &Path, relative: &Path) -> Result<(), String> {
    let mut prefix = PathBuf::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => {
                prefix.push(name);
                let path = root.join(&prefix);
                if is_symlink(&path) {
                    return Err(format!("data path {} is a symlink", path.display()));
                }
            }
            Component::CurDir => {}
            other => {
                return Err(format!(
                    "unsupported path component in {}",
                    relative.display().to_string() + "/" + &other.as_os_str().to_string_lossy()
                ))
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn apply_directory_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("could not set mode on {}: {error}", path.display()))
}

#[cfg(not(unix))]
fn apply_directory_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn ensure_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!("data path {} is a symlink", path.display()));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(format!("data path {} is not a directory", path.display()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|error| format!("could not create {}: {error}", path.display()))?;
        }
        Err(error) => {
            return Err(format!("could not inspect {}: {error}", path.display()));
        }
    }
    apply_directory_mode(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::ItemStack;

    fn fixture(tick: i64) -> PlayerRecord {
        let mut record = PlayerRecord {
            username: "Notch".to_owned(),
            uuid: [
                0xf8, 0x4c, 0x6a, 0x79, 0x57, 0x95, 0x46, 0x18, 0xb8, 0xa5, 0xc6, 0xf8, 0x38, 0xb1,
                0xf0, 0xd8,
            ],
            dimension: "minecraft:overworld".to_owned(),
            position: (0.5, 64.0, -12.25, -170.0, -30.0),
            health: 17.5,
            food: 14,
            saturation: 3.5,
            gamemode: GameMode::Creative,
            inventory: PlayerInventory::default(),
            stats: vec![
                ("minecraft:walked".to_owned(), 1234),
                ("minecraft:jumps".to_owned(), 7),
            ],
            last_seen_tick: tick,
        };
        record.inventory.set(0, ItemStack::new(1, 12)).unwrap();
        let mut components = record.inventory.get(0).unwrap().clone();
        components.components = Some(vec![1, 2, 3, 4]);
        record.inventory.set(0, components).unwrap();
        record
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn player_record_roundtrips_all_fields() {
        let record = fixture(4321);
        let bytes = record.encode().unwrap();
        let decoded = PlayerRecord::decode(&bytes).unwrap();
        assert_eq!(decoded, record);
        assert_eq!(
            uuid_file_name(&record.uuid),
            "f84c6a7957954618b8a5c6f838b1f0d8"
        );
    }

    #[test]
    fn corrupted_player_files_are_rejected() {
        let bytes = fixture(1).encode().unwrap();
        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(PlayerRecord::decode(&truncated).is_err());

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xff;
        assert!(PlayerRecord::decode(&bad_magic).is_err());

        let mut bad_version = bytes.clone();
        bad_version[8] ^= 0xff;
        assert!(PlayerRecord::decode(&bad_version).is_err());

        let mut bad_crc = bytes.clone();
        let crc_index = 8 + 4 + 4;
        bad_crc[crc_index] ^= 0x01;
        assert!(PlayerRecord::decode(&bad_crc).is_err());

        let mut trailing = bytes;
        trailing.push(0);
        assert!(PlayerRecord::decode(&trailing).is_err());
    }

    #[test]
    fn invalid_player_records_are_rejected() {
        let mut record = fixture(1);
        record.position.1 = f64::NAN;
        assert!(record.encode().is_err());
        record = fixture(1);
        record.health = -1.0;
        assert!(record.encode().is_err());
        record = fixture(1);
        record.username.clear();
        assert!(record.encode().is_err());
    }

    #[test]
    fn save_and_load_uses_one_file_per_uuid() {
        let root = std::env::temp_dir().join(format!(
            "axion-player-store-{}-{}",
            std::process::id(),
            crc32(b"save-and-load")
        ));
        fs::create_dir_all(root.join(PLAYERS_DIR)).unwrap();

        let record = fixture(99);
        save_player(&root, &record).unwrap();
        assert_eq!(
            load_player(&root, &record.uuid).unwrap(),
            Some(record.clone())
        );

        let missing = [0u8; 16];
        assert_eq!(load_player(&root, &missing).unwrap(), None);

        let store = PlayerStore::new(root.clone());
        store.save(record).unwrap();
        assert_eq!(store.flush().unwrap(), 1);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prepare_data_paths_creates_a_private_tree() {
        let mut config = ServerConfig::default();
        config.data_root = PathBuf::from(format!(
            "axion-data-tree-{}-{}",
            std::process::id(),
            crc32(b"private-tree")
        ));
        let root = config.data_root.clone();
        let _ = fs::remove_dir_all(&root);
        prepare_data_paths(&config).unwrap();

        for name in ["world", PLAYERS_DIR, "plugins", "logs", "backups"] {
            let path = root.join(name);
            assert!(path.is_dir());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700);
            }
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn prepare_data_paths_rejects_absolute_and_symlink_roots() {
        let mut config = ServerConfig::default();
        config.data_root = PathBuf::from("/etc");
        assert!(prepare_data_paths(&config).is_err());

        config.data_root = PathBuf::from(format!(
            "axion-data-symlink-{}-{}",
            std::process::id(),
            crc32(b"symlink-root")
        ));
        let root = config.data_root.clone();
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join(PLAYERS_DIR);
            symlink(std::env::temp_dir(), &link).unwrap();
            assert!(prepare_data_paths(&config).is_err());
        }

        std::fs::remove_dir_all(&root).unwrap();
    }
}
