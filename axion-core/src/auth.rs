//! Mojang session verification for online-mode logins.
//!
//! Uses libcurl directly for the HTTPS request to the session server. The
//! response is a small JSON profile document; only the fields Axion needs are
//! parsed, without a JSON dependency.

use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::sync::OnceLock;

use axion_protocol::crypto::sha1;

const SESSION_URL: &str = "https://sessionserver.mojang.com/session/minecraft/hasJoined";
const CURLOPT_WRITEDATA: c_int = 10_001;
const CURLOPT_URL: c_int = 10_002;
const CURLOPT_USERAGENT: c_int = 10_018;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_CONNECTTIMEOUT_MS: c_int = 156;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_WRITEFUNCTION: c_int = 20_011;
const CURLOPT_NOSIGNAL: c_int = 99;
const CURLINFO_RESPONSE_CODE: c_int = 0x200_002;
const CURL_GLOBAL_DEFAULT: c_long = 3;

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
    let agent = CString::new(concat!("Axion/", env!("CARGO_PKG_VERSION")))
        .map_err(|_| "invalid user agent".to_owned())?;

    // SAFETY: `curl_easy_init` returns either null or an owned easy handle.
    let handle = unsafe { curl_easy_init() };
    if handle.is_null() {
        return Err("could not create HTTP client".to_owned());
    }
    let mut body = Vec::new();
    let mut status: c_long = 0;
    // SAFETY: all pointers passed through the variadic API are live until
    // `curl_easy_perform` returns, and option constants match libcurl's ABI.
    unsafe {
        curl_easy_setopt(handle, CURLOPT_URL, url.as_ptr());
        curl_easy_setopt(handle, CURLOPT_USERAGENT, agent.as_ptr());
        curl_easy_setopt(handle, CURLOPT_FOLLOWLOCATION, 1 as c_long);
        curl_easy_setopt(handle, CURLOPT_NOSIGNAL, 1 as c_long);
        curl_easy_setopt(handle, CURLOPT_TIMEOUT_MS, 10_000 as c_long);
        curl_easy_setopt(handle, CURLOPT_CONNECTTIMEOUT_MS, 5_000 as c_long);
        curl_easy_setopt(
            handle,
            CURLOPT_WRITEFUNCTION,
            write_callback as *const c_void,
        );
        curl_easy_setopt(handle, CURLOPT_WRITEDATA, &mut body as *mut Vec<u8>);
    }
    let code = unsafe { curl_easy_perform(handle) };
    if code != 0 {
        // SAFETY: libcurl returns a static NUL-terminated error message.
        let message = unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
            .to_string_lossy()
            .into_owned();
        unsafe { curl_easy_cleanup(handle) };
        return Err(format!("session request failed: {message}"));
    }
    // SAFETY: `status` is writable and lives until the call completes.
    unsafe { curl_easy_getinfo(handle, CURLINFO_RESPONSE_CODE, &mut status as *mut c_long) };
    unsafe { curl_easy_cleanup(handle) };

    if status != 200 {
        let detail = String::from_utf8_lossy(&body);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("session server returned HTTP {status}")
        } else {
            format!("session server returned HTTP {status}: {detail}")
        });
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
    Ok(MojangProfile {
        uuid,
        username,
        properties,
    })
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

/// Finds a top-level string field by key and decodes JSON escapes.
fn find_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = json.find(&needle)? + needle.len();
    let bytes = json.as_bytes();
    let mut pos = start;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b':' {
        return None;
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    parse_json_string(&json[pos..]).map(|(value, _)| value)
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
                            pos += 6;
                            0x10000 + (((first - 0xd800) as u32) << 10) + (second - 0xdc00) as u32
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
}
