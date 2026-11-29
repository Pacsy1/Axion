//! Small, well-documented helpers for crossing the C ABI boundary.
//!
//! These are the only places in the crate that construct borrowed slices from
//! raw pointers. Callers must uphold the lifetime and validity requirements
//! described on each function.

use crate::abi::{AxionBytes, AxionStr};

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
    if s.ptr.is_null() || s.len == 0 {
        return "";
    }
    let bytes = unsafe { core::slice::from_raw_parts(s.ptr, s.len as usize) };
    core::str::from_utf8(bytes).unwrap_or("")
}

/// Borrows ABI bytes as a byte slice.
///
/// # Safety
/// `s.ptr` must be non-null (or `s.len` must be zero) and valid for reads of
/// `s.len` bytes for the returned lifetime.
pub unsafe fn bytes_from_axion<'a>(s: AxionBytes) -> &'a [u8] {
    if s.ptr.is_null() || s.len == 0 {
        return &[];
    }
    unsafe { core::slice::from_raw_parts(s.ptr, s.len as usize) }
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
    fn nul_terminated_is_c_compatible() {
        assert_eq!(nul_terminated("abc"), b"abc\0");
        assert_eq!(nul_terminated("a\0b"), b"a\0");
        assert_eq!(nul_terminated(""), b"\0");
    }
}
