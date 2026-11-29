//! Mojang session verification for online-mode logins.
//!
//! Uses libcurl directly for the HTTPS request to the session server. The
//! response is a small JSON profile document; only the fields Axion needs are
//! parsed, without a JSON dependency.

use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::sync::OnceLock;
use std::time::Duration;

use axion_protocol::crypto::sha1;

const SESSION_URL: &str = "https://sessionserver.mojang.com/session/minecraft/hasJoined";
/// User-Agent sent to Mojang session endpoints.
const USER_AGENT: &str = concat!("Axion/", env!("CARGO_PKG_VERSION"));
const CURLOPT_WRITEDATA: c_int = 10_001;
const CURLOPT_URL: c_int = 10_002;
const CURLOPT_USERAGENT: c_int = 10_018;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_CONNECTTIMEOUT_MS: c_int = 156;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_WRITEFUNCTION: c_int = 20_011;
const CURLOPT_NOSIGNAL: c_int = 99;
const CURLOPT_SSL_VERIFYPEER: c_int = 64;
const CURLOPT_SSL_VERIFYHOST: c_int = 81;
const CURLINFO_RESPONSE_CODE: c_int = 0x200_002;
const CURL_GLOBAL_DEFAULT: c_long = 3;
/// Session responses are a few kilobytes at most; cap allocations from the peer.
const MAX_RESPONSE_BODY: usize = 1024 * 1024;
/// Maximum number of characters kept in a disconnect reason or kick message.
pub const MAX_DISCONNECT_REASON_CHARS: usize = 256;
/// Maximum number of upstream detail characters kept in a session error.
pub const MAX_SESSION_DETAIL_CHARS: usize = 120;
/// Maximum Minecraft username length in characters.
pub const MAX_USERNAME_LEN: usize = 16;
const FALLBACK_DISCONNECT_REASON: &str = "disconnected";

#[link(name = "curl")]
extern "C" {
    fn curl_global_init(flags: c_long) -> c_int;
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_setopt(handle: *mut c_void, option: c_int, ...) -> c_int;
    fn curl_easy_perform(handle: *mut c_void) -> c_int;
    fn curl_easy_getinfo(handle: *mut c_void, info: c_int, ...) -> c_int;
    fn curl_easy_cleanup(handle: *mut c_void);
    fn curl_easy_strerror(code: c_int) -> *const c_char;
}

/// A property returned in a verified Mojang profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MojangProperty {
    pub name: String,
    pub value: String,
    pub signature: Option<String>,
}

/// Verified player identity returned by the session server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MojangProfile {
    pub uuid: [u8; 16],
    pub username: String,
    pub properties: Vec<MojangProperty>,
}

/// Removes control characters and caps a disconnect reason for the wire.
///
/// The result is single-line, NUL-free, and at most
/// [`MAX_DISCONNECT_REASON_CHARS`] characters so a malformed upstream error
/// cannot inject newlines into logs or kick messages.
pub fn sanitize_disconnect_reason(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_DISCONNECT_REASON_CHARS));
    let mut count = 0usize;
    for ch in input.chars() {
        if count >= MAX_DISCONNECT_REASON_CHARS {
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
        count += 1;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        FALLBACK_DISCONNECT_REASON.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Formats a bounded, single-line error for a failed Mojang session request.
///
/// Upstream detail is sanitized and clipped to [`MAX_SESSION_DETAIL_CHARS`]
/// (and to the remaining room in a [`MAX_DISCONNECT_REASON_CHARS`] message), so
/// this is safe to use directly as a kick reason or a log line.
pub fn session_failure_message(status: i64, detail: &str) -> String {
    let base = format!("session server returned HTTP {status}");
    let detail = sanitize_disconnect_reason(&redact_secrets(detail));
    if detail == FALLBACK_DISCONNECT_REASON {
        return base;
    }
    let room = MAX_DISCONNECT_REASON_CHARS
        .saturating_sub(base.chars().count() + 2)
        .min(MAX_SESSION_DETAIL_CHARS);
    if room == 0 {
        return sanitize_disconnect_reason(&base);
    }
    let clipped: String = detail.chars().take(room).collect();
    format!("{base}: {clipped}")
}

/// Formats a bounded "try again later" message for throttles and backoff.
///
/// The wait is rounded up to whole seconds and capped at one day. `action` is
/// sanitized, so peer-controlled text cannot inject newlines or grow the kick.
pub fn retry_after_message(action: &str, retry_after: Duration) -> String {
    let seconds = retry_after.as_secs().clamp(1, 24 * 60 * 60);
    let action = sanitize_disconnect_reason(&redact_secrets(action));
    let action = if action == FALLBACK_DISCONNECT_REASON {
        "try again".to_owned()
    } else {
        action
    };
    sanitize_disconnect_reason(&format!("{action}; retry in {seconds}s"))
}

/// Derives the offline-mode UUID for a username from `OfflinePlayer:<name>`.
///
/// This is the same digest used by the protocol and is provided here so gates
/// and login code can obtain a player's identity without trusting a UUID sent
/// by the client.
pub fn offline_uuid(username: &str) -> [u8; 16] {
    axion_protocol::offline_uuid(username)
}

/// Parses a canonical dashed or compact hex player UUID.
///
/// Returns `None` for any other length, misplaced dash, or non-hex character.
/// Mojang's session responses use the canonical dashed form.
pub fn parse_player_uuid(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    let dashes = [8usize, 13, 18, 23];
    let valid = match bytes.len() {
        32 => bytes.iter().all(u8::is_ascii_hexdigit),
        36 => bytes.iter().enumerate().all(|(index, byte)| {
            dashes.contains(&index) == (*byte == b'-')
                && (dashes.contains(&index) || byte.is_ascii_hexdigit())
        }),
        _ => false,
    };
    if valid {
        hex_uuid(text)
    } else {
        None
    }
}

/// Redacts likely credentials and auth URLs before a string is logged.
///
/// This is intentionally conservative: query strings on Mojang session URLs,
/// bearer tokens, sensitive `key=value` pairs, and long hex blobs are replaced
/// with `<redacted>`.
pub fn redact_secrets(input: &str) -> String {
    input
        .split_whitespace()
        .map(|token| {
            if token.contains("sessionserver.mojang.com") || token.contains("hasJoined?") {
                let base = token.split('?').next().unwrap_or(token);
                return format!("{base}?<redacted>");
            }
            if let Some((key, value)) = token.split_once('=') {
                let lower = key.to_ascii_lowercase();
                if [
                    "token",
                    "secret",
                    "password",
                    "authorization",
                    "hash",
                    "key",
                ]
                .iter()
                .any(|needle| lower.contains(needle))
                {
                    return format!("{key}=<redacted>");
                }
                if value.len() >= 32 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return format!("{key}=<redacted>");
                }
            }
            if token.len() >= 32 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                "<redacted>".to_owned()
            } else {
                token.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks that Mojang profile properties are safe to forward to clients.
///
/// Unknown property names are allowed but ignored by callers; a `textures`
/// property must carry a non-empty signed value.
pub fn validate_properties(profile: &MojangProfile) -> Result<(), String> {
    for property in &profile.properties {
        if property.name.len() > 64 || property.value.len() > 16 * 1024 {
            return Err("session profile property is too large".to_owned());
        }
        if property.name == "textures" {
            if property.value.is_empty() || property.signature.as_deref().unwrap_or("").is_empty() {
                return Err("textures property is missing value or signature".to_owned());
            }
            if !property
                .value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            {
                return Err("textures property is not base64".to_owned());
            }
        }
    }
    Ok(())
}

static CURL_READY: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_curl() -> Result<(), String> {
    CURL_READY
        .get_or_init(|| {
            // SAFETY: `curl_global_init` takes no borrowed pointers.
            let status = unsafe { curl_global_init(CURL_GLOBAL_DEFAULT) };
            if status == 0 {
                Ok(())
            } else {
                Err(format!("libcurl global init failed with code {status}"))
            }
        })
        .clone()
}

/// Owned libcurl easy handle. Every `setopt` call is checked, and the handle is
/// cleaned up on every path (including errors) through `Drop`.
struct Easy(*mut c_void);

impl Easy {
    fn new() -> Result<Self, String> {
        // SAFETY: `curl_easy_init` returns either null or an owned easy handle.
        let handle = unsafe { curl_easy_init() };
        if handle.is_null() {
            Err("could not create HTTP client".to_owned())
        } else {
            Ok(Self(handle))
        }
    }

    fn set_long(&self, option: c_int, value: c_long) -> Result<(), String> {
        // SAFETY: `value` is a `long`, which is what libcurl expects for these
        // numeric options; the handle outlives the call.
        self.check(unsafe { curl_easy_setopt(self.0, option, value) })
    }

    fn set_pointer<T>(&self, option: c_int, value: *const T) -> Result<(), String> {
        // SAFETY: the pointee is owned by the caller and lives until `perform`.
        self.check(unsafe { curl_easy_setopt(self.0, option, value) })
    }

    fn set_callback(
        &self,
        option: c_int,
        callback: unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize,
    ) -> Result<(), String> {
        // SAFETY: function pointers have the same ABI as a data pointer on the
        // platforms libcurl supports, and libcurl stores it for `perform`.
        let callback: *const c_void = callback as *const c_void;
        self.check(unsafe { curl_easy_setopt(self.0, option, callback) })
    }

    fn perform(&self) -> Result<(), String> {
        self.check(unsafe { curl_easy_perform(self.0) })
            .map_err(|error| format!("session request failed: {error}"))
    }

    fn response_code(&self) -> Result<c_long, String> {
        let mut status: c_long = 0;
        // SAFETY: `status` is a writable `long` that lives for the call.
        let code = unsafe {
            curl_easy_getinfo(self.0, CURLINFO_RESPONSE_CODE, &mut status as *mut c_long)
        };
        self.check(code)?;
        Ok(status)
    }

    fn check(&self, code: c_int) -> Result<(), String> {
        if code == 0 {
            Ok(())
        } else {
            // SAFETY: libcurl returns a static NUL-terminated error message.
            let message = unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
                .to_string_lossy()
                .into_owned();
            Err(format!("libcurl error {code}: {message}"))
        }
    }
}

impl Drop for Easy {
    fn drop(&mut self) {
        // SAFETY: each handle is created once in `Easy::new` and freed here.
        unsafe { curl_easy_cleanup(self.0) };
    }
}

/// Verifies `username` with Mojang's `hasJoined` endpoint.
///
/// `server_id` is the random id from the Encryption Begin packet, `secret` is
/// the decrypted shared secret and `public_key` is the DER-encoded public key
/// sent to the client. The server id hash follows the Java protocol: SHA-1 over
/// the three values, rendered as lowercase hexadecimal.
pub fn verify_session(
    username: &str,
    server_id: &str,
    secret: &[u8],
    public_key: &[u8],
) -> Result<MojangProfile, String> {
    ensure_curl()?;
    let digest = sha1(&[server_id.as_bytes(), secret, public_key]);
    let server_hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let url = format!(
        "{SESSION_URL}?username={}&serverId={server_hash}",
        url_encode(username)
    );
    let url = CString::new(url).map_err(|_| "session URL contains a NUL byte".to_owned())?;
    let agent = CString::new(USER_AGENT).map_err(|_| "invalid user agent".to_owned())?;

    let handle = Easy::new()?;
    let mut body = Vec::new();
    handle.set_pointer(CURLOPT_URL, url.as_ptr())?;
    handle.set_pointer(CURLOPT_USERAGENT, agent.as_ptr())?;
    handle.set_long(CURLOPT_FOLLOWLOCATION, 1)?;
    handle.set_long(CURLOPT_NOSIGNAL, 1)?;
    // Mojang's endpoint must present a valid, trusted TLS certificate.
    handle.set_long(CURLOPT_SSL_VERIFYPEER, 1)?;
    handle.set_long(CURLOPT_SSL_VERIFYHOST, 2)?;
    handle.set_long(CURLOPT_TIMEOUT_MS, 10_000)?;
    handle.set_long(CURLOPT_CONNECTTIMEOUT_MS, 5_000)?;
    handle.set_callback(CURLOPT_WRITEFUNCTION, write_callback)?;
    handle.set_pointer(
        CURLOPT_WRITEDATA,
        &mut body as *mut Vec<u8> as *const Vec<u8>,
    )?;
    handle.perform()?;
    let status = handle.response_code()?;

    if status != 200 {
        // The helper redacts before bounding: a secret must never survive into
        // a kick or log line.
        let detail = String::from_utf8_lossy(&body);
        return Err(session_failure_message(status as i64, &detail));
    }
    let text = String::from_utf8(body).map_err(|_| "session response is not UTF-8".to_owned())?;
    parse_profile(&text)
}

/// Minimal parser for the session server's profile JSON.
fn parse_profile(json: &str) -> Result<MojangProfile, String> {
    let id = find_string(json, "id").ok_or_else(|| "session response has no id".to_owned())?;
    let username =
        find_string(json, "name").ok_or_else(|| "session response has no name".to_owned())?;
    let uuid = hex_uuid(&id).ok_or_else(|| "session response has an invalid id".to_owned())?;
    let properties = parse_properties(json);
    let profile = MojangProfile {
        uuid,
        username,
        properties,
    };
    validate_properties(&profile)?;
    Ok(profile)
}

fn parse_properties(json: &str) -> Vec<MojangProperty> {
    let Some(key) = json.find("\"properties\"") else {
        return Vec::new();
    };
    let bytes = json.as_bytes();
    let mut pos = key + "\"properties\"".len();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b':' {
        return Vec::new();
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'[' {
        return Vec::new();
    }
    let mut properties = Vec::new();
    let mut depth = 1usize;
    let mut object_start = None;
    let mut in_string = false;
    let mut escaped = false;
    for index in pos + 1..bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => {
                if depth == 1 {
                    object_start = Some(index);
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 1 {
                    if let Some(start) = object_start.take() {
                        let object = &json[start..=index];
                        if let (Some(name), Some(value)) =
                            (find_string(object, "name"), find_string(object, "value"))
                        {
                            properties.push(MojangProperty {
                                name,
                                value,
                                signature: find_string(object, "signature"),
                            });
                        }
                    }
                }
            }
            b']' if depth == 1 => break,
            _ => {}
        }
    }
    properties
}

/// Finds a string field by key at the current object's depth and decodes JSON
/// escapes. Strings inside nested objects or inside other string values cannot
/// be mistaken for the key.
fn find_string(json: &str, key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut pos = 0usize;
    let mut depth = 0usize;
    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => {
                let (candidate, consumed) = parse_json_string(&json[pos..])?;
                if depth == 1 && candidate == key {
                    let mut cursor = pos + consumed;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    if bytes.get(cursor) != Some(&b':') {
                        return None;
                    }
                    cursor += 1;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    return parse_json_string(&json[cursor..]).map(|(value, _)| value);
                }
                pos += consumed;
            }
            b'{' | b'[' => {
                depth += 1;
                pos += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    None
}

fn parse_json_string(input: &str) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut pos = 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Some((out, pos + 1)),
            b'\\' => {
                let escaped = *bytes.get(pos + 1)?;
                match escaped {
                    b'"' => {
                        out.push('"');
                        pos += 2;
                    }
                    b'\\' => {
                        out.push('\\');
                        pos += 2;
                    }
                    b'/' => {
                        out.push('/');
                        pos += 2;
                    }
                    b'b' => {
                        out.push('\u{0008}');
                        pos += 2;
                    }
                    b'f' => {
                        out.push('\u{000c}');
                        pos += 2;
                    }
                    b'n' => {
                        out.push('\n');
                        pos += 2;
                    }
                    b'r' => {
                        out.push('\r');
                        pos += 2;
                    }
                    b't' => {
                        out.push('\t');
                        pos += 2;
                    }
                    b'u' => {
                        let first = parse_hex4(input.get(pos + 2..pos + 6)?)?;
                        pos += 6;
                        let code = if (0xd800..=0xdbff).contains(&first) {
                            if input.get(pos..pos + 2)? != "\\u" {
                                return None;
                            }
                            let second = parse_hex4(input.get(pos + 2..pos + 6)?)?;
                            if !(0xdc00..=0xdfff).contains(&second) {
                                return None;
                            }
                            pos += 6;
                            0x1_0000 + (((first as u32 - 0xd800) << 10) | (second as u32 - 0xdc00))
                        } else {
                            first as u32
                        };
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            byte if byte < 0x20 => return None,
            _ => {
                let ch = input[pos..].chars().next()?;
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    None
}

fn parse_hex4(value: &str) -> Option<u16> {
    if value.len() != 4 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(value, 16).ok()
}

fn hex_uuid(value: &str) -> Option<[u8; 16]> {
    let compact: String = value.chars().filter(|ch| *ch != '-').collect();
    if compact.len() != 32 {
        return None;
    }
    let mut uuid = [0u8; 16];
    for (index, chunk) in compact.as_bytes().chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        uuid[index] = u8::from_str_radix(text, 16).ok()?;
    }
    Some(uuid)
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Callback used by libcurl to append response bytes to a `Vec<u8>`.
unsafe extern "C" fn write_callback(
    ptr: *mut c_char,
    size: usize,
    count: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(total) = size.checked_mul(count) else {
        return 0;
    };
    if ptr.is_null() || userdata.is_null() {
        return 0;
    }
    // SAFETY: libcurl supplies a readable buffer of `total` bytes and the
    // caller supplied a writable `Vec<u8>` through `CURLOPT_WRITEDATA`.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), total) };
    // SAFETY: `userdata` is the `&mut Vec<u8>` passed to `curl_easy_setopt`
    // and is still alive while `curl_easy_perform` runs.
    let body = unsafe { &mut *userdata.cast::<Vec<u8>>() };
    // Returning a short write aborts the transfer with CURLE_WRITE_ERROR
    // instead of letting a hostile endpoint exhaust server memory.
    if total > MAX_RESPONSE_BODY.saturating_sub(body.len()) {
        return 0;
    }
    body.extend_from_slice(bytes);
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_profile() {
        let json = r#"{"id":"f84c6a79-5795-4618-b8a5-c6f838b1f0d8","name":"Notch","properties":[{"name":"textures","value":"abc==","signature":"sig=="}]}"#;
        let profile = parse_profile(json).unwrap();
        assert_eq!(profile.username, "Notch");
        assert_eq!(profile.uuid[0], 0xf8);
        assert_eq!(profile.properties.len(), 1);
        assert_eq!(profile.properties[0].signature.as_deref(), Some("sig=="));
    }

    #[test]
    fn decodes_json_escapes() {
        let (value, used) = parse_json_string(r#""A\u0062c\n""#).unwrap();
        assert_eq!(value, "Abc\n");
        assert_eq!(used, 12);
    }

    #[test]
    fn url_encoding_keeps_unreserved_bytes() {
        assert_eq!(url_encode("A b~c"), "A%20b~c");
    }

    #[test]
    fn parser_ignores_nested_keys() {
        let json = r#"{"id":"abc","name":"Notch","properties":[{"name":"fake","value":"x"}]}"#;
        assert_eq!(find_string(json, "name").as_deref(), Some("Notch"));
        assert_eq!(find_string(json, "id").as_deref(), Some("abc"));
    }

    #[test]
    fn surrogate_pairs_are_validated() {
        assert_eq!(parse_json_string(r#""\ud83d\ude00""#).unwrap().0, "😀");
        assert!(parse_json_string(r#""\ud800\ud800""#).is_none());
        assert!(parse_json_string(r#""\udc00""#).is_none());
    }

    #[test]
    fn libcurl_options_are_accepted() {
        ensure_curl().unwrap();
        let handle = Easy::new().unwrap();
        let url =
            CString::new("https://sessionserver.mojang.com/session/minecraft/hasJoined").unwrap();
        let agent = CString::new("Axion-test").unwrap();
        let mut sink = Vec::new();
        assert!(handle.set_pointer(CURLOPT_URL, url.as_ptr()).is_ok());
        assert!(handle
            .set_pointer(CURLOPT_USERAGENT, agent.as_ptr())
            .is_ok());
        assert!(handle.set_long(CURLOPT_FOLLOWLOCATION, 1).is_ok());
        assert!(handle.set_long(CURLOPT_NOSIGNAL, 1).is_ok());
        assert!(handle.set_long(CURLOPT_SSL_VERIFYPEER, 1).is_ok());
        assert!(handle.set_long(CURLOPT_SSL_VERIFYHOST, 2).is_ok());
        assert!(handle.set_long(CURLOPT_TIMEOUT_MS, 10_000).is_ok());
        assert!(handle.set_long(CURLOPT_CONNECTTIMEOUT_MS, 5_000).is_ok());
        assert!(handle
            .set_callback(CURLOPT_WRITEFUNCTION, write_callback)
            .is_ok());
        assert!(handle
            .set_pointer(
                CURLOPT_WRITEDATA,
                &mut sink as *mut Vec<u8> as *const Vec<u8>
            )
            .is_ok());
        assert_eq!(handle.response_code().unwrap(), 0);
    }

    #[test]
    fn response_body_is_capped() {
        let mut sink = Vec::new();
        let chunk = [7u8; 8];
        let written = unsafe {
            write_callback(
                chunk.as_ptr().cast_mut().cast(),
                1,
                chunk.len(),
                &mut sink as *mut Vec<u8> as *mut c_void,
            )
        };
        assert_eq!(written, chunk.len());
        assert_eq!(sink, chunk);

        let oversized = vec![0u8; MAX_RESPONSE_BODY + 1];
        let rejected = unsafe {
            write_callback(
                oversized.as_ptr().cast_mut().cast(),
                1,
                oversized.len(),
                &mut sink as *mut Vec<u8> as *mut c_void,
            )
        };
        assert_eq!(rejected, 0);
        assert_eq!(sink.len(), chunk.len());
    }

    #[test]
    fn disconnect_reasons_are_single_line_and_bounded() {
        assert_eq!(sanitize_disconnect_reason("bad\nname\u{0000}"), "bad name");
        assert_eq!(sanitize_disconnect_reason(""), "disconnected");
        let long = "x".repeat(500);
        assert_eq!(sanitize_disconnect_reason(&long).len(), 256);
    }

    #[test]
    fn log_redaction_hides_tokens_and_auth_urls() {
        let input = "GET https://sessionserver.mojang.com/session/minecraft/hasJoined?username=Notch&serverId=0123456789abcdef0123456789abcdef token=0123456789abcdef0123456789abcdef Bearer 0123456789abcdef0123456789abcdef";
        let redacted = redact_secrets(input);
        assert!(redacted.contains("hasJoined?<redacted>"));
        assert!(redacted.contains("token=<redacted>"));
        assert!(!redacted.contains("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn profile_properties_are_validated() {
        let mut profile = parse_profile(
            r#"{"id":"f84c6a79-5795-4618-b8a5-c6f838b1f0d8","name":"Notch","properties":[{"name":"textures","value":"abc==","signature":"sig=="}]}"#,
        )
        .unwrap();
        assert!(validate_properties(&profile).is_ok());
        profile.properties[0].signature = None;
        assert!(validate_properties(&profile).is_err());
    }

    #[test]
    fn offline_uuid_matches_known_vector() {
        let uuid = offline_uuid("Notch");
        let hex: String = uuid.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex, "b50ad385829d3141a2167e7d7539ba7f");
        assert_eq!(hex_uuid("b50ad385-829d-3141-a216-7e7d7539ba7f"), Some(uuid));
    }

    #[test]
    fn user_agent_matches_version_constant() {
        assert_eq!(USER_AGENT, concat!("Axion/", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn player_uuid_text_is_validated() {
        assert_eq!(
            parse_player_uuid("f84c6a79-5795-4618-b8a5-c6f838b1f0d8"),
            hex_uuid("f84c6a7957954618b8a5c6f838b1f0d8")
        );
        assert!(parse_player_uuid("f84c6a7957954618b8a5c6f838b1f0d8").is_some());
        assert!(parse_player_uuid("f84c6a79-57954618-b8a5-c6f8-38b1f0d8").is_none());
        assert!(parse_player_uuid("f84c6a79-5795-4618-b8a5-c6f838b1f0d").is_none());
        assert!(parse_player_uuid("not-a-uuid").is_none());
    }

    #[test]
    fn session_failure_messages_are_bounded_and_single_line() {
        let detail = format!("bad\n{}", "x".repeat(1_000));
        let message = session_failure_message(429, &detail);
        assert!(message.starts_with("session server returned HTTP 429: "));
        assert!(message.chars().count() <= MAX_DISCONNECT_REASON_CHARS);
        assert!(!message.contains('\n'));
        assert_eq!(
            session_failure_message(500, ""),
            "session server returned HTTP 500"
        );
        assert_eq!(
            session_failure_message(500, "token=0123456789abcdef0123456789abcdef"),
            "session server returned HTTP 500: token=<redacted>"
        );
    }

    #[test]
    fn retry_after_messages_are_bounded() {
        let message = retry_after_message("too many login attempts", Duration::from_secs(90));
        assert_eq!(message, "too many login attempts; retry in 90s");
        assert_eq!(
            retry_after_message("", Duration::ZERO),
            "try again; retry in 1s"
        );
        assert_eq!(
            retry_after_message("blocked", Duration::from_secs(u64::MAX)),
            "blocked; retry in 86400s"
        );
        let hostile = format!("x\n{}", "y".repeat(1_000));
        let bounded = retry_after_message(&hostile, Duration::from_secs(2));
        assert!(bounded.chars().count() <= MAX_DISCONNECT_REASON_CHARS);
        assert!(!bounded.contains('\n'));
    }

    #[test]
    fn sanitize_constants_match_behavior() {
        assert_eq!(MAX_DISCONNECT_REASON_CHARS, 256);
        let long = "z".repeat(MAX_DISCONNECT_REASON_CHARS + 1);
        assert_eq!(
            sanitize_disconnect_reason(&long).len(),
            MAX_DISCONNECT_REASON_CHARS
        );
        assert_eq!(
            sanitize_disconnect_reason("\u{0000}"),
            FALLBACK_DISCONNECT_REASON
        );
    }
}
