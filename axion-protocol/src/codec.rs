//! Primitive wire codecs for Minecraft Java Edition.
//!
//! Everything here is big-endian unless Minecraft specifies otherwise. VarInt and
//! VarLong use the usual 7-bit little-endian continuation format.

use std::fmt;

use crate::compression::decode_compressed_limited;

/// Maximum legal length of a protocol string (32767 UTF-8 bytes).
pub const MAX_STRING_LEN: usize = 32767;
/// Maximum accepted size of one framed packet (2 MiB).
pub const MAX_FRAME_LEN: usize = 2 * 1024 * 1024;

/// Errors produced while decoding wire data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ended before a value was complete.
    UnexpectedEof,
    /// A VarInt used more than five bytes.
    VarIntTooLong,
    /// A VarLong used more than ten bytes.
    VarLongTooLong,
    /// A length-prefixed string was not valid UTF-8.
    InvalidUtf8,
    /// A length or count exceeded the configured limit.
    TooLarge { limit: usize },
    /// An NBT tag id is not defined by the protocol.
    InvalidTag(u8),
    /// A packet/game-state switch contained an unknown value.
    InvalidValue(&'static str),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of input"),
            Self::VarIntTooLong => f.write_str("varint is too long"),
            Self::VarLongTooLong => f.write_str("varlong is too long"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
            Self::TooLarge { limit } => write!(f, "value exceeds limit of {limit} bytes"),
            Self::InvalidTag(tag) => write!(f, "invalid NBT tag id {tag}"),
            Self::InvalidValue(name) => write!(f, "invalid value for {name}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Result type for protocol decoding.
pub type Result<T> = std::result::Result<T, DecodeError>;

/// A borrow-only cursor over a wire buffer.
#[derive(Debug, Clone)]
pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Creates a cursor over `buf`.
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Current offset from the start of the buffer.
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Number of undecoded bytes.
    pub const fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Whether the cursor reached the end.
    pub const fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::TooLarge {
            limit: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(DecodeError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Reads one unsigned byte.
    pub fn read_u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// Reads one signed byte.
    pub fn read_i8(&mut self) -> Result<i8> {
        Ok(self.read_u8()? as i8)
    }

    /// Reads a big-endian `u16`.
    pub fn read_u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    /// Reads a big-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a big-endian `i32`.
    pub fn read_i32(&mut self) -> Result<i32> {
        Ok(self.read_u32()? as i32)
    }

    /// Reads a big-endian `i64`.
    pub fn read_i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads a big-endian `f32`.
    pub fn read_f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.read_u32()?))
    }

    /// Reads a big-endian `f64`.
    pub fn read_f64(&mut self) -> Result<f64> {
        Ok(f64::from_bits(self.read_u64()?))
    }

    /// Reads a big-endian `u64`.
    pub fn read_u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        let mut out = [0u8; 8];
        out.copy_from_slice(b);
        Ok(u64::from_be_bytes(out))
    }

    /// Reads a Minecraft VarInt.
    pub fn read_varint(&mut self) -> Result<i32> {
        let mut value = 0u32;
        for i in 0..5 {
            let byte = self.read_u8()?;
            value |= u32::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(value as i32);
            }
        }
        Err(DecodeError::VarIntTooLong)
    }

    /// Reads a Minecraft VarLong.
    pub fn read_varlong(&mut self) -> Result<i64> {
        let mut value = 0u64;
        for i in 0..10 {
            let byte = self.read_u8()?;
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(value as i64);
            }
        }
        Err(DecodeError::VarLongTooLong)
    }

    /// Reads a boolean encoded as one byte.
    pub fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::InvalidValue("bool")),
        }
    }

    /// Reads a VarInt-prefixed UTF-8 string.
    pub fn read_string(&mut self) -> Result<String> {
        let len = self.read_varint()?;
        if len < 0 || len as usize > MAX_STRING_LEN {
            return Err(DecodeError::TooLarge {
                limit: MAX_STRING_LEN,
            });
        }
        let bytes = self.take(len as usize)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| DecodeError::InvalidUtf8)
    }

    /// Reads a VarInt-prefixed byte array.
    pub fn read_byte_array(&mut self) -> Result<Vec<u8>> {
        let len = self.read_varint()?;
        if len < 0 || len as usize > MAX_FRAME_LEN {
            return Err(DecodeError::TooLarge {
                limit: MAX_FRAME_LEN,
            });
        }
        Ok(self.take(len as usize)?.to_vec())
    }

    /// Reads a fixed number of bytes.
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        self.take(len)
    }

    /// Reads a 16-byte big-endian UUID.
    pub fn read_uuid(&mut self) -> Result<[u8; 16]> {
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(self.take(16)?);
        Ok(uuid)
    }

    /// Reads an `option<T>`: one presence byte followed by the value.
    pub fn read_option<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<Option<T>> {
        if self.read_bool()? {
            read(self).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Returns a slice over all remaining bytes and consumes the cursor.
    pub fn read_rest(&mut self) -> &'a [u8] {
        let rest = &self.buf[self.pos..];
        self.pos = self.buf.len();
        rest
    }
}

/// A growable byte buffer with the inverse primitive codecs.
#[derive(Debug, Default, Clone)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Creates an empty writer.
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64),
        }
    }

    /// Creates a writer with an initial capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Number of bytes written so far.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Borrows the written bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns its bytes.
    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    /// Appends raw bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    /// Appends one byte.
    pub fn write_u8(&mut self, value: u8) -> &mut Self {
        self.buf.push(value);
        self
    }

    /// Appends a big-endian `u16`.
    pub fn write_u16(&mut self, value: u16) -> &mut Self {
        self.buf.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// Appends a big-endian `u32`.
    pub fn write_u32(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// Appends a big-endian `i32`.
    pub fn write_i32(&mut self, value: i32) -> &mut Self {
        self.write_u32(value as u32)
    }

    /// Appends a big-endian `u64`.
    pub fn write_u64(&mut self, value: u64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// Appends a big-endian `i64`.
    pub fn write_i64(&mut self, value: i64) -> &mut Self {
        self.write_u64(value as u64)
    }

    /// Appends a big-endian `f32`.
    pub fn write_f32(&mut self, value: f32) -> &mut Self {
        self.write_u32(value.to_bits())
    }

    /// Appends a big-endian `f64`.
    pub fn write_f64(&mut self, value: f64) -> &mut Self {
        self.write_u64(value.to_bits())
    }

    /// Appends a boolean as one byte.
    pub fn write_bool(&mut self, value: bool) -> &mut Self {
        self.write_u8(u8::from(value))
    }

    /// Appends a Minecraft VarInt.
    pub fn write_varint(&mut self, value: i32) -> &mut Self {
        let mut value = value as u32;
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
        self
    }

    /// Appends a Minecraft VarLong.
    pub fn write_varlong(&mut self, value: i64) -> &mut Self {
        let mut value = value as u64;
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            self.buf.push(byte);
            if value == 0 {
                break;
            }
        }
        self
    }

    /// Appends a VarInt-prefixed UTF-8 string.
    pub fn write_string(&mut self, value: &str) -> &mut Self {
        let bytes = value.as_bytes();
        debug_assert!(bytes.len() <= MAX_STRING_LEN);
        self.write_varint(bytes.len() as i32).write_bytes(bytes)
    }

    /// Appends a VarInt-prefixed byte array.
    pub fn write_byte_array(&mut self, value: &[u8]) -> &mut Self {
        self.write_varint(value.len() as i32).write_bytes(value)
    }

    /// Appends an `option<T>`.
    pub fn write_option<T>(
        &mut self,
        value: Option<T>,
        write: impl FnOnce(&mut Self, T) -> &mut Self,
    ) -> &mut Self {
        match value {
            Some(value) => {
                self.write_bool(true);
                write(self, value)
            }
            None => self.write_bool(false),
        }
    }

    /// Appends a 16-byte UUID.
    pub fn write_uuid(&mut self, uuid: &[u8; 16]) -> &mut Self {
        self.write_bytes(uuid)
    }

    /// Appends an unsigned LEB128 VarInt decoded from `value` (alias for clarity in bit masks).
    pub fn write_varuint(&mut self, value: u32) -> &mut Self {
        self.write_varint(value as i32)
    }
}

/// Incrementally decodes length-prefixed frames.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    max_frame: usize,
    compression_threshold: Option<i32>,
}

impl FrameDecoder {
    /// Creates a decoder that rejects frames larger than `max_frame` bytes.
    pub fn new(max_frame: usize) -> Self {
        Self {
            buf: Vec::with_capacity(4096),
            max_frame,
            compression_threshold: None,
        }
    }

    /// Enables or disables packet decompression.
    ///
    /// Negative thresholds disable compression, matching the protocol's
    /// `Set Compression` packet.
    pub fn set_compression_threshold(&mut self, threshold: i32) {
        self.compression_threshold = if threshold < 0 { None } else { Some(threshold) };
    }

    /// Appends bytes read from the socket.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Number of buffered bytes.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Number of additional socket bytes needed before `next_frame` can make
    /// progress. Always at least one so callers never spin on a stalled
    /// connection, and never more than one frame so a reader cannot consume
    /// bytes belonging to a frame encoded with a different cipher or
    /// compression setting.
    pub fn needed_bytes(&self) -> usize {
        let mut cursor = Cursor::new(&self.buf);
        match cursor.read_varint() {
            Ok(len) if len > 0 => {
                let header = cursor.position();
                let target = header.saturating_add(len as usize);
                target.saturating_sub(self.buf.len()).max(1)
            }
            // An incomplete header or an invalid length is reported by
            // `next_frame`; read one more byte and let it handle the error.
            _ => 1,
        }
    }

    /// Extracts the next `(packet_id, body)` pair, if one is complete.
    pub fn next_frame(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        let mut cursor = Cursor::new(&self.buf);
        let len = match cursor.read_varint() {
            Ok(len) => len,
            // Only a genuinely truncated header means "wait for more bytes";
            // malformed VarInts must disconnect instead of spinning forever.
            Err(DecodeError::UnexpectedEof) => return Ok(None),
            Err(error) => return Err(error),
        };
        if len <= 0 {
            return Err(DecodeError::InvalidValue("frame length"));
        }
        let len = len as usize;
        if len > self.max_frame {
            return Err(DecodeError::TooLarge {
                limit: self.max_frame,
            });
        }
        let header = cursor.position();
        if self.buf.len() < header + len {
            return Ok(None);
        }
        let frame = self.buf[header..header + len].to_vec();
        self.buf.drain(..header + len);
        if self.compression_threshold.is_some() {
            let payload =
                decode_compressed_limited(&frame, self.max_frame, self.compression_threshold)?;
            let mut packet = Cursor::new(&payload);
            let id = packet.read_varint()?;
            Ok(Some((id as u32, packet.read_rest().to_vec())))
        } else {
            let mut body = Cursor::new(&frame);
            let id = body.read_varint()?;
            Ok(Some((id as u32, frame[body.position()..].to_vec())))
        }
    }
}

/// Builds a complete framed packet: length, packet id, body.
pub fn frame_packet(id: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Writer::with_capacity(body.len() + 8);
    payload.write_varint(id as i32).write_bytes(body);
    let mut out = Writer::with_capacity(payload.len() + 5);
    out.write_varint(payload.len() as i32)
        .write_bytes(payload.as_slice());
    out.into_inner()
}

/// Encodes a 64-bit position using the X/Z/Y packed layout (`GlobalPos`).
pub fn packed_position_xzy(x: i32, y: i32, z: i32) -> u64 {
    ((x as u64 & 0x03ff_ffff) << 38) | ((z as u64 & 0x03ff_ffff) << 12) | (y as u64 & 0x0fff)
}

/// Derives an offline UUID from a player name (MD5 of `OfflinePlayer:<name>`), without
/// external crates. The implementation is the small self-contained MD5 used by Minecraft.
pub fn offline_uuid(name: &str) -> [u8; 16] {
    let mut input = b"OfflinePlayer:".to_vec();
    input.extend_from_slice(name.as_bytes());
    let digest = md5(&input);
    let mut uuid = digest;
    uuid[6] = (uuid[6] & 0x0f) | 0x30;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    uuid
}

/// Deterministic v4-looking UUID from a 64-bit seed (used for login `sessionId`).
pub fn pseudo_uuid_v4(seed: u64) -> [u8; 16] {
    let mut uuid = [0u8; 16];
    let mut x = seed ^ 0x9e3779b97f4a7c15;
    for chunk in uuid.chunks_mut(8) {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let value = x.wrapping_mul(0x2545f4914f6cdd1d);
        chunk.copy_from_slice(&value.to_be_bytes());
    }
    uuid[6] = (uuid[6] & 0x0f) | 0x40;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    uuid
}

fn md5(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0 = 0x67452301u32;
    let mut b0 = 0xefcdab89u32;
    let mut c0 = 0x98badcfeu32;
    let mut d0 = 0x10325476u32;

    for block in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let slice = &block[i * 4..i * 4 + 4];
            *word = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for value in [0, 1, 127, 128, 255, 300, 65535, i32::MAX, -1, i32::MIN] {
            let mut w = Writer::new();
            w.write_varint(value);
            let mut c = Cursor::new(w.as_slice());
            assert_eq!(c.read_varint().unwrap(), value);
            assert!(c.is_empty());
        }
    }

    #[test]
    fn string_roundtrip() {
        let mut w = Writer::new();
        w.write_string("Axion § 26.3");
        let mut c = Cursor::new(w.as_slice());
        assert_eq!(c.read_string().unwrap(), "Axion § 26.3");
    }

    #[test]
    fn frame_decoder_handles_partial_frames() {
        let mut dec = FrameDecoder::new(1024);
        let frame = frame_packet(0x42, &[1, 2, 3]);
        dec.push(&frame[..2]);
        assert!(dec.next_frame().unwrap().is_none());
        assert_eq!(dec.needed_bytes(), frame.len() - 2);
        dec.push(&frame[2..]);
        assert_eq!(dec.next_frame().unwrap(), Some((0x42, vec![1, 2, 3])));
        assert_eq!(dec.needed_bytes(), 1);
    }

    #[test]
    fn frame_decoder_rejects_malformed_length_varint() {
        // Five continuation bytes can never form a legal frame length.
        let mut dec = FrameDecoder::new(1024);
        dec.push(&[0x80, 0x80, 0x80, 0x80, 0x80]);
        assert_eq!(dec.next_frame(), Err(DecodeError::VarIntTooLong));
        let mut dec = FrameDecoder::new(1024);
        dec.push(&[0]);
        assert_eq!(
            dec.next_frame(),
            Err(DecodeError::InvalidValue("frame length"))
        );
        let mut dec = FrameDecoder::new(4);
        dec.push(&frame_packet(0x01, &[1, 2, 3, 4]));
        assert_eq!(dec.next_frame(), Err(DecodeError::TooLarge { limit: 4 }));
    }

    /// Deterministic, dependency-free malformed-frame corpus for `FrameDecoder`.
    ///
    /// The generator is an xorshift64* stream, so a failure is always
    /// reproducible from the seed and case index. No external fuzz crate or
    /// random entropy is involved.
    mod frame_corpus {
        use super::*;
        use crate::compression::compress;

        struct Rng(u64);

        impl Rng {
            fn new(seed: u64) -> Self {
                Self(seed | 1)
            }

            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                self.0 = x;
                x.wrapping_mul(0x2545_4914_f6cd_d1d)
            }

            fn byte(&mut self) -> u8 {
                (self.next_u64() >> 56) as u8
            }
        }

        /// Wraps one data section in a valid outer frame length.
        fn wrapped(data: &[u8]) -> Vec<u8> {
            let mut writer = Writer::new();
            writer.write_varint(data.len() as i32).write_bytes(data);
            writer.into_inner()
        }

        /// Drains at most four frames/errors from a decoder. Each iteration must
        /// either make progress or report that more socket bytes are needed.
        fn drain(decoder: &mut FrameDecoder) -> Vec<String> {
            let mut log = Vec::new();
            for _ in 0..4 {
                assert!(
                    decoder.needed_bytes() >= 1,
                    "needed_bytes must never return zero"
                );
                match decoder.next_frame() {
                    Ok(None) => break,
                    Ok(Some((id, body))) => log.push(format!("frame {id:#x} ({})", body.len())),
                    Err(error) => {
                        log.push(format!("error {error}"));
                        break;
                    }
                }
            }
            log
        }

        fn feed(decoder: &mut FrameDecoder, bytes: &[u8], chunk: usize) -> Vec<String> {
            let mut log = Vec::new();
            for part in bytes.chunks(chunk.max(1)) {
                decoder.push(part);
                log.extend(drain(decoder));
            }
            log
        }

        #[test]
        fn truncated_varint_headers_wait_then_fail() {
            for prefix in 1..5 {
                let mut decoder = FrameDecoder::new(64);
                decoder.push(&vec![0x80; prefix]);
                assert_eq!(decoder.next_frame(), Ok(None));
                assert_eq!(decoder.needed_bytes(), 1);
                // Five continuation bytes can never terminate the VarInt.
                decoder.push(&vec![0x80; 5 - prefix]);
                assert_eq!(decoder.next_frame(), Err(DecodeError::VarIntTooLong));
            }
            // A legal header that is still missing body bytes must wait.
            let mut decoder = FrameDecoder::new(64);
            decoder.push(&[0x02, 0x2a]);
            assert_eq!(decoder.next_frame(), Ok(None));
            assert_eq!(decoder.needed_bytes(), 1);
            decoder.push(&[0x7f]);
            assert_eq!(decoder.next_frame(), Ok(Some((0x2a, vec![0x7f]))));
        }

        #[test]
        fn zero_and_negative_lengths_fail_immediately() {
            for bytes in [
                vec![0x00],
                vec![0x00, 0x01, 0x02],
                {
                    let mut writer = Writer::new();
                    writer.write_varint(-1);
                    writer.into_inner()
                },
                {
                    let mut writer = Writer::new();
                    writer.write_varint(i32::MIN);
                    writer.into_inner()
                },
            ] {
                let mut decoder = FrameDecoder::new(1024);
                decoder.push(&bytes);
                assert_eq!(
                    decoder.next_frame(),
                    Err(DecodeError::InvalidValue("frame length"))
                );
            }
        }

        #[test]
        fn oversized_lengths_fail_before_body_arrives() {
            for length in [65i32, 1024, i32::MAX] {
                let mut writer = Writer::new();
                writer.write_varint(length);
                let mut decoder = FrameDecoder::new(64);
                decoder.push(writer.as_slice());
                assert_eq!(
                    decoder.next_frame(),
                    Err(DecodeError::TooLarge { limit: 64 })
                );
                assert!(decoder.buffered() < 16, "oversized body must not be read");
            }
        }

        #[test]
        fn malformed_compression_headers_fail() {
            // Negative uncompressed length.
            let mut data = Writer::new();
            data.write_varint(-1).write_bytes(&[0xff; 4]);
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(data.as_slice()));
            assert_eq!(
                decoder.next_frame(),
                Err(DecodeError::InvalidValue("uncompressed length"))
            );

            // Zero marker means "uncompressed"; the payload must be shorter than
            // the negotiated threshold.
            let mut data = Writer::new();
            data.write_varint(0).write_bytes(&[0x5a; 8]);
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(data.as_slice()));
            assert_eq!(
                decoder.next_frame(),
                Err(DecodeError::InvalidValue("compression header"))
            );

            // A positive marker must agree with the threshold, even if the zlib
            // stream itself is valid.
            let payload = [1u8, 2, 3];
            let deflated = compress(&payload).unwrap();
            let mut data = Writer::new();
            data.write_varint(payload.len() as i32)
                .write_bytes(&deflated);
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(256);
            decoder.push(&wrapped(data.as_slice()));
            assert_eq!(
                decoder.next_frame(),
                Err(DecodeError::InvalidValue("compression header"))
            );

            // Declared size above the frame cap is rejected before zlib runs.
            let mut data = Writer::new();
            data.write_varint(65);
            let mut decoder = FrameDecoder::new(64);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(data.as_slice()));
            assert_eq!(
                decoder.next_frame(),
                Err(DecodeError::TooLarge { limit: 64 })
            );

            // A positive marker with garbage zlib data is rejected.
            let mut data = Writer::new();
            data.write_varint(8).write_bytes(&[0xff; 4]);
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(data.as_slice()));
            assert_eq!(
                decoder.next_frame(),
                Err(DecodeError::InvalidValue("zlib decompression failed"))
            );

            // A truncated compression header cannot be decoded.
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(&[0x80]));
            assert_eq!(decoder.next_frame(), Err(DecodeError::UnexpectedEof));

            // A valid zero marker with no packet id is still malformed.
            let mut decoder = FrameDecoder::new(1024);
            decoder.set_compression_threshold(4);
            decoder.push(&wrapped(&[0x00]));
            assert_eq!(decoder.next_frame(), Err(DecodeError::UnexpectedEof));
        }

        #[test]
        fn fixed_corpus_is_safe() {
            const CORPUS: &[&[u8]] = &[
                &[],
                &[0x00],
                &[0x80],
                &[0x80, 0x80],
                &[0x80, 0x80, 0x80, 0x80, 0x80],
                &[0xff, 0xff, 0xff, 0xff, 0x0f],
                &[0x01],
                &[0x02, 0x80],
                &[0x03, 0x2a, 0x7f],
                &[0x05, 0xff, 0xff, 0xff, 0xff, 0x0f],
                &[0x7f, 0x01, 0x00, 0x80, 0xff],
            ];
            for (index, bytes) in CORPUS.iter().enumerate() {
                for threshold in [None, Some(0), Some(4)] {
                    let mut decoder = FrameDecoder::new(32);
                    if let Some(threshold) = threshold {
                        decoder.set_compression_threshold(threshold);
                    }
                    let log = feed(&mut decoder, bytes, 1 + (index % 3));
                    assert!(log.len() <= bytes.len() + 4);
                    assert!(decoder.buffered() <= bytes.len());
                }
            }
        }

        #[test]
        fn deterministic_random_corpus_is_safe() {
            let mut rng = Rng::new(0x5eed_1234_5678_9abc);
            for case in 0..256usize {
                let length = (rng.next_u64() % 96) as usize;
                let bytes: Vec<u8> = (0..length).map(|_| rng.byte()).collect();
                let max_frame = 16 + (case % 6) * 16;
                let threshold = match case % 4 {
                    0 => None,
                    1 => Some(0),
                    2 => Some(4),
                    _ => Some(256),
                };
                let mut decoder = FrameDecoder::new(max_frame);
                if let Some(threshold) = threshold {
                    decoder.set_compression_threshold(threshold);
                }
                let mut log = feed(&mut decoder, &bytes, 1 + (case % 7));
                log.extend(drain(&mut decoder));
                assert!(
                    log.len() <= bytes.len() + 4,
                    "case {case} produced {} outcomes for {} bytes",
                    log.len(),
                    bytes.len()
                );
                assert!(decoder.buffered() <= bytes.len());
            }
        }
    }

    #[test]
    fn offline_uuid_matches_known_vector() {
        // Notch's offline UUID is a widely used reference vector.
        let uuid = offline_uuid("Notch");
        let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "b50ad385829d3141a2167e7d7539ba7f");
    }
}
