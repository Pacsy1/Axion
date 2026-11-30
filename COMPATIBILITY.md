# Compatibility and versioning

## Supported target

Axion 0.1 supports exactly one client target: **Minecraft Java 26.3, protocol 777**.

- The wire codec does not auto-detect versions. `axion_protocol::PROTOCOL_VERSION` is `777` and
  `axion_protocol::VERSION_NAME` is `"26.3"` in `axion-protocol/src/packets.rs`.
- A login handshake carrying any other protocol number is rejected during handshake handling
  with a Login Disconnect reason of the form `unsupported protocol <n> (expected 777)`. The Rust
  smoke test asserts this for protocol `778`.
- Status pings are answered for any protocol number so server-list tools can still identify the
  server. The status JSON currently contains literal `"name":"26.3"` and `"protocol":777` in
  `status_json()`; update that literal together with the two constants when the target changes.
- There is no runtime codec selection, version negotiation or per-version registry set. One
  registry blob version is embedded in the binary, and one set of packet ids is compiled in.
- Plugin compatibility is a separate contract: C ABI v1 is frozen independently of the client
  protocol. See [PLUGINS.md](PLUGINS.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

Implementation details of the handshake, framing and packets are in [PROTOCOL.md](PROTOCOL.md).
Legal/provenance context for the vendored data is in [NOTICE](NOTICE).

## What requires a protocol/version change

A **new client protocol number** requires a new supported target and new vendored snapshots. The
same release discipline also applies when a vanilla 26.3 wire detail is corrected, even if the
number stays 777:

| Change | Why it affects compatibility | Required updates |
| --- | --- | --- |
| Java release changes the protocol number | Login rejects every other number; status JSON advertises the number | New `data/<version>/` capture, `PROTOCOL_VERSION`, `VERSION_NAME`, `status_json()` literal, registry blob path/name, packet mapping and smoke expectations |
| Packet ids are renumbered or renamed | Ids are compiled into builders/parsers and checked against the schema | Every affected constant in `axion-protocol/src/packets.rs`, its `PACKET_ID_MAPPINGS` entry, `packet_ids` verification, `PROTOCOL.md` tables |
| A packet gains/loses or changes a field; VarInt vs fixed-width representation changes | Byte layout must match the client exactly | Codecs/builders/parsers in `axion-protocol` and `axion-core`, round-trip tests, `PROTOCOL.md` |
| Framing, compression threshold semantics, encryption sequence or NBT form changes | Affects every connection, not one packet | `codec.rs`, `compression.rs`, `crypto.rs`, `nbt.rs`, encrypted/compressed smoke scenarios |
| Registry order, count or contents change | Captured order defines holder ids sent to the client | New `loginPacket.json`, regenerated blob, `registries.rs` tests, smoke registry count, docs |
| Signed chat, chunk format or other optional client features change | Changes observable vanilla behavior even if old bytes still parse | New schema capture plus packet and gameplay work tracked in [TODO.md](TODO.md) §§2, 6–7 |

Changes that do **not** require a protocol bump: config keys and defaults, observability,
performance work, plugin features delivered through `get_api`, and bug fixes that make existing
777 bytes parse correctly. A new plugin ABI version is a separate decision; do not change v1
struct layouts to follow a Minecraft release.

## Vendored data and provenance

| Path | Role | Consumed by |
| --- | --- | --- |
| `data/26.3/protocol.json` | ProtoDef-style schema snapshot of 26.3 packet names, ids and field types; development reference | `axion-tools::packet_ids` and the Rust verifier binary (and its unit test). It is **not** parsed or shipped by the running server. |
| `data/26.3/loginPacket.json` | Captured vanilla 26.3 login/configuration payload; its `dimensionCodec` is the registry source | `axion-tools::gen_registries` only. It is **not** parsed at runtime. |
| `axion-protocol/data/registries-26.3.bin` | Generated blob: magic `AXRG\x01`, then 32 captured registries / 432 entries; currently 159,541 bytes | Embedded with `include_bytes!` in `axion-protocol/src/registries.rs`, parsed once via `OnceLock`; the 30 vanilla synchronized registries are sent in captured order after filtering the two codec-only ids. |
| [NOTICE](NOTICE) | States that the data files are development snapshots, that no Mojang code, assets or client binaries are redistributed, and the trademark disclaimer | Humans auditing provenance |

The repository does not record an upstream URL or capture hash for the two JSON snapshots; treat
the checked-in files in `data/26.3/` as the authority for 26.3. When replacing them for a new
version, keep the old directory until the new one passes every check, and record the capture
source and date in the commit message. The generator is deterministic: it preserves JSON object
order (NBT field order depends on it), recombines minecraft-data `[high, low]` long pairs and
writes the same bytes on every run.

## Verification

From the workspace root:

```sh
cargo run -p axion-tools --bin gen_registries -- --check
# ...registries-26.3.bin verified: 159541 bytes, 32 registries, 432 entries (byte-for-byte match)

cargo run -p axion-tools --bin packet_ids --
# ...protocol.json verified: all 48 packet id constants match protocol.json

cargo test --workspace
cargo build --release --workspace
cargo run --release -p axion-tools --bin smoke_test
```

- `gen_registries --check` regenerates to a temporary file and compares it byte-for-byte with the
  committed blob, failing with the first differing byte offset. It is the registry/registry-order
  diff check. Use `--source PATH --output PATH --check` when validating a candidate blob for a
  new version.
- `packet_ids` walks `data/26.3/protocol.json` for each state/direction mapper and verifies all
  48 entries of `PACKET_ID_MAPPINGS`; drift prints the constant, expected id/name and JSON
  id/name and exits non-zero. Use `--source PATH` against a candidate schema. This is the
  packet-id/name diff check.
- `cargo test --workspace` additionally covers VarInt/NBT/compression/crypto, the blob shape and
  every registry entry's NBT, ABI layout, and a mutation test that proves `packet_ids` reports a
  renumbered packet.
- The Rust smoke test exercises the status ping, login variants, config registries, play join,
  chat and disconnect reasons against the release binary. It also asserts the version-rejection
  message; update its expected protocol number when the target changes.

## Upgrade checklist for a new client version

1. Capture and commit the new `protocol.json` and `loginPacket.json` under a new `data/<version>/`
   directory; do not overwrite the 26.3 baseline until the new checks pass.
2. Update `PROTOCOL_VERSION`, `VERSION_NAME`, the literal status JSON and every packet id whose
   name/id moved. Keep `PACKET_ID_MAPPINGS` in sync; new constants need a mapping entry.
3. Diff the schema against the old snapshot: new/removed packets, field order and types, NBT
   variant, compression/encryption changes. Update builders, parsers and [PROTOCOL.md](PROTOCOL.md).
4. Regenerate the registry blob with `gen_registries --source ... --output ...`, then verify the
   new file with `gen_registries --check` using the same paths. Check registry count/order and
   update `registries.rs` include path, smoke-test count and docs.
5. Run `packet_ids --source <new protocol.json>` and review every reported difference; zero
   differences is the pass condition.
6. Run `cargo fmt --all -- --check`, `cargo test --workspace`,
   `cargo build --release --workspace`, `cargo doc --no-deps --workspace` and the Rust smoke test.
   Update hardcoded smoke expectations (for example the rejected protocol number).
7. Update [README.md](README.md), [NOTICE](NOTICE) and this file, then state the new supported
   target explicitly. Keep C ABI v1 untouched unless a plugin-breaking change is intentional.

## Open compatibility gaps

- [?] Multi-version codec selection and per-version registry loading are research only; see
  [RESEARCH.md](RESEARCH.md). No automatic version fallback exists.
- [?] A Rust/libcurl Mojang version-manifest checker is planned in [TODO.md](TODO.md) §12; it does
  not exist yet.
- [?] Status JSON still hard-codes the version string and protocol number instead of reading the
  crate constants; surfacing one version constant is tracked in [TODO.md](TODO.md) §14.
- [?] Config migrations are partial: `config-version = 0` migrates to 1 with a warning and strict
  parsing rejects out-of-range values, but unknown keys only warn and the binary uses the
  warning-only loader.
