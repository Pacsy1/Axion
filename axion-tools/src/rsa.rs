//! Minimal client-side RSA helper for the encryption smoke scenario.
//!
//! The server generates an ephemeral 1024-bit key and sends its DER-encoded
//! X.509 `SubjectPublicKeyInfo`. This module parses that DER with libcrypto
//! (already required by `axion-protocol::crypto`) and applies PKCS#1 v1.5
//! encryption to the shared secret and verify token, exactly as a Java client
//! would. No Python or pip packages are involved.

use std::os::raw::{c_int, c_long};
use std::ptr;

#[repr(C)]
struct EvpPKey {
    _private: [u8; 0],
}

#[repr(C)]
struct Rsa {
    _private: [u8; 0],
}

#[link(name = "crypto")]
extern "C" {
    fn d2i_PUBKEY(key: *mut *mut EvpPKey, input: *mut *const u8, len: c_long) -> *mut EvpPKey;
    fn EVP_PKEY_free(key: *mut EvpPKey);
    fn EVP_PKEY_get1_RSA(key: *mut EvpPKey) -> *mut Rsa;
    fn RSA_size(rsa: *const Rsa) -> c_int;
    fn RSA_public_encrypt(
        flen: c_int,
        from: *const u8,
        to: *mut u8,
        rsa: *mut Rsa,
        padding: c_int,
    ) -> c_int;
    fn RSA_free(rsa: *mut Rsa);
}

const RSA_PKCS1_PADDING: c_int = 1;

/// Encrypts one PKCS#1 v1.5 block with a DER-encoded RSA public key.
pub fn encrypt_public_der(der: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    if plaintext.is_empty() || plaintext.len() > (c_int::MAX as usize) {
        return Err("invalid RSA plaintext length".to_owned());
    }
    // SAFETY: `d2i_PUBKEY` reads exactly `der.len()` bytes and returns either
    // null or an owned EVP_PKEY that is released below.
    let key = unsafe {
        let mut cursor = der.as_ptr();
        d2i_PUBKEY(ptr::null_mut(), &mut cursor, der.len() as c_long)
    };
    if key.is_null() {
        return Err("could not parse the server's DER public key".to_owned());
    }
    // SAFETY: `key` is a live EVP_PKEY from `d2i_PUBKEY`.
    let rsa = unsafe { EVP_PKEY_get1_RSA(key) };
    // SAFETY: the EVP_PKEY is no longer needed after obtaining its RSA key.
    unsafe { EVP_PKEY_free(key) };
    if rsa.is_null() {
        return Err("server public key is not an RSA key".to_owned());
    }
    // SAFETY: `rsa` is a live RSA key owned by this function until the end.
    let size = unsafe { RSA_size(rsa) };
    if size <= 11 || plaintext.len() > (size - 11) as usize {
        // SAFETY: the RSA key was allocated above and is not used afterwards.
        unsafe { RSA_free(rsa) };
        return Err(format!(
            "plaintext of {} bytes does not fit in a {size}-byte RSA block",
            plaintext.len()
        ));
    }
    let mut out = vec![0u8; size as usize];
    // SAFETY: both buffers are live and correctly sized for one RSA block.
    let written = unsafe {
        RSA_public_encrypt(
            plaintext.len() as c_int,
            plaintext.as_ptr(),
            out.as_mut_ptr(),
            rsa,
            RSA_PKCS1_PADDING,
        )
    };
    // SAFETY: the RSA key is released exactly once.
    unsafe { RSA_free(rsa) };
    if written <= 0 {
        return Err("RSA public encryption failed".to_owned());
    }
    out.truncate(written as usize);
    Ok(out)
}
