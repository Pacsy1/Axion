# Research notes

This file records **research and design questions only**. Items marked `[?]` are not
implemented, not scheduled for the current release and not part of the public API. They use the
same legend as [TODO.md](TODO.md): `[?]` = research/design needed. Implemented or in-progress work
belongs in the numbered TODO sections owned by the relevant agents.

Constraints for every item: Rust with `std`/`core` and local path crates only; system C libraries
through Rust FFI are allowed; no Python/JavaScript/other interpreted tooling and no crates.io
dependencies. The runtime currently has one thread per connection, a 20 TPS tick loop and no
ECS, chunk storage, generator, pathfinding, inventory or save files ([ARCHITECTURE.md](ARCHITECTURE.md),
[README.md](README.md)). Anything below must fit that model or explicitly propose a change.

## Coarse vanilla-status matrix (26.3)

This is a documentation aid, not a promise of vanilla parity. Detailed plans are in
[TODO.md](TODO.md) §§5–7; C plugin limitations are in [PLUGINS.md](PLUGINS.md).

| Area | Status today | Reference |
| --- | --- | --- |
| Network handshake, status, offline/online login, AES-128-CFB8, zlib framing | Implemented and smoke-tested | [PROTOCOL.md](PROTOCOL.md), [COMPATIBILITY.md](COMPATIBILITY.md) |
| Configuration registries, feature flag, known packs, play join/chunks/chat/keep-alive | Implemented for the 0.1 skeleton | [PROTOCOL.md](PROTOCOL.md) |
| World generation, real block states, heightmaps, lighting, streaming | Not implemented; P0–P2 plans exist | [TODO.md](TODO.md) §6 |
| Inventories, crafting, item components, survival/combat, entities | Not implemented; P0/P1 plans exist | [TODO.md](TODO.md) §7 |
| Redstone, mob AI, dimension switching, structures | `[?]` research/long tail | [TODO.md](TODO.md) §§6–7 |
| Player/world persistence, backups, migration | Not implemented; partial config/atomic-write helpers only | [TODO.md](TODO.md) §5 |
| Commands, permissions, signed chat, team/scoreboard features | Not implemented | [TODO.md](TODO.md) §§7, 9 |
| Multiple client versions, dynamic codecs | `[?]` research only | [COMPATIBILITY.md](COMPATIBILITY.md) |

## Long-tail features

### Vanilla parity `[?]`

**Scope.** Define parity as observable 26.3 client behavior for a bounded scenario (join on solid
ground, see correct blocks/biomes/light, break/place, hold items, chat, move), not reimplementing
the Java server or every vanilla feature. The first useful target is deterministic overworld
parity for a fixed seed; nether/end, structures and cosmetic features stay out of scope until the
baseline is verified.

**Dependencies.** §6 chunk model, block-state table, section serialization, heightmaps and light;
§7 inventory/entity/gameplay state; the vendored registries in `axion-protocol`; §5 persistence;
and the Rust smoke harness in §4 for repeatable client-visible checks.

**Questions.** Which noise settings and climate/carver data must be vendored for true generation
parity (TODO §6.19 is the decision gate)? How should the login `hashed_seed` be derived from a
config seed instead of the captured vanilla pair? Which block-state ids and item components are
needed for the first golden fixtures? Can parity be demonstrated with currently supported packet
ids only?

**Checkable milestone (research output).** A written scope with a golden-fixture list, exact
data files to vendor, and a go/no-go estimate; no code claims vanilla parity until the §6/§7
milestones and a two-client smoke scenario pass.

### Redstone simulation `[?]`

**Scope.** Start with a small, deterministic subset — lever/button/pressure-plate inputs, one
consumer such as a door or piston, and explicit block-update ordering — rather than a full
dust-power graph. Defer wire strength recalculation, cross-chunk circuits and vanilla quasiconnectivity
until the scheduler is measured.

**Dependencies.** §6.11 block update pipeline, §6.13 tickable chunks/random ticks, §6.5 block
entities, §7.7/§7.8 block interaction and item use, §5 save format for block-entity NBT, and the
26.3 `block_action`, `tile_entity_data` and `block_change` wire semantics (TODO §7.21).

**Questions.** What update order and per-tick budget keep redstone within 20 TPS? How are
neighbour notifications and dirty flags represented without per-block heap objects? What is the
minimum block-entity NBT schema that survives chunk unload/save? Which vanilla edge cases will be
explicitly non-parity in the first milestone?

**Checkable milestone.** A design note naming supported blocks, event ordering, tick budget,
save format and tests; an implementation prototype must not exceed the budget and must survive a
save/reload cycle.

### Mob AI `[?]`

**Scope.** Begin with one passive and one hostile kind using fixed wander/target behavior and a
capped path search; skip breeding, complex targeting, boss logic and vanilla spawn rules until
the basic loop is stable. Behavior must be deterministic for a given seed and tick.

**Dependencies.** §7.5 entity registry, §7.11 spawn/despawn packets, §7.12 entity metadata,
§7.2 validated movement, §6 block queries/tickable chunks for navigation, §5 persistence for
entity state, and the vendored `entity_type` registry. TODO §7.18 is the existing research item.

**Questions.** Can a bounded std-only A*/grid navigator fit the tick budget with many entities?
Which metadata fields are required for a client to render each kind correctly? What
block-query API should AI use without reaching into chunk internals? How do spawn/despawn rules
interact with chunk streaming and unload?

**Checkable milestone.** A note with entity kinds, tick rate, CPU/memory budget, required block
hooks and a benchmark plan. No AI is implemented today.

### Persistence formats `[?]`

**Scope.** Stage the work: (1) versioned binary player records (magic, format version, CRC32,
atomic 0600 writes) using the existing `Writer`/NBT; (2) a custom versioned world/chunk format
with dirty tracking and per-chunk corrupt-file isolation; (3) optional Anvil/region compatibility
and migration, only if vanilla save interchange is a requirement. Today there are no save files:
`SharedState` is in memory and only the registry blob is immutable on disk.

**Dependencies.** §5 `data-root`, `resolve_data_path` and `atomic_write`; §6 `Chunk` and dirty
flags; NBT/codec helpers; §7 player/inventory state for record contents; backup/autosave policy
in §5. Format version guards must reject a newer save in an older binary rather than corrupt it.

**Questions.** Is Anvil compatibility worth its per-chunk zlib and NBT complexity versus a
simpler native format with an explicit migration tool? Where do fsync and autosave work sit
relative to the 20 TPS tick thread? How are partial writes, symlink escapes and corrupt chunks
quarantined and recovered?

**Checkable milestone.** A format/versioning decision with round-trip and corruption fixtures,
plus a rollback drill on a copy of the data directory. No format is implemented today.

### Other long tail `[?]`

- [?] Native async runtime in Rust without external crates — assess whether the current
  thread-per-connection model plus nonblocking accept is sufficient before adding a scheduler.
- [?] Pure-Rust compression alternative to zlib — compare correctness, speed and binary size
  against the existing `libz` FFI; must produce identical zlib frames to stay 26.3-compatible.
- [?] Pure-Rust cryptography alternative to OpenSSL — requires RSA PKCS#1 v1.5, AES-128-CFB8
  and SHA-1; any replacement must pass the same login smoke scenarios.
- [?] Pure-Rust HTTP client alternative to libcurl — only the Mojang `hasJoined` request and
  bounded JSON response parsing are needed today.
- [?] Proxy/velocity-style backend support — needs a forwarding protocol, per-backend
  registries and authenticated player handoff; not compatible with the current single-process
  `SharedState`.
- [?] Multi-world support — needs per-world dimension/chunk caches and a save namespace under
  `data-root`; depends on the §6/§5 structures.
- [?] Hot-swappable protocol codecs — needs per-version codec objects, registry sets and a
  dispatch layer; see [COMPATIBILITY.md](COMPATIBILITY.md) for why 0.1 deliberately does not do
  runtime version detection.

## Promotion rule

An item becomes planned work only when a design note states its scope, dependencies, tick/memory
budget, persistence format (if any) and acceptance tests. Until then it stays `[?]` here and in
[TODO.md](TODO.md) §15; no feature in this file is implemented.
