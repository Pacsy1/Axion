//! Mojang version-manifest checker using direct libcurl FFI.
//!
//! The manifest is fetched over HTTPS with certificate verification enabled and
//! parsed by the workspace's small JSON reader. No crates, external commands or
//! interpreters are used. Network access is explicit: parsing a captured
//! manifest is a pure function, while [`crate::version_manifest::fetch`]
//! performs the request.

use std::ffi::{c_char, c_int, c_long, c_void, CStr, CString};
use std::ptr;
use std::sync::OnceLock;

use crate::json;

/// Default Mojang version manifest URL.
pub const DEFAULT_MANIFEST_URL: &str =
    "https://launchermeta.mojang.com/mc/game/version_manifest_v2.json";
/// Default request timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: c_long = 5_000;
/// Upper bound on a downloaded manifest, in bytes.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

const CURLOPT_URL: c_int = 10_002;
const CURLOPT_WRITEDATA: c_int = 10_001;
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

/// Latest release/snapshot identifiers reported by a manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionManifest {
    /// Identifier in `latest.release`.
    pub latest_release: String,
    /// Identifier in `latest.snapshot`.
    pub latest_snapshot: String,
    /// Number of entries in the `versions` array.
    pub version_count: usize,
}

impl VersionManifest {
    /// Parses and validates a manifest document.
    ///
    /// Only the fields needed by the checker are retained; every version entry
    /// is still checked for a non-empty `id` and `type` so a truncated document
    /// cannot be reported as valid.
    pub fn parse(text: &str) -> Result<Self, String> {
        let root = json::parse(text)?;
        let latest = root
            .get("latest")
            .and_then(json::Json::as_object)
            .ok_or_else(|| "manifest has no `latest` object".to_owned())?;
        let latest_release = required_string(latest, "release", "manifest latest")?;
        let latest_snapshot = required_string(latest, "snapshot", "manifest latest")?;
        let versions = root
            .get("versions")
            .and_then(json::Json::as_array)
            .ok_or_else(|| "manifest has no `versions` array".to_owned())?;
        if versions.len() > 100_000 {
            return Err("manifest lists too many versions".to_owned());
        }
        for (index, version) in versions.iter().enumerate() {
            let fields = version
                .as_object()
                .ok_or_else(|| format!("manifest version {index} is not an object"))?;
            let _ = required_string(fields, "id", &format!("manifest version {index}"))?;
            let _ = required_string(fields, "type", &format!("manifest version {index}"))?;
        }
        Ok(Self {
            latest_release,
            latest_snapshot,
            version_count: versions.len(),
        })
    }

    /// Renders a deterministic one-line summary.
    pub fn summary_line(&self) -> String {
        format!(
            "latest release {}; latest snapshot {}; {} versions",
            self.latest_release, self.latest_snapshot, self.version_count
        )
    }
}

fn required_string(
    fields: &[(String, json::Json)],
    key: &str,
    context: &str,
) -> Result<String, String> {
    let value = fields
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
        .and_then(json::Json::as_str)
        .ok_or_else(|| format!("{context} has no `{key}` string"))?;
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(format!("{context} has an invalid `{key}` string"));
    }
    Ok(value.to_owned())
}

static CURL_READY: OnceLock<Result<(), String>> = OnceLock::new();

fn ensure_curl() -> Result<(), String> {
    CURL_READY
        .get_or_init(|| {
            // SAFETY: `curl_global_init` takes no borrowed pointers and is
            // documented to be safe to call exactly once before easy handles.
            let status = unsafe { curl_global_init(CURL_GLOBAL_DEFAULT) };
            if status == 0 {
                Ok(())
            } else {
                Err(format!("libcurl global init failed with code {status}"))
            }
        })
        .clone()
}

struct Easy(*mut c_void);

impl Easy {
    fn new() -> Result<Self, String> {
        ensure_curl()?;
        // SAFETY: `curl_easy_init` returns either null or an owned handle.
        let handle = unsafe { curl_easy_init() };
        if handle.is_null() {
            Err("libcurl could not allocate an easy handle".to_owned())
        } else {
            Ok(Self(handle))
        }
    }

    fn set_long(&mut self, option: c_int, value: c_long) -> Result<(), String> {
        // SAFETY: these options take a `c_long` by value.
        let status = unsafe { curl_easy_setopt(self.0, option, value) };
        self.check(status)
    }

    fn set_string(&mut self, option: c_int, value: &CStr) -> Result<(), String> {
        // SAFETY: libcurl copies option strings during `curl_easy_setopt`.
        let status = unsafe { curl_easy_setopt(self.0, option, value.as_ptr()) };
        self.check(status)
    }

    fn set_pointer(&mut self, option: c_int, value: *mut c_void) -> Result<(), String> {
        // SAFETY: `value` is kept alive by the caller for the whole perform.
        let status = unsafe { curl_easy_setopt(self.0, option, value) };
        self.check(status)
    }

    fn perform(&mut self) -> Result<(), String> {
        // SAFETY: the handle and all option pointers remain alive here.
        let status = unsafe { curl_easy_perform(self.0) };
        if status == 0 {
            Ok(())
        } else {
            Err(curl_error(status))
        }
    }

    fn response_code(&mut self) -> Result<c_long, String> {
        let mut code: c_long = 0;
        // SAFETY: `CURLINFO_RESPONSE_CODE` writes one `c_long` to the pointer.
        let status = unsafe { curl_easy_getinfo(self.0, CURLINFO_RESPONSE_CODE, &mut code) };
        self.check(status)?;
        Ok(code)
    }

    fn check(&self, status: c_int) -> Result<(), String> {
        if status == 0 {
            Ok(())
        } else {
            Err(curl_error(status))
        }
    }
}

impl Drop for Easy {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and no callbacks can be running here.
        unsafe { curl_easy_cleanup(self.0) }
    }
}

fn curl_error(code: c_int) -> String {
    // SAFETY: libcurl returns a static NUL-terminated message.
    let message = unsafe { CStr::from_ptr(curl_easy_strerror(code)) }
        .to_string_lossy()
        .into_owned();
    format!("libcurl error {code}: {message}")
}

struct Response {
    bytes: Vec<u8>,
    overflow: bool,
}

unsafe extern "C" fn write_callback(
    data: *mut c_char,
    size: usize,
    count: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(length) = size.checked_mul(count) else {
        return 0;
    };
    if userdata.is_null() || data.is_null() {
        return 0;
    }
    // SAFETY: `userdata` points to the `Response` borrowed for `perform`, and
    // libcurl calls this callback serially from that call.
    let response = &mut *(userdata as *mut Response);
    if response.bytes.len().saturating_add(length) > MAX_MANIFEST_BYTES {
        response.overflow = true;
        return 0;
    }
    let old_len = response.bytes.len();
    response.bytes.reserve_exact(length);
    // SAFETY: libcurl supplies `length` readable bytes at `data`; `reserve_exact`
    // guarantees the destination has that much writable capacity.
    ptr::copy_nonoverlapping(
        data as *const u8,
        response.bytes.as_mut_ptr().add(old_len),
        length,
    );
    response.bytes.set_len(old_len + length);
    length
}

/// Fetches one HTTPS version manifest as UTF-8 text.
///
/// The URL must be HTTPS and at most 512 bytes; redirects are followed, TLS
/// certificates are verified and the response is bounded by
/// [`MAX_MANIFEST_BYTES`].
pub fn fetch(url: &str, timeout_ms: c_long) -> Result<String, String> {
    if url.is_empty()
        || url.len() > 512
        || !url.starts_with("https://")
        || url.chars().any(char::is_control)
    {
        return Err("manifest URL must be a bounded https URL".to_owned());
    }
    if !(1..=60_000).contains(&timeout_ms) {
        return Err("timeout must be between 1 and 60000 milliseconds".to_owned());
    }
    let url = CString::new(url).map_err(|_| "manifest URL contains a NUL byte".to_owned())?;
    let agent = CString::new(concat!("Axion/", env!("CARGO_PKG_VERSION")))
        .map_err(|_| "user agent contains a NUL byte".to_owned())?;
    let mut handle = Easy::new()?;
    handle.set_string(CURLOPT_URL, &url)?;
    handle.set_string(CURLOPT_USERAGENT, &agent)?;
    handle.set_long(CURLOPT_TIMEOUT_MS, timeout_ms)?;
    handle.set_long(CURLOPT_CONNECTTIMEOUT_MS, timeout_ms.min(5_000))?;
    handle.set_long(CURLOPT_FOLLOWLOCATION, 1)?;
    handle.set_long(CURLOPT_NOSIGNAL, 1)?;
    handle.set_long(CURLOPT_SSL_VERIFYPEER, 1)?;
    handle.set_long(CURLOPT_SSL_VERIFYHOST, 2)?;
    let mut response = Response {
        bytes: Vec::new(),
        overflow: false,
    };
    handle.set_pointer(
        CURLOPT_WRITEFUNCTION,
        write_callback as *const () as *mut c_void,
    )?;
    handle.set_pointer(
        CURLOPT_WRITEDATA,
        &mut response as *mut Response as *mut c_void,
    )?;
    handle.perform()?;
    if response.overflow {
        return Err(format!(
            "manifest exceeds the {MAX_MANIFEST_BYTES}-byte limit"
        ));
    }
    let code = handle.response_code()?;
    if code != 200 {
        return Err(format!("manifest request returned HTTP {code}"));
    }
    String::from_utf8(response.bytes).map_err(|error| format!("manifest is not UTF-8: {error}"))
}

/// Fetches and parses the latest release and snapshot identifiers.
pub fn check(url: &str, timeout_ms: c_long) -> Result<VersionManifest, String> {
    let text = fetch(url, timeout_ms)?;
    VersionManifest::parse(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "latest": {"release": "1.21.10", "snapshot": "26.3"},
        "versions": [
            {"id": "26.3", "type": "snapshot"},
            {"id": "1.21.10", "type": "release"}
        ]
    }"#;

    #[test]
    fn parses_latest_release_and_snapshot() {
        let manifest = VersionManifest::parse(FIXTURE).unwrap();
        assert_eq!(manifest.latest_release, "1.21.10");
        assert_eq!(manifest.latest_snapshot, "26.3");
        assert_eq!(manifest.version_count, 2);
        assert_eq!(
            manifest.summary_line(),
            "latest release 1.21.10; latest snapshot 26.3; 2 versions"
        );
    }

    #[test]
    fn rejects_malformed_manifests() {
        assert!(VersionManifest::parse("{}").is_err());
        assert!(VersionManifest::parse(
            r#"{"latest":{"release":"","snapshot":"x"},"versions":[]}"#
        )
        .is_err());
        assert!(VersionManifest::parse(
            r#"{"latest":{"release":"1","snapshot":"2"},"versions":[{"id":"x"}]}"#
        )
        .is_err());
        assert!(VersionManifest::parse(&FIXTURE.replace(']', ",")).is_err());
    }

    #[test]
    fn rejects_unsafe_urls_and_timeouts_without_network() {
        assert!(fetch("http://example.com", DEFAULT_TIMEOUT_MS).is_err());
        assert!(fetch("https://example.com\n", DEFAULT_TIMEOUT_MS).is_err());
        assert!(fetch(DEFAULT_MANIFEST_URL, 0).is_err());
        assert!(fetch(DEFAULT_MANIFEST_URL, 60_001).is_err());
    }

    #[test]
    fn write_callback_bounds_the_response() {
        let mut response = Response {
            bytes: Vec::new(),
            overflow: false,
        };
        let data = [b'x'; 8];
        let written = unsafe {
            write_callback(
                data.as_ptr() as *mut c_char,
                1,
                data.len(),
                &mut response as *mut Response as *mut c_void,
            )
        };
        assert_eq!(written, 8);
        assert_eq!(response.bytes, data);

        let huge = MAX_MANIFEST_BYTES + 1;
        let rejected = unsafe {
            write_callback(
                data.as_ptr() as *mut c_char,
                huge,
                1,
                &mut response as *mut Response as *mut c_void,
            )
        };
        assert_eq!(rejected, 0);
        assert!(response.overflow);
        assert_eq!(response.bytes.len(), 8);
    }
}
