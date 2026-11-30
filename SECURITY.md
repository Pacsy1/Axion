# Security policy

Axion is an experimental Minecraft Java server implementation. This file states the supported
target, how to report a vulnerability privately, and what the 0.1 login path does cryptographically.
Wire-order details are in [PROTOCOL.md](PROTOCOL.md); operational fixes are in
[TROUBLESHOOTING.md](TROUBLESHOOTING.md); the version policy is in
[COMPATIBILITY.md](COMPATIBILITY.md). Public Rust APIs are documented by generated Rustdoc, not by
this file.

## Supported versions

| Target | Status |
| --- | --- |
| Minecraft Java **26.3**, protocol **777** | Supported (the only supported client target) |
| Any other Java protocol number | Unsupported; login is rejected with `unsupported protocol <n> (expected 777)` |
| Plugin C ABI v1 | Supported independently of the client protocol; the v1 layout is frozen |

There is no runtime protocol negotiation or multi-version fallback. Status pings are answered for
any protocol number so server-list tools can identify the server, but that does not imply client
support. Security fixes target the current supported protocol only; when the target changes, the
old target is no longer supported. See [COMPATIBILITY.md](COMPATIBILITY.md) for the upgrade
checklist.

## Reporting a vulnerability

Use GitHub's **private vulnerability reporting** for this repository:
<https://github.com/Pixler-Studios/Axion/security/advisories/new>. If that channel is unavailable,
open a minimal issue at <https://github.com/Pixler-Studios/Axion/issues> describing the impact and
request private follow-up before posting exploit details or logs. Include the output of
`axion --version`, the relevant non-secret config keys, a short redacted log excerpt and the steps
needed to reproduce. Reports are reviewed on a best-effort basis by the maintainers; a public issue
is not a safe place for an unpatched vulnerability.

**No credentials are sent to this repository, and none should be included in a report.** Do not
paste player passwords, session tokens, the 16-byte shared secret, RSA private keys, server-id
hashes, Mojang URLs with query strings, metrics tokens or operator/allowlist data. Axion already
redacts token-like `key=value` pairs, long hex blobs and `hasJoined?<redacted>` URLs in logs and kick
messages, but you should still review anything you copy. This project does not ask for credentials
by email or issue, and it does not send anything you configure to the repository.

## Cryptography and login summary

The primitives are provided by the system OpenSSL `libcrypto` through direct Rust FFI; there are no
crates.io dependencies. They exist to match the vanilla protocol, not to introduce a new design:

- **1024-bit RSA handshake.** One key pair is generated lazily on the first encrypted login. The
  DER-encoded public key, a random server id and a 4-byte verify token are sent in Encryption
  Begin. The client encrypts the 16-byte shared secret and the token with PKCS#1 v1.5; the server
  decrypts both and checks the token in constant time before enabling encryption.
- **AES-128-CFB8 session ciphers.** Each encrypted connection has separate inbound and outbound
  cipher states with a zero IV, applied to all bytes after Encryption Response. Encryption starts
  before compression is enabled; see [PROTOCOL.md](PROTOCOL.md) for the exact wire order.
- **SHA-1 server hash.** For online verification Axion computes the lowercase-hex SHA-1 of the
  server id, the shared secret and the DER public key concatenated in that order. SHA-1 is used
  because the Minecraft protocol requires it for the `hasJoined` hash; it is not offered as a
  general-purpose hash for new designs.
- **Compression boundary.** When enabled, `Set Compression` is flushed before `Login Success`, so
  the client and server switch framing at the same packet. The threshold does not change the
  cipher state.

## Online mode and Mojang

With `online-mode = true`, Axion forces encryption and contacts Mojang's
`sessionserver.mojang.com` over HTTPS using libcurl. Peer and hostname certificate verification are
enabled (5-second connect, 10-second total timeout). The request contains the username and the
SHA-1 server hash; it does not contain a player password or session token. A successful response
supplies the verified UUID, username and profile properties, which are used for Login Success.
Failed verification, rate limiting or network errors disconnect the client; see
[TROUBLESHOOTING.md](TROUBLESHOOTING.md) for the log patterns and `retry_after_message` reasons.

With `online-mode = false`, the client-supplied identity is ignored and the UUID is derived from the
username: **no identity is verified**. Do not expose an offline-mode server to untrusted networks.
For untrusted deployments keep `online-mode = true`, restrict access to the data directory, and
treat every dynamically loaded plugin as trusted code: v1 plugins run in the server process and are
not unloaded at runtime. The 0.1 skeleton does not implement signed chat. Report suspected
vulnerabilities through the channel above rather than filing credentials or exploit data publicly.
