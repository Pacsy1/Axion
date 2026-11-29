//! Minimal OpenSSL-backed cryptography for Minecraft Java login.
//!
//! Axion needs four primitives for online mode: RSA key generation/decryption,
//! AES-128-CFB8 packet ciphers, and SHA-1 for the Mojang server id hash. All of
//! them are provided by the system OpenSSL library through direct FFI, so no
//! Rust crypto crates are required.

use std::ffi::{c_int, c_uint, c_void};
use std::ptr::{self, NonNull};

#[repr(C)]
struct RSA {
    _private: [u8; 0],
}

#[repr(C)]
struct BIGNUM {
    _private: [u8; 0],
}

#[repr(C)]
struct EVP_CIPHER_CTX {
    _private: [u8; 0],
}

#[repr(C)]
struct EVP_CIPHER {
    _private: [u8; 0],
}

#[repr(C)]
struct EVP_MD {
    _private: [u8; 0],
}

#[link(name = "crypto")]
extern "C" {
    fn BN_new() -> *mut BIGNUM;
    fn BN_set_word(bn: *mut BIGNUM, value: c_ulong) -> c_int;
    fn BN_free(bn: *mut BIGNUM);

    fn RSA_new() -> *mut RSA;
    fn RSA_generate_key_ex(
        rsa: *mut RSA,
        bits: c_int,
        exponent: *const BIGNUM,
        callback: *mut c_void,
    ) -> c_int;
    fn RSA_size(rsa: *const RSA) -> c_int;
    fn RSA_private_decrypt(
        flen: c_int,
        from: *const u8,
        to: *mut u8,
        rsa: *mut RSA,
        padding: c_int,
    ) -> c_int;
    fn RSA_public_encrypt(
        flen: c_int,
        from: *const u8,
        to: *mut u8,
        rsa: *mut RSA,
        padding: c_int,
    ) -> c_int;
    fn RSA_free(rsa: *mut RSA);
    fn i2d_RSA_PUBKEY(rsa: *const RSA, out: *mut *mut u8) -> c_int;

    fn EVP_CIPHER_CTX_new() -> *mut EVP_CIPHER_CTX;
    fn EVP_CIPHER_CTX_free(ctx: *mut EVP_CIPHER_CTX);
    fn EVP_CIPHER_CTX_set_padding(ctx: *mut EVP_CIPHER_CTX, padding: c_int) -> c_int;
    fn EVP_aes_128_cfb8() -> *const EVP_CIPHER;
    fn EVP_EncryptInit_ex(
        ctx: *mut EVP_CIPHER_CTX,
        cipher: *const EVP_CIPHER,
        engine: *mut c_void,
        key: *const u8,
        iv: *const u8,
    ) -> c_int;
    fn EVP_EncryptUpdate(
        ctx: *mut EVP_CIPHER_CTX,
        out: *mut u8,
        out_len: *mut c_int,
        input: *const u8,
        input_len: c_int,
    ) -> c_int;
    fn EVP_DecryptInit_ex(
        ctx: *mut EVP_CIPHER_CTX,
        cipher: *const EVP_CIPHER,
        engine: *mut c_void,
        key: *const u8,
        iv: *const u8,
    ) -> c_int;
    fn EVP_DecryptUpdate(
        ctx: *mut EVP_CIPHER_CTX,
        out: *mut u8,
        out_len: *mut c_int,
        input: *const u8,
        input_len: c_int,
    ) -> c_int;

    fn EVP_sha1() -> *const EVP_MD;
    fn EVP_Digest(
        data: *const c_void,
        count: usize,
        md: *mut u8,
        size: *mut c_uint,
        kind: *const EVP_MD,
        engine: *mut c_void,
    ) -> c_int;
}

use std::os::raw::c_ulong;

const RSA_PKCS1_PADDING: c_int = 1;
const OPENSSL_SUCCESS: c_int = 1;
const RSA_BITS: c_int = 1024;

/// A server-side 1024-bit RSA key pair used for the encryption handshake.
pub struct RsaKeyPair {
    rsa: NonNull<RSA>,
    /// DER-encoded X.509 `SubjectPublicKeyInfo`, as required by `Encryption Begin`.
    pub public_der: Vec<u8>,
}

// SAFETY: OpenSSL RSA operations on an immutable key are thread-safe, and the
// server always accesses this key through a mutex.
unsafe impl Send for RsaKeyPair {}
unsafe impl Sync for RsaKeyPair {}

impl RsaKeyPair {
    /// Generates a fresh RSA key pair.
    pub fn generate() -> Result<Self, String> {
        // SAFETY: `BN_new` returns either null or an owned BIGNUM.
        let exponent = unsafe { BN_new() };
        if exponent.is_null() {
            return Err("could not allocate RSA exponent".to_owned());
        }
        // SAFETY: `exponent` is a live BIGNUM for this call.
        if unsafe { BN_set_word(exponent, 65_537) } != OPENSSL_SUCCESS {
            // SAFETY: `exponent` was allocated above and is not used afterwards.
            unsafe { BN_free(exponent) };
            return Err("could not set RSA exponent".to_owned());
        }
        // SAFETY: `RSA_new` returns either null or an owned RSA key.
        let raw = unsafe { RSA_new() };
        if raw.is_null() {
            // SAFETY: see above.
            unsafe { BN_free(exponent) };
            return Err("could not allocate RSA key".to_owned());
        }
        // SAFETY: both pointers are live and the callback is intentionally absent.
        let generated = unsafe { RSA_generate_key_ex(raw, RSA_BITS, exponent, ptr::null_mut()) };
        // SAFETY: the exponent is no longer needed after key generation.
        unsafe { BN_free(exponent) };
        if generated != OPENSSL_SUCCESS {
            // SAFETY: `raw` was allocated above.
            unsafe { RSA_free(raw) };
            return Err("could not generate RSA key".to_owned());
        }
        let rsa = unsafe { NonNull::new_unchecked(raw) };

        // SAFETY: a null output pointer asks OpenSSL for the encoded length only.
        let der_len = unsafe { i2d_RSA_PUBKEY(rsa.as_ptr(), ptr::null_mut()) };
        if der_len <= 0 {
            // SAFETY: `rsa` is owned by this function until it is returned.
            unsafe { RSA_free(rsa.as_ptr()) };
            return Err("could not encode RSA public key".to_owned());
        }
        let mut public_der = vec![0u8; der_len as usize];
        let mut cursor = public_der.as_mut_ptr();
        // SAFETY: `public_der` has room for `der_len` bytes and OpenSSL advances
        // `cursor` while writing into it.
        let written = unsafe { i2d_RSA_PUBKEY(rsa.as_ptr(), &mut cursor) };
        if written != der_len {
            // SAFETY: see above.
            unsafe { RSA_free(rsa.as_ptr()) };
            return Err("could not encode RSA public key".to_owned());
        }
        Ok(Self { rsa, public_der })
    }

    /// Encrypts one PKCS#1 v1.5 block with the public key.
    pub fn encrypt_public(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        // SAFETY: `self.rsa` is live for as long as this value exists.
        let size = unsafe { RSA_size(self.rsa.as_ptr()) };
        if size <= 11 || plaintext.len() > (size - 11) as usize {
            return Err("plaintext is too large for RSA encryption".to_owned());
        }
        let mut out = vec![0u8; size as usize];
        // SAFETY: both buffers are live and sized for one RSA block.
        let len = unsafe {
            RSA_public_encrypt(
                plaintext.len() as c_int,
                plaintext.as_ptr(),
                out.as_mut_ptr(),
                self.rsa.as_ptr(),
                RSA_PKCS1_PADDING,
            )
        };
        if len <= 0 {
            return Err("RSA encryption failed".to_owned());
        }
        out.truncate(len as usize);
        Ok(out)
    }

    /// Decrypts one PKCS#1 v1.5 ciphertext block with the private key.
    pub fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        // SAFETY: `self.rsa` is live for as long as this value exists.
        let size = unsafe { RSA_size(self.rsa.as_ptr()) };
        if size <= 0 || ciphertext.len() != size as usize {
            return Err(format!(
                "invalid RSA ciphertext length {} (expected {size})",
                ciphertext.len()
            ));
        }
        let mut out = vec![0u8; size as usize];
        // SAFETY: both buffers are live and have at least `size` bytes.
        let len = unsafe {
            RSA_private_decrypt(
                ciphertext.len() as c_int,
                ciphertext.as_ptr(),
                out.as_mut_ptr(),
                self.rsa.as_ptr(),
                RSA_PKCS1_PADDING,
            )
        };
        if len <= 0 {
            return Err("RSA decryption failed".to_owned());
        }
        out.truncate(len as usize);
        Ok(out)
    }
}

impl Drop for RsaKeyPair {
    fn drop(&mut self) {
        // SAFETY: each key is freed exactly once.
        unsafe { RSA_free(self.rsa.as_ptr()) };
    }
}

/// Stream cipher pair for one encrypted TCP connection.
///
/// Minecraft uses AES-128-CFB8 in both directions, with an all-zero IV and
/// separate cipher states for inbound and outbound traffic.
pub struct CipherStream {
    encrypt: NonNull<EVP_CIPHER_CTX>,
    decrypt: NonNull<EVP_CIPHER_CTX>,
}

// SAFETY: all access to a `CipherStream` is serialized by the owning
// connection's mutex; the contexts are never used from two threads at once.
unsafe impl Send for CipherStream {}

impl CipherStream {
    /// Creates a new pair of cipher states from a 16-byte shared secret.
    pub fn new(key: &[u8]) -> Result<Self, String> {
        if key.len() != 16 {
            return Err(format!("invalid AES key length {}", key.len()));
        }
        let iv = [0u8; 16];
        // SAFETY: cipher contexts are independent and live until dropped.
        let encrypt = unsafe { EVP_CIPHER_CTX_new() };
        let decrypt = unsafe { EVP_CIPHER_CTX_new() };
        if encrypt.is_null() || decrypt.is_null() {
            if !encrypt.is_null() {
                unsafe { EVP_CIPHER_CTX_free(encrypt) };
            }
            if !decrypt.is_null() {
                unsafe { EVP_CIPHER_CTX_free(decrypt) };
            }
            return Err("could not allocate AES contexts".to_owned());
        }
        let encrypt = unsafe { NonNull::new_unchecked(encrypt) };
        let decrypt = unsafe { NonNull::new_unchecked(decrypt) };
        let cipher = unsafe { EVP_aes_128_cfb8() };

        // SAFETY: all pointers are live and `key`/`iv` have the required sizes.
        let init = unsafe {
            EVP_EncryptInit_ex(
                encrypt.as_ptr(),
                cipher,
                ptr::null_mut(),
                key.as_ptr(),
                iv.as_ptr(),
            )
        } == OPENSSL_SUCCESS
            && unsafe { EVP_CIPHER_CTX_set_padding(encrypt.as_ptr(), 0) } == OPENSSL_SUCCESS
            && unsafe {
                EVP_DecryptInit_ex(
                    decrypt.as_ptr(),
                    cipher,
                    ptr::null_mut(),
                    key.as_ptr(),
                    iv.as_ptr(),
                )
            } == OPENSSL_SUCCESS
            && unsafe { EVP_CIPHER_CTX_set_padding(decrypt.as_ptr(), 0) } == OPENSSL_SUCCESS;
        if !init {
            unsafe {
                EVP_CIPHER_CTX_free(encrypt.as_ptr());
                EVP_CIPHER_CTX_free(decrypt.as_ptr());
            }
            return Err("could not initialize AES-128-CFB8".to_owned());
        }
        Ok(Self { encrypt, decrypt })
    }

    /// Encrypts bytes in place on the outbound stream.
    pub fn encrypt(&mut self, data: &mut [u8]) -> Result<(), String> {
        self.update(self.encrypt.as_ptr(), true, data)
    }

    /// Decrypts bytes in place on the inbound stream.
    pub fn decrypt(&mut self, data: &mut [u8]) -> Result<(), String> {
        self.update(self.decrypt.as_ptr(), false, data)
    }

    fn update(
        &self,
        ctx: *mut EVP_CIPHER_CTX,
        encrypt: bool,
        data: &mut [u8],
    ) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > c_int::MAX as usize {
            return Err("cipher input is too large".to_owned());
        }
        let mut out = vec![0u8; data.len()];
        let mut out_len = 0;
        // SAFETY: `ctx` is live, and both buffers have room for `data.len()`
        // bytes. CFB8 is a stream mode and produces exactly that many bytes.
        let status = unsafe {
            if encrypt {
                EVP_EncryptUpdate(
                    ctx,
                    out.as_mut_ptr(),
                    &mut out_len,
                    data.as_ptr(),
                    data.len() as c_int,
                )
            } else {
                EVP_DecryptUpdate(
                    ctx,
                    out.as_mut_ptr(),
                    &mut out_len,
                    data.as_ptr(),
                    data.len() as c_int,
                )
            }
        };
        if status != OPENSSL_SUCCESS || out_len as usize != data.len() {
            return Err("AES update failed".to_owned());
        }
        data.copy_from_slice(&out);
        Ok(())
    }
}

impl Drop for CipherStream {
    fn drop(&mut self) {
        // SAFETY: each context is freed exactly once.
        unsafe {
            EVP_CIPHER_CTX_free(self.encrypt.as_ptr());
            EVP_CIPHER_CTX_free(self.decrypt.as_ptr());
        }
    }
}

/// Compares two byte strings without early exit.
///
/// Used for the four-byte verify token in the encryption handshake; a timing
/// difference there would leak the token one byte at a time.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut difference = (a.len() as u64) ^ (b.len() as u64);
    for index in 0..a.len().max(b.len()) {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        difference |= u64::from(left ^ right);
    }
    difference == 0
}

/// Computes a SHA-1 digest over the concatenated `parts`.
pub fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut input = Vec::with_capacity(parts.iter().map(|part| part.len()).sum());
    for part in parts {
        input.extend_from_slice(part);
    }
    let mut digest = [0u8; 20];
    let mut len = 0u32;
    // SAFETY: `input` and `digest` are live for the call; OpenSSL writes at
    // most 20 bytes to `digest` for SHA-1.
    let status = unsafe {
        EVP_Digest(
            input.as_ptr().cast(),
            input.len(),
            digest.as_mut_ptr(),
            &mut len,
            EVP_sha1(),
            ptr::null_mut(),
        )
    };
    debug_assert_eq!(status, OPENSSL_SUCCESS);
    debug_assert_eq!(len as usize, digest.len());
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsa_decrypt_roundtrip() {
        let key = RsaKeyPair::generate().unwrap();
        assert_eq!(key.public_der.len(), 162);
        let plaintext = b"minecraft shared secret";
        let ciphertext = key.encrypt_public(plaintext).unwrap();
        assert_eq!(key.decrypt(&ciphertext).unwrap(), plaintext);
    }

    #[test]
    fn aes_cfb8_roundtrip() {
        let mut cipher = CipherStream::new(&[42u8; 16]).unwrap();
        let mut outbound = b"hello from axion".to_vec();
        let expected = outbound.clone();
        cipher.encrypt(&mut outbound).unwrap();
        assert_ne!(outbound, expected);
        let mut inbound = outbound.clone();
        cipher.decrypt(&mut inbound).unwrap();
        assert_eq!(inbound, expected);
    }

    #[test]
    fn aes_cfb8_is_equivalent_byte_at_a_time() {
        let plaintext = b"stream ciphers must not care about chunk boundaries";
        let mut whole = plaintext.to_vec();
        CipherStream::new(&[9u8; 16])
            .unwrap()
            .encrypt(&mut whole)
            .unwrap();

        let mut chunked = plaintext.to_vec();
        let mut cipher = CipherStream::new(&[9u8; 16]).unwrap();
        for byte in chunked.iter_mut() {
            cipher.encrypt(std::slice::from_mut(byte)).unwrap();
        }
        assert_eq!(chunked, whole);

        let mut restored = chunked.clone();
        let mut cipher = CipherStream::new(&[9u8; 16]).unwrap();
        for byte in restored.iter_mut() {
            cipher.decrypt(std::slice::from_mut(byte)).unwrap();
        }
        assert_eq!(restored, plaintext);
    }

    #[test]
    fn rsa_rejects_wrong_ciphertext_length() {
        let key = RsaKeyPair::generate().unwrap();
        assert!(key.decrypt(&[0u8; 64]).is_err());
        assert!(key.encrypt_public(&[0u8; 200]).is_err());
    }

    #[test]
    fn constant_time_comparison_rejects_length_and_content_mismatch() {
        assert!(constant_time_eq(b"abcd", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abce"));
        assert!(!constant_time_eq(b"abcd", b"abc"));
    }

    #[test]
    fn sha1_matches_known_vector() {
        let digest = sha1(&[b"abc"]);
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }
}
