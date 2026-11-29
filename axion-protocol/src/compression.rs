//! zlib compression for Minecraft packet framing.
//!
//! Minecraft Java uses zlib-wrapped DEFLATE (RFC 1950), not raw DEFLATE. This
//! module deliberately calls the system `libz` instead of adding a Rust crate
//! dependency, keeping Axion buildable without crates.io access.

use std::os::raw::{c_int, c_ulong};

use crate::codec::{DecodeError, Result, Writer, MAX_FRAME_LEN};

#[link(name = "z")]
extern "C" {
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
    ) -> c_int;
}

const Z_OK: c_int = 0;
const Z_DEFAULT_COMPRESSION: c_int = -1;

/// Compresses `data` with zlib at the default compression level.
pub fn compress(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() > c_ulong::MAX as usize {
        return Err(DecodeError::TooLarge {
            limit: c_ulong::MAX as usize,
        });
    }
    // SAFETY: `compressBound` is a pure sizing function.
    let bound = unsafe { compressBound(data.len() as c_ulong) } as usize;
    let mut out = vec![0u8; bound.max(1)];
    let mut out_len = out.len() as c_ulong;
    // SAFETY: `out` has `bound` writable bytes and `data` is readable for its
    // full length. zlib writes at most `out_len` bytes.
    let status = unsafe {
        compress2(
            out.as_mut_ptr(),
            &mut out_len,
            data.as_ptr(),
            data.len() as c_ulong,
            Z_DEFAULT_COMPRESSION,
        )
    };
    if status != Z_OK || out_len as usize > out.len() {
        return Err(DecodeError::InvalidValue("zlib compression failed"));
    }
    out.truncate(out_len as usize);
    Ok(out)
}

/// Decompresses a zlib stream whose uncompressed size is known from the packet.
pub fn decompress(data: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if expected_len > MAX_FRAME_LEN {
        return Err(DecodeError::TooLarge {
            limit: MAX_FRAME_LEN,
        });
    }
    if data.len() > c_ulong::MAX as usize || expected_len > c_ulong::MAX as usize {
        return Err(DecodeError::TooLarge {
            limit: c_ulong::MAX as usize,
        });
    }
    let mut out = vec![0u8; expected_len.max(1)];
    let mut out_len = expected_len as c_ulong;
    // SAFETY: `out` has at least `expected_len` writable bytes and `data` is
    // readable for its full length. zlib writes at most `out_len` bytes.
    let status = unsafe {
        uncompress(
            out.as_mut_ptr(),
            &mut out_len,
            data.as_ptr(),
            data.len() as c_ulong,
        )
    };
    if status != Z_OK || out_len as usize != expected_len {
        return Err(DecodeError::InvalidValue("zlib decompression failed"));
    }
    out.truncate(expected_len);
    Ok(out)
}

/// Builds a complete framed packet, applying the compression threshold.
///
/// A negative threshold disables compression. Payloads at or above the
/// threshold are zlib-compressed and prefixed with their uncompressed length;
/// smaller payloads use a zero uncompressed-length marker.
pub fn frame_packet_compressed(id: u32, body: &[u8], threshold: i32) -> Vec<u8> {
    let mut payload = Writer::with_capacity(body.len() + 8);
    payload.write_varint(id as i32).write_bytes(body);
    let payload = payload.into_inner();

    let data = if threshold < 0 {
        payload
    } else if payload.len() >= threshold as usize {
        match compress(&payload) {
            Ok(compressed) => {
                let mut data = Writer::with_capacity(compressed.len() + 5);
                data.write_varint(payload.len() as i32)
                    .write_bytes(&compressed);
                data.into_inner()
            }
            Err(_) => uncompressed_frame(&payload),
        }
    } else {
        uncompressed_frame(&payload)
    };

    let mut out = Writer::with_capacity(data.len() + 5);
    out.write_varint(data.len() as i32).write_bytes(&data);
    out.into_inner()
}

fn uncompressed_frame(payload: &[u8]) -> Vec<u8> {
    let mut data = Writer::with_capacity(payload.len() + 1);
    data.write_varint(0).write_bytes(payload);
    data.into_inner()
}

/// Decompresses the data section of a framed packet.
///
/// This is the unconstrained form used by tools and tests; live connections
/// should use [`decode_compressed_limited`] so the compression header is
/// checked against the negotiated threshold.
pub fn decode_compressed(data: &[u8], max_frame: usize) -> Result<Vec<u8>> {
    decode_compressed_limited(data, max_frame, None)
}

/// Decompresses a framed packet's data section and validates its header
/// against the active compression threshold.
///
/// A zero uncompressed-length marker means the payload was *not* compressed
/// and must be shorter than the threshold; a positive marker means the payload
/// was compressed and its original length must be at least the threshold.
pub fn decode_compressed_limited(
    data: &[u8],
    max_frame: usize,
    threshold: Option<i32>,
) -> Result<Vec<u8>> {
    let mut cursor = crate::codec::Cursor::new(data);
    let uncompressed_len = cursor.read_varint()?;
    if uncompressed_len < 0 {
        return Err(DecodeError::InvalidValue("uncompressed length"));
    }
    let uncompressed_len = uncompressed_len as usize;
    if uncompressed_len > max_frame {
        return Err(DecodeError::TooLarge { limit: max_frame });
    }
    let compressed = cursor.read_rest();
    if let Some(threshold) = threshold {
        if threshold >= 0 {
            let limit = threshold as usize;
            if (uncompressed_len == 0 && compressed.len() >= limit)
                || (uncompressed_len > 0 && uncompressed_len < limit)
            {
                return Err(DecodeError::InvalidValue("compression header"));
            }
        }
    }
    if uncompressed_len == 0 {
        Ok(compressed.to_vec())
    } else {
        decompress(compressed, uncompressed_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Cursor;

    #[test]
    fn zlib_roundtrip() {
        let input = b"Axion compression test".repeat(20);
        let compressed = compress(&input).unwrap();
        assert!(compressed.len() < input.len());
        assert_eq!(decompress(&compressed, input.len()).unwrap(), input);
    }

    #[test]
    fn compressed_frame_roundtrip() {
        let body = vec![7u8; 1024];
        let frame = frame_packet_compressed(0x47, &body, 256);
        let mut cursor = Cursor::new(&frame);
        let len = cursor.read_varint().unwrap() as usize;
        assert_eq!(cursor.remaining(), len);
        let data = cursor.read_bytes(len).unwrap();
        let payload = decode_compressed(data, MAX_FRAME_LEN).unwrap();
        let mut packet = Cursor::new(&payload);
        assert_eq!(packet.read_varint().unwrap(), 0x47);
        assert_eq!(packet.read_bytes(body.len()).unwrap(), body);
        assert!(packet.is_empty());
    }

    #[test]
    fn negative_threshold_has_no_compression_header() {
        let frame = frame_packet_compressed(0x00, &[9, 8, 7], -1);
        let mut cursor = Cursor::new(&frame);
        let len = cursor.read_varint().unwrap() as usize;
        let data = cursor.read_bytes(len).unwrap();
        assert_eq!(data, &[0x00, 9, 8, 7]);
    }

    #[test]
    fn small_payloads_are_not_compressed() {
        let frame = frame_packet_compressed(0x01, &[1, 2, 3], 256);
        let mut cursor = Cursor::new(&frame);
        let len = cursor.read_varint().unwrap() as usize;
        let data = cursor.read_bytes(len).unwrap();
        let mut payload = Cursor::new(data);
        assert_eq!(payload.read_varint().unwrap(), 0);
        assert!(payload.read_rest().starts_with(&[0x01]));
    }

    #[test]
    fn threshold_boundary_compresses_equal_lengths() {
        // Packet id (1 byte) + 255 body bytes reaches the 256-byte threshold.
        let body = vec![3u8; 255];
        let frame = frame_packet_compressed(0x42, &body, 256);
        let mut cursor = Cursor::new(&frame);
        let len = cursor.read_varint().unwrap() as usize;
        let data = cursor.read_bytes(len).unwrap();
        assert_eq!(Cursor::new(data).read_varint().unwrap(), 256);
        assert_eq!(
            decode_compressed_limited(data, MAX_FRAME_LEN, Some(256)).unwrap(),
            {
                let mut expected = Writer::new();
                expected.write_varint(0x42).write_bytes(&body);
                expected.into_inner()
            }
        );
    }

    #[test]
    fn rejects_inconsistent_compression_headers() {
        let mut wrong_marker = Writer::new();
        wrong_marker.write_varint(0).write_bytes(&[7u8; 256]);
        assert!(
            decode_compressed_limited(wrong_marker.as_slice(), MAX_FRAME_LEN, Some(256)).is_err()
        );

        let mut undersized = Writer::new();
        undersized.write_varint(16).write_bytes(&[0u8; 2]);
        assert!(
            decode_compressed_limited(undersized.as_slice(), MAX_FRAME_LEN, Some(256)).is_err()
        );
    }
}
