//! Small, well-documented helpers for crossing the C ABI boundary.
//!
//! These are the only places in the crate that construct borrowed slices from
//! raw pointers. Callers must uphold the lifetime and validity requirements
//! described on each function.

use crate::abi::{AxionBytes, AxionStr, AXION_INVALID_ARG, AXION_OK};

/// Borrows a Rust string as an ABI string.
///
/// The returned pointer is valid only while `s` is alive and unchanged.
pub fn axion_str(s: &str) -> AxionStr {
    AxionStr {
        ptr: s.as_ptr(),
        len: s.len() as u32,
    }
}

/// Const form of [`axion_str`], intended for static plugin descriptors.
pub const fn axion_str_const(s: &str) -> AxionStr {
    AxionStr {
        ptr: s.as_ptr(),
        len: s.len() as u32,
    }
}

/// Borrows an ABI string as a `str`.
///
/// # Safety
/// `s.ptr` must be non-null (or `s.len` must be zero), valid for reads of
/// `s.len` bytes for the returned lifetime, and contain valid UTF-8. Invalid
/// UTF-8 is mapped to an empty string instead of being trusted.
pub unsafe fn str_from_axion<'a>(s: AxionStr) -> &'a str {
    unsafe { str_from_axion_checked(s) }.unwrap_or("")
}

/// Checked form of [`str_from_axion`] that reports invalid ABI input.
///
/// This preserves the v1 ABI surface of [`str_from_axion`] while giving hosts a
/// way to reject invalid slices explicitly.
///
/// # Safety
/// `s.ptr` must be null/zero-length or valid for reads of `s.len` bytes for the
/// returned lifetime.
pub unsafe fn str_from_axion_checked<'a>(s: AxionStr) -> Result<&'a str, u32> {
    let bytes = unsafe {
        bytes_from_axion_checked(AxionBytes {
            ptr: s.ptr,
            len: s.len,
        })?
    };
    core::str::from_utf8(bytes).map_err(|_| AXION_INVALID_ARG)
}

/// Borrows ABI bytes as a byte slice.
///
/// # Safety
/// `s.ptr` must be non-null (or `s.len` must be zero) and valid for reads of
/// `s.len` bytes for the returned lifetime.
pub unsafe fn bytes_from_axion<'a>(s: AxionBytes) -> &'a [u8] {
    unsafe { bytes_from_axion_checked(s) }.unwrap_or(&[])
}

/// Checked form of [`bytes_from_axion`] that reports invalid ABI input.
///
/// Returns [`AXION_INVALID_ARG`] for null-with-nonzero-length slices and for
/// lengths that cannot be represented as a Rust slice.
///
/// # Safety
/// `s.ptr` must be null/zero-length or valid for reads of `s.len` bytes for the
/// returned lifetime.
pub unsafe fn bytes_from_axion_checked<'a>(s: AxionBytes) -> Result<&'a [u8], u32> {
    if s.ptr.is_null() {
        return if s.len == 0 {
            Ok(&[])
        } else {
            Err(AXION_INVALID_ARG)
        };
    }
    if s.len == 0 {
        return Ok(&[]);
    }
    let len = usize::try_from(s.len).map_err(|_| AXION_INVALID_ARG)?;
    if len > (isize::MAX as usize) {
        return Err(AXION_INVALID_ARG);
    }
    // SAFETY: caller guarantees `ptr` is valid for `len` bytes for `'a`.
    Ok(unsafe { core::slice::from_raw_parts(s.ptr, len) })
}

/// Validates an ABI string/bytes slice shape without borrowing it.
pub fn validate_axion_slice(ptr: *const u8, len: u32) -> u32 {
    if ptr.is_null() {
        return if len == 0 {
            AXION_OK
        } else {
            AXION_INVALID_ARG
        };
    }
    match usize::try_from(len) {
        Ok(len) if len <= (isize::MAX as usize) => AXION_OK,
        _ => AXION_INVALID_ARG,
    }
}

/// Copies `s` into a NUL-terminated byte vector suitable for `dlopen`-style
/// C APIs. Interior NUL bytes terminate the result early.
pub fn nul_terminated(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + 1);
    for b in s.as_bytes() {
        if *b == 0 {
            break;
        }
        out.push(*b);
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{AXION_INVALID_ARG, AXION_OK};

    #[test]
    fn round_trip_strings_and_bytes() {
        let original = "axion § 1";
        let abi = axion_str(original);
        let borrowed = unsafe { str_from_axion(abi) };
        assert_eq!(borrowed, original);

        let bytes = AxionBytes {
            ptr: original.as_ptr(),
            len: original.len() as u32,
        };
        assert_eq!(unsafe { bytes_from_axion(bytes) }, original.as_bytes());
    }

    #[test]
    fn checked_slice_helpers_reject_invalid_abi_input() {
        let null_nonzero = AxionStr {
            ptr: core::ptr::null(),
            len: 4,
        };
        assert_eq!(
            unsafe { str_from_axion_checked(null_nonzero) },
            Err(AXION_INVALID_ARG)
        );
        assert_eq!(unsafe { str_from_axion(null_nonzero) }, "");

        let bytes = AxionBytes {
            ptr: core::ptr::null(),
            len: 1,
        };
        assert_eq!(
            unsafe { bytes_from_axion_checked(bytes) },
            Err(AXION_INVALID_ARG)
        );
        assert!(unsafe { bytes_from_axion(bytes) }.is_empty());

        let bad_utf8 = [0xffu8, 0x00];
        let bad = AxionStr {
            ptr: bad_utf8.as_ptr(),
            len: 1,
        };
        assert_eq!(
            unsafe { str_from_axion_checked(bad) },
            Err(AXION_INVALID_ARG)
        );
        assert_eq!(unsafe { str_from_axion(bad) }, "");

        assert_eq!(validate_axion_slice(core::ptr::null(), 0), AXION_OK);
        assert_eq!(
            validate_axion_slice(core::ptr::null(), 2),
            AXION_INVALID_ARG
        );
        assert_eq!(validate_axion_slice(bad_utf8.as_ptr(), 0), AXION_OK);
    }

    #[test]
    fn nul_terminated_is_c_compatible() {
        assert_eq!(nul_terminated("abc"), b"abc\0");
        assert_eq!(nul_terminated("a\0b"), b"a\0");
        assert_eq!(nul_terminated(""), b"\0");
    }
}
