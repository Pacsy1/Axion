#!/usr/bin/env python3
"""Generate axion-protocol's pre-encoded configuration registry blob.

Input:  data/26.3/loginPacket.json (captured vanilla 26.3 registry values)
Output: axion-protocol/data/registries-26.3.bin

Network NBT since 1.20.2 has no root name. Strings are u16-length prefixed and
integers are big-endian (the "big" NBT variant), unlike the Bedrock varint variant.

Container format (all integers are unsigned LEB128 varints unless noted):
    magic "AXRG\\x01"
    varint registry_count
    for each registry:
        varint id_len + id bytes
        varint entry_count
        for each entry:
            varint key_len + key bytes
            u8 1 (NBT present)  (no absent entries exist in the capture)
            u32 little-endian nbt_len + raw unnamed root NBT tag
"""

from __future__ import annotations

import json
import struct
import sys
from pathlib import Path

TAG_END = 0
TAG_BYTE = 1
TAG_SHORT = 2
TAG_INT = 3
TAG_LONG = 4
TAG_FLOAT = 5
TAG_DOUBLE = 6
TAG_BYTE_ARRAY = 7
TAG_STRING = 8
TAG_LIST = 9
TAG_COMPOUND = 10
TAG_INT_ARRAY = 11
TAG_LONG_ARRAY = 12

TYPE_IDS = {
    "end": TAG_END,
    "byte": TAG_BYTE,
    "short": TAG_SHORT,
    "int": TAG_INT,
    "long": TAG_LONG,
    "float": TAG_FLOAT,
    "double": TAG_DOUBLE,
    "byteArray": TAG_BYTE_ARRAY,
    "string": TAG_STRING,
    "list": TAG_LIST,
    "compound": TAG_COMPOUND,
    "intArray": TAG_INT_ARRAY,
    "longArray": TAG_LONG_ARRAY,
}


def varint(value: int) -> bytes:
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        out.append(byte | (0x80 if value else 0))
        if not value:
            return bytes(out)


def string(value: str) -> bytes:
    raw = value.encode("utf-8")
    return struct.pack(">H", len(raw)) + raw


def long_value(value) -> int:
    """Decodes a 64-bit value, including minecraft-data's [high, low] form."""
    if isinstance(value, list) and len(value) == 2:
        combined = (int(value[0]) << 32) | (int(value[1]) & 0xFFFFFFFF)
        if combined >= 1 << 63:
            combined -= 1 << 64
        return combined
    return int(value)


def payload(tag_type: int, value) -> bytes:
    if tag_type == TAG_END:
        return b""
    if tag_type == TAG_BYTE:
        return struct.pack(">b", int(value))
    if tag_type == TAG_SHORT:
        return struct.pack(">h", int(value))
    if tag_type == TAG_INT:
        return struct.pack(">i", int(value))
    if tag_type == TAG_LONG:
        return struct.pack(">q", long_value(value))
    if tag_type == TAG_FLOAT:
        return struct.pack(">f", float(value))
    if tag_type == TAG_DOUBLE:
        return struct.pack(">d", float(value))
    if tag_type == TAG_BYTE_ARRAY:
        raw = bytes(int(v) & 0xFF for v in value)
        return struct.pack(">i", len(raw)) + raw
    if tag_type == TAG_STRING:
        return string(str(value))
    if tag_type == TAG_LIST:
        inner = value["type"]
        inner_id = TYPE_IDS[inner]
        items = value["value"]
        return bytes([inner_id]) + struct.pack(">i", len(items)) + b"".join(
            payload(inner_id, item) for item in items
        )
    if tag_type == TAG_COMPOUND:
        out = bytearray()
        for name, typed in value.items():
            child_id = TYPE_IDS[typed["type"]]
            out.append(child_id)
            out += string(name)
            out += payload(child_id, typed["value"])
        out.append(TAG_END)
        return bytes(out)
    if tag_type == TAG_INT_ARRAY:
        values = [int(v) for v in value]
        return struct.pack(">i", len(values)) + b"".join(struct.pack(">i", v) for v in values)
    if tag_type == TAG_LONG_ARRAY:
        values = [long_value(v) for v in value]
        return struct.pack(">i", len(values)) + b"".join(struct.pack(">q", v) for v in values)
    raise ValueError(f"unsupported NBT tag type: {tag_type}")


def root(typed: dict) -> bytes:
    tag_id = TYPE_IDS[typed["type"]]
    return bytes([tag_id]) + payload(tag_id, typed["value"])


def generate(source: Path, target: Path) -> None:
    document = json.loads(source.read_text(encoding="utf-8"))
    registries = document["dimensionCodec"]
    out = bytearray(b"AXRG\x01")
    out += varint(len(registries))
    for registry_id, registry in registries.items():
        rid = registry_id.encode("utf-8")
        out += varint(len(rid)) + rid
        entries = registry["entries"]
        out += varint(len(entries))
        for entry in entries:
            key = entry["key"].encode("utf-8")
            out += varint(len(key)) + key
            value = entry["value"]
            if value is None:
                out.append(0)
                continue
            out.append(1)
            data = root(value)
            out += struct.pack("<I", len(data)) + data
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(out)
    print(f"wrote {target} ({len(out)} bytes, {len(registries)} registries)")


if __name__ == "__main__":
    assert long_value([0, 2345]) == 2345
    assert long_value([-1, -1]) == -1
    root_dir = Path(__file__).resolve().parent.parent
    generate(
        root_dir / "data" / "26.3" / "loginPacket.json",
        root_dir / "axion-protocol" / "data" / "registries-26.3.bin",
    )
