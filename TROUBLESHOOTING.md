# Troubleshooting

Axion targets Minecraft Java **26.3**, protocol **777** only. This guide covers failures seen while
building, starting or connecting to an Axion server. Commands are run from the workspace root.
Build and verification commands are in [CONTRIBUTING.md](CONTRIBUTING.md); the wire order is in
[PROTOCOL.md](PROTOCOL.md); C ABI details are in [PLUGINS.md](PLUGINS.md). Exit codes and public
types are also named in the generated Rustdoc (`target/doc/axion_core/index.html`), which is the
API reference rather than this file.

## Missing system libraries

Axion uses direct Rust FFI to four system C libraries; there are no crates.io dependencies.

| Link name | Needed for | Debian/Ubuntu example | Fedora example |
| --- | --- | --- | --- |
| `z` | zlib packet framing | `zlib1g-dev` | `zlib-devel` |
| `crypto` | OpenSSL RSA, AES-128-CFB8, SHA-1 | `libssl-dev` | `openssl-devel` |
| `curl` | Mojang session request | `libcurl4-openssl-dev` | `libcurl-devel` |
| `dl` | Linux `dlopen` plugin loading | `libc6-dev` | `glibc-devel` |

Typical symptoms:

- `error: linking with 'cc' failed: exit status: 1` followed by `/usr/bin/ld: cannot find -lz`,
  `cannot find -lcrypto`, `cannot find -lcurl` or `cannot find -ldl`.
- `undefined reference to 'compress2'`, `'EVP_aes_128_cfb8'`, `'curl_easy_perform'` or `'dlopen'`.
- A plugin fails to load at runtime with an unresolved-symbol message from the dynamic loader
  (see [Plugin load errors](#plugin-load-errors)).

Checks:

```sh
cargo build --release --workspace --locked --offline
ldd target/release/axion          # expect libz, libcrypto, libcurl (and libc/libdl as provided)
ldconfig -p | grep -E 'libz\.so|libcrypto\.so|libcurl\.so|libdl\.so'
```

Install the development packages (headers plus the linker-visible shared objects), not just the
runtime libraries. `libdl` is provided by current glibc; a missing `-ldl` usually means an
incomplete libc development package. Use the link names in the table as the requirement — package
names vary by distribution. Rust **1.100+** is also required (`rustc --version`, `cargo --version`).
The supported workflow is Rust and low-level C only; no interpreted project tooling is involved.

## Bind failures (exit code 3)

The listener is bound after data paths are prepared and plugins are loaded. Success is logged as
`listening on 0.0.0.0:25565`; failure is logged as `startup failed: could not bind ...` and the
binary prints `fatal: ... (axion exit code 3)`.

Example patterns:

```text
fatal: could not bind 0.0.0.0:25565: Address already in use (os error 98); port 25565 is already in use; set another `port` in server.toml or stop the process listening on 0.0.0.0:25565 (axion exit code 3)
fatal: could not bind 127.0.0.1:80: Permission denied (os error 13); binding 127.0.0.1:80 was denied; use a port >= 1024 or grant this process permission (axion exit code 3)
fatal: could not bind 10.0.0.5:25565: Cannot assign requested address (os error 99); 10.0.0.5:25565 is not local; fix `bind` in server.toml (axion exit code 3)
```

Checks:

```sh
ss -ltnp '( sport = :25565 )'     # who already owns the port
axion --config server.toml
echo $?                           # 3 for a bind failure
```

Inspect `bind`, `address` (alias) and `port` in `server.toml`, and remember that a config path can
also be passed as `-c <PATH>` or as a positional argument. Fix one of:

- another server or proxy is using the port — stop it or pick a different `port`;
- a low port needs elevated privileges — use a port `>= 1024` or grant the capability;
- the address is not assigned to this host — set `bind` to `0.0.0.0` or a local address.

Other stable startup codes are `1` (generic I/O), `2` (invalid configuration), `4` (plugin load),
`5` (data path) and `6` (smoke gate). An invalid config prints `error: ...` lines followed by
`fatal: invalid configuration in <path>`; fix the listed keys rather than changing `bind`.

## Malformed frames, oversized frames and VarInt errors

The frame decoder caps one framed packet at **2 MiB** (`2097152` bytes) and one protocol string at
**32767** bytes. A bad frame is logged by the client task and the peer is disconnected with the
kick reason `Malformed packet`:

```text
<client-ip>:<port>: packet error: varint is too long
<client-ip>:<port>: packet error: value exceeds limit of 2097152 bytes
<client-ip>:<port>: packet error: invalid value for frame length
<client-ip>:<port>: packet error: unexpected end of input
```

Decode failures inside a parsed packet body use a different kick reason, `Invalid packet: <error>`,
and handler-level login/config errors are logged as `<addr>: <reason>` (for example
`invalid handshake`, `invalid login start`, `unsupported protocol 778 (expected 777)`,
`unexpected login packet 0xNN`). A negative VarInt length, more than five continuation bytes in a
VarInt, or a declared length above the cap is rejected before the body is buffered.

Checks:

1. Set `debug-mode = true` in `server.toml` and restart. Decoded frames are logged as
   `client=<id> direction=C->S state=<state> id=0xNN body_len=<n> compressed=<bool> encrypted=<bool> body=<hex>`;
   Encryption Begin bodies are redacted. Compare the last good frame with the first bad one.
2. Confirm the client is a vanilla 26.3 client. Other versions are rejected with
   `unsupported protocol <n> (expected 777)`; status pings still answer for any version.
3. Remove proxies/middleboxes temporarily. A mismatch in encryption or compression state
   desynchronises every subsequent frame and usually surfaces as one of the errors above.
4. Reproduce with the Rust end-to-end test against the release binary:

   ```sh
   cargo build --release --workspace
   cargo run --release -p axion-tools --bin smoke_test
   ```

   It includes malformed-frame and bad-login-state scenarios and ends with
   `all Rust smoke tests passed`.

If only one client fails, suspect that client or its connection; if every client fails after a
protocol change, re-run the packet-id and registry checks in [CONTRIBUTING.md](CONTRIBUTING.md).

## Compression threshold mismatch

`compression-threshold` defaults to `256`; `-1` disables compression and omits the `Set Compression`
packet. The server sends `Set Compression` and flushes it before `Login Success`, then applies the
threshold to later frames. A peer that compresses too early, too late or with a different threshold
produces these patterns:

```text
<client-ip>:<port>: packet error: invalid value for compression header
<client-ip>:<port>: packet error: invalid value for uncompressed length
<client-ip>:<port>: packet error: invalid value for zlib decompression failed
<client-ip>:<port>: packet error: value exceeds limit of 2097152 bytes
```

The compression header rule is: a zero uncompressed-length marker means the payload was **not**
compressed and must be shorter than the threshold; a positive marker means it **was** compressed and
its original length must be at least the threshold. Either violation is reported as
`invalid value for compression header`.

Checks:

```sh
grep -n 'compression-threshold\|online-mode\|encryption' server.toml
```

- With `debug-mode = true`, check `compressed=<bool>` and `encrypted=<bool>` on the first frames
  after login; the transition must agree with the `Set Compression` packet.
- A threshold change is a restart-required change: the reload report says a restart is required,
  so restart the server and reconnect rather than expecting existing sessions to renegotiate.
- Do not rewrite login packets in a proxy. Encryption Begin, Encryption Response and Set
  Compression must reach the client in wire order; see [PROTOCOL.md](PROTOCOL.md).
- For local diagnosis only, `-1` disables compression on both sides; use the default `256` again
  before testing vanilla compatibility. `online-mode = true` forces encryption on regardless of
  the `encryption` key.

## Failed Mojang verification

Online mode contacts `https://sessionserver.mojang.com/session/minecraft/hasJoined` over HTTPS via
libcurl. The request carries the username and the lowercase-hex SHA-1 hash of the server id, the
shared secret and the DER public key; it does **not** carry a player password or token. TLS peer and
host verification are enabled, with a 5-second connect timeout and a 10-second total timeout.
Failures are returned as the login disconnect reason and logged as `<addr>: <reason>`:

```text
<addr>: authentication failed: session request failed: libcurl error 6: <libcurl message>
<addr>: authentication failed: session server returned HTTP 429: <bounded upstream detail>
<addr>: authentication failed: session server returned HTTP 500
<addr>: authentication failed: session response has no id
<addr>: authentication failed: session response has an invalid id
<addr>: authentication failed: textures property is missing value or signature
<addr>: authentication failed: session response is not UTF-8
```

Network/endpoint failures include DNS resolution errors, connection timeouts, TLS certificate
errors (check the host clock and CA store), non-200 HTTP status and oversized or malformed profile
JSON. Upstream detail is sanitized and truncated; URLs with query strings and token-like values
are redacted in logs and kick messages (for example `hasJoined?<redacted>`, `token=<redacted>`).
Never paste real session URLs, hashes or tokens into an issue.

Login throttling produces a separate bounded, single-line reason built with
`retry_after_message`:

```text
too many login attempts; retry in 60s
too many failed logins; retry in 30s
```

The wait is clamped to 1–86400 seconds. Defaults are 5 attempts per 60-second window, 3 failed
authentications before a 30-second backoff, and at most 8 simultaneous connections per IP. Wait for
the stated interval, or review `login-window-seconds`, `login-max-attempts`, `login-max-failures`
and `login-backoff-seconds` in `server.toml`.

Checks:

```sh
curl -sS -o /dev/null -w '%{http_code}\n' https://sessionserver.mojang.com/session/minecraft/hasJoined
grep -n 'online-mode\|encryption\|login-' server.toml
```

The bare `hasJoined` request has no credentials and is expected to return a non-200 status; the
point of the check is DNS, HTTPS and TLS reachability. If Mojang is unreachable, only local/offline
testing can proceed: `online-mode = false` accepts any username and derives the UUID from the name,
so identity is **not** verified. For untrusted networks keep `online-mode = true`; it forces
encryption. See [SECURITY.md](SECURITY.md) for the auth model and reporting channel if a failure
looks like a vulnerability rather than configuration.

## Load-generator failures

`axion-loadgen` exits non-zero when a client cannot connect, cannot complete login or disconnects
before its configured traffic window ends. The report is written to `loadgen/results/` (text and
JSON) even on failure; `disconnect-reasons` and
`axion_loadgen_disconnects_total{reason="..."}` explain why. Common cases:

| Report symptom | Meaning / fix |
| --- | --- |
| `connect: ... Connection refused` | The server is not listening on `host:port`; start it with `axion-tools/configs/loadgen-server.toml`. |
| `connect: ... Cannot assign requested address` | Too many short-lived sockets; lower `clients`/`ramp-clients-per-second` or raise the server's `max-connections-per-ip`. |
| `client: connection rate limit for ...` | Server `connection-rate-per-ip` is below the ramp; use the checked-in server config. |
| `client: too many login attempts` | Server `login-max-attempts` is below the client count; use the checked-in server config. |
| `client: timed out` / `server closed the connection` | Server did not send the next login/config/play packet within 10 s; check the server log and protocol drift. |
| `client: Timed out` after ~30 s | `keep-alive-responses = false` with a long run; the server correctly disconnects idle clients. |
| `client: invalid configuration pong` | Protocol drift in config PING `0x05` / PONG `0x05` (both i32); `0x04` is the i64 keep-alive, not a pong. |
| `server-metrics-error=metrics endpoint returned HTTP 401` | Set `server-metrics-token` in `loadgen.toml` to the server's `metrics-token`, or leave both empty. |

Checks:

```sh
cargo run --release -p axion-tools --bin axion-loadgen -- --help
cargo test -p axion-tools --test loadgen
```

The focused tests run short unencrypted and encrypted+compressed workloads against an embedded
server and assert zero unexpected disconnects. The acceptance profile (50 clients, 60 s each) is
opt-in because it is intentionally long-running; both profiles are defined in the checked-in
`loadgen.toml`. Reports carry a stable schema and Prometheus-style counters (`client_ticks_total`
counts synthetic client-loop ticks, while `server_ticks_total` spans observed `update_time` ids),
so a changed `disconnect-reasons` set is the first signal to investigate after a protocol change.

## Plugin load errors

Dynamic plugins are Linux `.so` `cdylib`s loaded one level deep from `plugins-dir` with
`dlopen`. Any rejected file makes startup fail with exit code **4**; every rejected path is also
logged as `plugin startup: <error>`:

```text
fatal: plugin load failed: plugins/foo.so: no v1 descriptor export; fix or remove the failing .so file(s) and restart (axion exit code 4)
```

Common messages and meanings:

| Pattern | Meaning / fix |
| --- | --- |
| `<path>: <dlopen error>` | Missing dependency, wrong architecture or not a shared library; check `ldd <path>` and `file <path>` |
| `no v1 descriptor export` / `descriptor getter returned null` | Plugin does not export the v1 descriptor; rebuild it against this plugin API |
| `incompatible plugin descriptor (size=... version=... expected_size=... expected_version=1)` | Descriptor layout/version does not match frozen C ABI v1 |
| `ABI version mismatch before on_load (min_host_abi=... host_abi=1)` | Plugin requires a newer host ABI; rebuild for v1 or wait for a new ABI version |
| `descriptor has an empty plugin name` / `invalid ... string in descriptor` | Malformed descriptor strings |
| `missing on_load entry point` / `on_load returned <status>` / `on_enable returned <status>` | Plugin lifecycle failed; check the plugin's own log lines |
| `duplicate plugin name \`<name>\`` | Two libraries declare the same name; remove one |
| `data path ... prepare failed` / `could not create <dir>` | Fix `plugins-dir` and directory permissions (exit code 5 for a data-path failure) |
| `plugin handler failed: plugin_id=<n> event_id=<n>: ...` | A handler panicked during dispatch; the plugin is disabled after repeated failures |

Checks:

```sh
cargo build --release --workspace          # builds both example cdylibs
ls -l plugins
ldd plugins/foo.so
file plugins/foo.so
nm -D plugins/foo.so | grep axion_plugin_descriptor_v1
grep -n 'plugins-dir' server.toml
```

Rebuild the plugin and the server from the same workspace, copy the release `.so` into
`plugins-dir`, and restart. Do not rename a non-Linux binary to `.so`. A failed load is closed;
a successfully loaded v1 library stays resident until process exit — there is no hot reload.
Native Rust plugins are registered by the embedding binary instead of being scanned from
`plugins-dir`. Plugin event, handle and lifecycle rules are in [PLUGINS.md](PLUGINS.md); ABI v1
freeze rules are in [CONTRIBUTING.md](CONTRIBUTING.md).
