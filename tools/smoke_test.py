#!/usr/bin/env python3
"""End-to-end smoke test for an Axion server binary.

Starts the server on a temporary port with the example plugin installed, then
exercises status ping, offline login, configuration and play chat over the real
Minecraft 26.3 wire format. No third-party Python modules are required.
"""

from __future__ import annotations

import hashlib
import os
import socket
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PORT = 25599
COMPRESSION_THRESHOLD = -1


def varint(value: int) -> bytes:
    value &= 0xFFFFFFFF
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        out.append(byte | (0x80 if value else 0))
        if not value:
            return bytes(out)


def mc_string(value: str) -> bytes:
    raw = value.encode("utf-8")
    return varint(len(raw)) + raw


def packet(packet_id: int, body: bytes = b"") -> bytes:
    payload = varint(packet_id) + body
    if COMPRESSION_THRESHOLD < 0:
        return varint(len(payload)) + payload
    if len(payload) >= COMPRESSION_THRESHOLD:
        data = varint(len(payload)) + zlib.compress(payload)
    else:
        data = varint(0) + payload
    return varint(len(data)) + data


def offline_uuid(name: str) -> bytes:
    digest = bytearray(hashlib.md5(b"OfflinePlayer:" + name.encode("utf-8")).digest())
    digest[6] = (digest[6] & 0x0F) | 0x30
    digest[8] = (digest[8] & 0x3F) | 0x80
    return bytes(digest)


def recv_exact(sock: socket.socket, count: int) -> bytes:
    out = bytearray()
    while len(out) < count:
        chunk = sock.recv(count - len(out))
        if not chunk:
            raise EOFError("server closed the connection")
        out.extend(chunk)
    return bytes(out)


class Reader:
    def __init__(self, data: bytes):
        self.data = data
        self.pos = 0

    def varint(self) -> int:
        value = 0
        for index in range(5):
            byte = self.data[self.pos]
            self.pos += 1
            value |= (byte & 0x7F) << (7 * index)
            if not byte & 0x80:
                return value
        raise ValueError("varint too long")

    def take(self, count: int) -> bytes:
        result = self.data[self.pos : self.pos + count]
        self.pos += count
        return result

    def u16(self) -> int:
        return struct.unpack(">H", self.take(2))[0]

    def i32(self) -> int:
        return struct.unpack(">i", self.take(4))[0]

    def i64(self) -> int:
        return struct.unpack(">q", self.take(8))[0]

    def string(self) -> str:
        return self.take(self.varint()).decode("utf-8")

    def remaining(self) -> bytes:
        return self.data[self.pos :]


def read_packet(sock: socket.socket) -> tuple[int, bytes]:
    global COMPRESSION_THRESHOLD
    reader = Reader(recv_exact(sock, 1))
    first = reader.data[0]
    length = first & 0x7F
    shift = 7
    while first & 0x80:
        first = recv_exact(sock, 1)[0]
        length |= (first & 0x7F) << shift
        shift += 7
    body = recv_exact(sock, length)
    if COMPRESSION_THRESHOLD >= 0:
        wrapper = Reader(body)
        uncompressed_len = wrapper.varint()
        if uncompressed_len == 0:
            payload = wrapper.remaining()
        else:
            payload = zlib.decompress(wrapper.remaining())
            assert len(payload) == uncompressed_len, (len(payload), uncompressed_len)
    else:
        payload = body
    packet_reader = Reader(payload)
    packet_id = packet_reader.varint()
    if COMPRESSION_THRESHOLD < 0 and packet_id == 0x03:
        COMPRESSION_THRESHOLD = Reader(payload).varint()
    return packet_id, packet_reader.remaining()


def read_until(sock: socket.socket, wanted: int) -> tuple[int, bytes]:
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        packet_id, body = read_packet(sock)
        if packet_id == wanted:
            return packet_id, body
    raise TimeoutError(f"packet 0x{wanted:02x} not received")


def handshake(next_state: int) -> bytes:
    body = varint(777) + mc_string("127.0.0.1") + struct.pack(">H", PORT) + varint(next_state)
    return packet(0x00, body)


def test_status() -> None:
    with socket.create_connection(("127.0.0.1", PORT), timeout=5) as sock:
        sock.sendall(handshake(1))
        sock.sendall(packet(0x00))
        packet_id, body = read_packet(sock)
        assert packet_id == 0x00, hex(packet_id)
        info = Reader(body).string()
        assert '"protocol":777' in info, info
        assert '"name":"26.3"' in info, info
        sock.sendall(packet(0x01, struct.pack(">q", 123456789)))
        packet_id, body = read_packet(sock)
        assert packet_id == 0x01
        assert Reader(body).i64() == 123456789
    print("status ping OK")


def test_login_and_play() -> None:
    with socket.create_connection(("127.0.0.1", PORT), timeout=5) as sock:
        sock.settimeout(10)
        sock.sendall(handshake(2))
        sock.sendall(packet(0x00, mc_string("SmokeTest") + bytes(range(16))))

        _, body = read_until(sock, 0x02)
        reader = Reader(body)
        uuid = reader.take(16)
        assert uuid == offline_uuid("SmokeTest"), uuid.hex()
        assert reader.string() == "SmokeTest"
        assert reader.varint() == 0
        assert len(reader.take(16)) == 16
        print("login success OK")

        sock.sendall(packet(0x03))  # login acknowledged
        registries = 0
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            packet_id, _ = read_packet(sock)
            if packet_id == 0x07:
                registries += 1
            if packet_id == 0x03:  # finish configuration
                break
        assert registries == 32, registries
        print(f"configuration OK ({registries} registries)")

        sock.sendall(packet(0x03))  # finish configuration
        _, body = read_until(sock, 0x32)
        reader = Reader(body)
        entity_id = reader.i32()
        assert entity_id > 0
        assert reader.take(1) == b"\x00"  # not hardcore
        assert reader.varint() == 3  # world names
        print("play login OK")

        chat_body = (
            mc_string("hello from smoke test")
            + struct.pack(">q", 0)
            + struct.pack(">q", 0)
            + varint(0)
            + b"\x00\x00\x00\x00"
            + b"\x00"
        )
        sock.sendall(packet(0x09, chat_body))

        # Drain the initial play burst, then find the chat broadcast.
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            packet_id, chat_body = read_packet(sock)
            if packet_id == 0x7C:
                reader = Reader(chat_body)
                assert reader.take(1) == b"\x08"  # bare NBT string
                length = reader.u16()
                message = reader.take(length).decode()
                if "hello from smoke test" in message:
                    break
        else:
            raise TimeoutError("chat broadcast not received")
        print("chat broadcast OK")


def main() -> int:
    binary = ROOT / "target" / "release" / "axion"
    plugin_names = (
        "libaxion_example_hello_plugin.so",
        "libaxion_example_event_plugin.so",
    )
    plugins_built = [
        ROOT / "target" / "release" / name for name in plugin_names
    ]
    for path in [binary, *plugins_built]:
        if not path.is_file():
            print(f"missing {path}; run `cargo build --release` first", file=sys.stderr)
            return 2

    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        plugins = root / "plugins"
        plugins.mkdir()
        for plugin in plugins_built:
            (plugins / plugin.name).write_bytes(plugin.read_bytes())
        config = root / "server.toml"
        config.write_text(
            f'port = {PORT}\nmotd = "Axion smoke test"\nplugins-dir = "{plugins}"\n'
            "spawn-chunk-radius = 0\n"
        )
        with subprocess.Popen(
            [str(binary), "--config", str(config)],
            cwd=root,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        ) as process:
            try:
                time.sleep(1.0)
                if process.poll() is not None:
                    raise RuntimeError("server exited during startup")
                test_status()
                test_login_and_play()
            finally:
                if process.stdin:
                    process.stdin.write("stop\n")
                    process.stdin.flush()
                try:
                    output = process.communicate(timeout=5)[0]
                except subprocess.TimeoutExpired:
                    process.kill()
                    output = process.communicate()[0]
            assert "loaded plugin hello-plugin" in output, output
            assert "loaded plugin event-plugin" in output, output
            assert "event-plugin saw join: SmokeTest" in output, output
            assert f"listening on 0.0.0.0:{PORT}" in output, output
            print("dynamic plugin load and event bridge OK")
    print("all smoke tests passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
