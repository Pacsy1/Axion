# Protocol 26.3 (777)

Axion targets **Minecraft Java 26.3**, protocol **777**. The wire format is not auto-detected: `axion-protocol` is intentionally locked to this version so changes in newer versions cannot silently corrupt packets.

## Framing

All packets are length-prefixed VarInt frames:

```
VarInt(total_length) = VarInt(packet_id) + packet_body
```

VarInts use unsigned LEB128, are at most 5 bytes, and are sign-extended when read as `i32`. Strings are VarInt-length-prefixed UTF-8. UUIDs are 16 raw bytes in big-endian order.

## State flow

| State | Next state | Main packets |
| --- | --- | --- |
| Handshake | Status or Login | serverbound `0x00` handshake: protocol varint, host string, `u16` port, next-state varint |
| Status | closed | serverbound `0x00` request, `0x01` ping; clientbound `0x00` server info, `0x01` pong |
| Login | Config | `0x00` login start, `0x02` login success, `0x03` login acknowledged |
| Config | Play | `0x07` registry data, `0x0d` feature flags, `0x0f` known packs, `0x03` finish |
| Play | Play | join game, chunks, chat, movement, keep-alive, time, disconnect |

Axion rejects login handshakes whose protocol is not `777`. Status pings are answered for any protocol so server-list tools can still identify the version.

### Offline login

`Login Success` contains:

- 16-byte player UUID (the UUID supplied by the client in offline mode),
- username string,
- VarInt property count (`0`),
- a generated session UUID.

Encryption and compression are skipped. `online-mode = true` is not implemented and is forced to `false` at startup with a warning.

## Configuration registries

`tools/gen_registries.py` converts the captured vanilla `data/26.3/loginPacket.json` into `axion-protocol/data/registries-26.3.bin`. The runtime embeds that blob with `include_bytes!`, parses it once, and sends the registries in captured vanilla order, which defines holder ids.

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

There are 32 registries in the 26.3 capture. Long values encoded as `{"value":[high,low]}` are 64-bit integers split into two 32-bit halves; the generator recombines them before NBT encoding.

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

Light data is sent separately with one `update_light` packet per chunk column. The packet starts with varint chunk coordinates. In 26.3 the four light masks are byte-array bitsets covering sections `-1..=24` (four bytes for 24 generated sections), not arrays of `u64`. Each non-empty light array contains one packed 4-bit-per-block array of 2048 bytes per flagged section.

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

`tools/smoke_test.py` exercises the real wire format against a built release binary:

- status ping and pong,
- login success and session UUID,
- all 32 registry packets,
- play login,
- chat broadcast,
- dynamic plugin load and C ABI event bridge.

Run it after `cargo build --release --workspace`:

```sh
python3 tools/smoke_test.py
```

The vendored schema snapshots live in `data/26.3/`; see [NOTICE](NOTICE) for provenance.
