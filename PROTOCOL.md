# Protocol 26.3 (777)

Axion targets **Minecraft Java 26.3**, protocol **777**. The wire format is not auto-detected: `axion-protocol` is intentionally locked to this version so changes in newer versions cannot silently corrupt packets.

## Framing

All packets are length-prefixed VarInt frames:

```
VarInt(total_length) = VarInt(packet_id) + packet_body
```

With compression enabled, the data section gains an uncompressed-length marker:

```
VarInt(data_length) = VarInt(uncompressed_length) + [zlib-compressed payload]
```

A marker of `0` means the payload (packet id + body) follows uncompressed; a positive marker is its uncompressed size. A negative threshold disables this header entirely. Encryption, when enabled, is applied to the final framed bytes in either form.

VarInts use unsigned LEB128, are at most 5 bytes, and are sign-extended when read as `i32`. Strings are VarInt-length-prefixed UTF-8. UUIDs are 16 raw bytes in big-endian order.

## State flow

| State | Next state | Main packets |
| --- | --- | --- |
| Handshake | Status or Login | serverbound `0x00` handshake: protocol varint, host string, `u16` port, next-state varint |
| Status | closed | serverbound `0x00` request, `0x01` ping; clientbound `0x00` server info, `0x01` pong |
| Login | Config | `0x00` login start, `0x01` encryption begin/response, `0x03` set compression (clientbound), `0x02` login success, `0x03` login acknowledged (serverbound) |
| Config | Play | `0x07` registry data, `0x0d` feature flags, `0x0f` known packs, `0x03` finish |
| Play | Play | join game, chunks, chat, movement, keep-alive, time, disconnect |

Axion rejects login handshakes whose protocol is not `777`. Status pings are answered for any protocol so server-list tools can still identify the version.

In Login, ids `0x01` and `0x03` are direction-specific: `0x01` is Encryption Begin in both directions, while `0x03` is Set Compression when sent by the server and Login Acknowledged when sent by the client.

### Login sequence

`Login Start` (`0x00`) supplies a username and a client UUID. Axion validates the name, then follows:

`Encryption Begin` -> `Encryption Response` -> enable AES-128-CFB8 -> `Set Compression` -> `Login Success` -> `Login Acknowledged`.

1. **Encryption Begin** (`0x01`, clientbound) carries a random server id, a 1024-bit RSA public key in DER form, a 4-byte verify token and a `shouldAuthenticate` flag set in online mode. The client answers with Encryption Response (serverbound `0x01`) carrying the RSA-encrypted 16-byte shared secret and echoed token. Axion checks the token, decrypts the secret, then enables AES-128-CFB8 with a zero IV and separate inbound/outbound states. All later bytes on the connection are encrypted.
2. **Set Compression** (`0x03`, clientbound) is sent when `compression-threshold >= 0`; both directions then use compressed framing. The packet itself is uncompressed (but encrypted if step 1 ran). The default threshold is `256` bytes; `-1` skips this step entirely.
3. **Login Success** (`0x02`) carries the player UUID, username, profile properties and a locally generated v4-looking session UUID.
4. **Login Acknowledged** (`0x03`, serverbound) moves the connection to Config.

Encryption is skipped only when both `encryption = false` and `online-mode = false`; online mode forces it on. In offline mode Axion ignores the client UUID and derives the player UUID from the name as MD5 of `OfflinePlayer:<username>` with version/variant bits set; Login Success carries zero properties. In online mode Axion calls Mojang's `hasJoined` endpoint with lowercase hex SHA-1 of the server id, shared secret and DER public key, then uses the verified username/UUID and forwards the Mojang profile properties (name, value, optional signature) in Login Success. Failed verification disconnects the client.

## Configuration registries

The Rust `axion-tools` `gen_registries` binary converts the captured vanilla `data/26.3/loginPacket.json` into `axion-protocol/data/registries-26.3.bin`; run `cargo run -p axion-tools --bin gen_registries -- --check` to verify the committed blob byte-for-byte. The runtime embeds that blob with `include_bytes!`, parses it once, and sends the registries in captured vanilla order, which defines holder ids. See [COMPATIBILITY.md](COMPATIBILITY.md) for provenance and the upgrade checklist.

Blob format:

```
magic "AXRG\x01"
varint registry_count
for each registry:
    varint id_len + id
    varint entry_count
    for each entry:
        varint key_len + key
        u8 1 (NBT present) or 0
        if present: u32 little-endian length + raw unnamed root NBT
```

There are 32 registries in the captured 26.3 login codec, but vanilla 26.3 synchronizes only 30 of them. Axion omits `minecraft:decorated_pot_pattern` and `minecraft:worldgen/block_state_provider` from the configuration burst; sending either makes the client reject Finish Configuration. Long values encoded as `{"value":[high,low]}` are 64-bit integers split into two 32-bit halves; the generator recombines them before NBT encoding.

Axion sends one `minecraft:vanilla` feature flag and an empty `select_known_packs` list (`0x0f`).

## NBT

Network NBT in 26.3 uses the "big" Java variant:

- unnamed root tag (no name string before the root payload),
- `u16` length prefix for strings,
- big-endian numeric payloads,
- `i32` lengths/ counts for arrays and lists,
- tag type byte before each named field.

This differs from Bedrock NBT, which uses varints and zigzag encoding. `axion-protocol/src/nbt.rs` implements only the Java network form used by Axion.

## Join sequence

Axion sends these clientbound play packets after configuration finishes:

| Id | Packet | Notes |
| --- | --- | --- |
| `0x32` | login | entity id, non-hardcore, world names, max players, view/simulation distance, overworld dimension index `0`, hashed seed, gamemode survival, previous gamemode `0`, flat flag `false`, sea level `63` |
| `0x63` | spawn position | overworld, `(0, 64, 0)`, zero angles |
| `0x49` | position | initial position/rotation with teleport id `1` |
| `0x6a` | update health | 20 health, 20 food, 5 saturation |
| `0x82` | set ticking state | 20 TPS |
| `0x7d` | playerlist header/footer | static text |
| `0x7c` | system chat | welcome message |
| `0x0c` / `0x2e` / `0x0b` | chunk batch start / map chunk / finished | empty flat chunks around spawn |
| `0x31` | update light | one per chunk column, marking generated sections fully sky-lit and block-dark |
| `0x60` | update view position | chunk `(0, 0)` |
| `0x47` | player info | tab-list add entry for every online player |

There is no `spawn_player` packet in 26.3. Other players are added through `player_info` and positioned with `sync_entity_position` (`0x23`).

### Chunk data

Each section of an empty `map_chunk` uses a single-value container:

```
i16 non-empty count
i16 fluid count
u8 0 + varint block id (air)
u8 0 + varint biome id
```

Light data is sent separately with one `update_light` packet per chunk column. The packet starts with varint chunk coordinates. The four light masks are vanilla `BitSet` values: a varint byte length followed by Java `BitSet.toByteArray()` bytes (little-endian words) covering sections `-1..=24`. An empty mask is a zero-length byte array (wire byte `00`). Each non-empty light array contains one packed 4-bit-per-block array of 2048 bytes per flagged section.

Other 26.3 details handled by the codec: `player_info.listed` is a varint, and `position.flags` is a fixed big-endian `u32`, not a varint.

### Hashed seed

The schema encodes `hashedSeed` as a single `i64`. The JSON capture stores it as `[high, low]` 32-bit halves; Axion uses the captured vanilla 26.3 pair `[-671803356, -856742542]`, recombined as `-2885373439924820622`, so client-side world features match the vanilla capture.

## Serverbound play packets handled

| Id | Packet | Handling |
| --- | --- | --- |
| `0x00` | teleport confirm | parsed; accepted position/rotation updates player state |
| `0x09` | chat message | parsed, passed through `EVENT_PLAYER_CHAT`, broadcast as plain text |
| `0x0d` | tick end | ignored |
| `0x1c` | keep alive | acknowledged against the pending id |
| `0x1e` / `0x1f` | position / position and look | update player state and sync other clients |
| `0x2c` | player loaded | ignored |
| `0x2d` | pong | ignored; keep-alive tracking uses `0x1c` |
| `0x10` | configuration acknowledged | ignored |

Unknown play packets are logged and ignored instead of disconnecting the client, which keeps the 0.1 runtime tolerant of optional client features.

## Validation

`cargo test --workspace` covers VarInt framing, Java NBT, zlib round-trips and threshold boundaries, RSA/AES/SHA-1 primitives, auth parsing, offline UUIDs, registry blob/NBT validity and ABI layout. `cargo run -p axion-tools --bin packet_ids --` verifies all 49 compiled packet-id constants against `data/26.3/protocol.json`, and `cargo run -p axion-tools --bin gen_registries -- --check` verifies the 159,541-byte registry blob byte-for-byte (32 captured registries, 432 entries).

The Rust-only smoke test is implemented in `axion-tools/src/bin/smoke_test.rs`. After `cargo build --release --workspace`, run `cargo run --release -p axion-tools --bin smoke_test`: it checks status ping/pong, offline uncompressed/compressed/encrypted+compressed logins, login success and session UUID, all 30 synchronized registry packets plus flags/known packs, play join and chat broadcast, dynamic plugin load with the C ABI event bridge, and the protocol/state/crypto disconnect paths. Interpreters and crates.io dependencies are not part of the supported workflow.

The vendored schema snapshots live in `data/26.3/`; see [NOTICE](NOTICE) for provenance and [COMPATIBILITY.md](COMPATIBILITY.md) for verification and versioning rules.
