#!/usr/bin/env python3
"""Second implementation of the signed bytes of a record, written from SPEC.md
("Record identity and signature v2") and sharing no code with the Rust one.

    python3 record_v2.py            check record-v2.json against this implementation
    python3 record_v2.py --write    write record-v2.json again

The Rust tests check the engine's encoding against the same file.
"""

import hashlib
import hmac
import json
import struct
import sys
from pathlib import Path

VECTORS = Path(__file__).with_name("record-v2.json")


def sha384(data: bytes) -> bytes:
    return hashlib.sha384(data).digest()


def u8(n: int) -> bytes:
    return struct.pack("<B", n)


def u32(n: int) -> bytes:
    return struct.pack("<I", n)


def u64(n: int) -> bytes:
    return struct.pack("<Q", n)


def i64(n: int) -> bytes:
    return struct.pack("<q", n)


def encode(r: dict) -> dict:
    tombstone = r["kind"] == "tombstone"
    # A tombstone keeps no fingerprint of what was deleted.
    text = b"" if tombstone else r["text"].encode("utf-8")
    vector = [] if tombstone else r["vector"]
    edges = [] if tombstone else r["edges"]

    floats = b"".join(struct.pack("<f", x) for x in vector)
    links = u32(len(edges)) + b"".join(u32(t) + u8(kind) + u8(w) for t, kind, w in edges)
    # A record of an encrypted store signs HMAC-SHA-384 of its content under a key of the
    # store, over what it is, the record and its generation, so that nobody without the key
    # can confirm a guess of what it says.
    keyed = "hash_key" in r

    def commit(what: bytes, data: bytes) -> bytes:
        if not keyed:
            return sha384(data)
        message = what + bytes.fromhex(r["id"]) + u64(r["generation"]) + data
        return hmac.new(bytes.fromhex(r["hash_key"]), message, hashlib.sha384).digest()

    text_hash = commit(b"text", text)
    vector_hash = commit(b"vector", floats)
    edges_hash = commit(b"edges", links)

    fields = [
        r["tenant"].encode("utf-8"),
        bytes.fromhex(r["store"]),
        bytes.fromhex(r["id"]),
        u64(r["generation"]),
        u8(r["layer"]),
        i64(int(r["created_at"])),
        i64(int(r["valid_from"])),
        text_hash,
        vector_hash,
        edges_hash,
        u64(r["epoch"]),
        r["alg"].encode("ascii"),
        r["key_id"].encode("ascii"),
        u8(2 if tombstone else 1),
        u32(r["slot"]),
        u8((1 if r["superseded"] else 0) | (2 if r["adopted"] else 0) | (4 if keyed else 0)),
        u64(int(r["entity_bitmap"])),
    ]
    message = b"icarus.record.v2" + b"".join(u32(len(f)) + f for f in fields)
    return {
        "text_sha384": text_hash.hex(),
        "vector_sha384": vector_hash.hex(),
        "edges_sha384": edges_hash.hex(),
        "message": message.hex(),
    }


# 64-bit values are strings, so that no JSON reader rounds them.
INPUTS = [
    {
        "name": "a new record",
        "tenant": "acme",
        "store": "000102030405060708090a0b0c0d0e0f",
        "id": "f0e0d0c0b0a090807060504030201000",
        "generation": 1,
        "layer": 0,
        "created_at": "1700000000000000000",
        "valid_from": "1600000000000000000",
        "text": "alpha record",
        "vector": [1.0, -0.5, 0.25, 0.0],
        "edges": [],
        "epoch": 1,
        "alg": "ML-DSA-65",
        "key_id": "sig-0123456789abcdef",
        "kind": "record",
        "slot": 0,
        "superseded": False,
        "adopted": False,
        "entity_bitmap": "0",
    },
    {
        "name": "a superseded record with links, the other parameter set and non-ASCII text",
        "tenant": "acme-2_b",
        "store": "ffffffffffffffffffffffffffffffff",
        "id": "00000000000000000000000000000001",
        "generation": 7,
        "layer": 2,
        "created_at": "-1",
        "valid_from": "9223372036854775807",
        "text": "Grüße, 世界",
        "vector": [3.5, 1024.0, -2.0, 0.125],
        "edges": [[3, 1, 255], [4294967294, 5, 0]],
        "epoch": 4294967296,
        "alg": "ML-DSA-87",
        "key_id": "sig-fedcba9876543210",
        "kind": "record",
        "slot": 41,
        "superseded": True,
        "adopted": True,
        "entity_bitmap": "18446744073709551615",
    },
    {
        "name": "a tombstone",
        "tenant": "acme",
        "store": "000102030405060708090a0b0c0d0e0f",
        "id": "f0e0d0c0b0a090807060504030201000",
        "generation": 2,
        "layer": 1,
        "created_at": "1700000000000000000",
        "valid_from": "0",
        "text": "",
        "vector": [],
        "edges": [],
        "epoch": 9,
        "alg": "ML-DSA-65",
        "key_id": "sig-0123456789abcdef",
        "kind": "tombstone",
        "slot": 2,
        "superseded": False,
        "adopted": False,
        "entity_bitmap": "10",
    },
    {
        "name": "a record of an encrypted store",
        "tenant": "acme",
        "store": "000102030405060708090a0b0c0d0e0f",
        "id": "f0e0d0c0b0a090807060504030201000",
        "generation": 3,
        "layer": 0,
        "created_at": "1700000000000000000",
        "valid_from": "1600000000000000000",
        "text": "alpha record",
        "vector": [1.0, -0.5, 0.25, 0.0],
        "edges": [[3, 1, 255]],
        "epoch": 12,
        "alg": "ML-DSA-65",
        "key_id": "sig-0123456789abcdef",
        "kind": "record",
        "slot": 5,
        "superseded": False,
        "adopted": False,
        "entity_bitmap": "0",
        "hash_key": "4242424242424242424242424242424242424242424242424242424242424242",
    },
]


def vectors() -> list:
    return [{**r, **encode(r)} for r in INPUTS]


def main() -> int:
    expected = json.dumps(vectors(), indent=2, ensure_ascii=False) + "\n"
    if sys.argv[1:] == ["--write"]:
        VECTORS.write_text(expected, encoding="utf-8")
        print(f"wrote {VECTORS.name}")
        return 0
    if VECTORS.read_text(encoding="utf-8") != expected:
        print(f"{VECTORS.name} does not match this implementation", file=sys.stderr)
        return 1
    print(f"{len(INPUTS)} test vectors match")
    return 0


if __name__ == "__main__":
    sys.exit(main())
