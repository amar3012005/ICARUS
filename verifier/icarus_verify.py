#!/usr/bin/env python3
"""Check an ICARUS store without ICARUS: Python's standard library only, read only.

    python3 -I icarus_verify.py STORE_DIR --keys KEYS_DIR --root FINGERPRINT [--anchor FILE]

STORE_DIR   the folder of one tenant, <data folder>/<org>
KEYS_DIR    the folder that holds vault.json (only its public part is read; no passphrase)
FINGERPRINT the root fingerprint you noted when the store was set up (`icarus key show`).
            Without it a replaced vault and a replaced store would verify, so it is required.
FILE        an anchor exported earlier with `icarus anchor export` and kept elsewhere.
            Without it a whole older copy of the store cannot be told from the current one.

Exit status: 0 verified and not older than the anchor, 1 cannot be read, 2 altered or damaged,
3 rolled back to an earlier state, 4 wrong or missing root fingerprint, 5 verified but rollback
not checked.

Run it on a store nobody is writing to, or on a copy. The signature code below is written from
FIPS 204 (ML-DSA) and FIPS 205 (SLH-DSA) and shares nothing with the Rust implementation. It is
for verification only, has had no third-party review, and is not a validated module.
"""

import argparse
import base64
import hashlib
import json
import os
import struct
import sys

OK, UNREADABLE, TAMPERED, ROLLED_BACK, WRONG_ROOT, NOT_CHECKED = 0, 1, 2, 3, 4, 5


class Tampered(Exception):
    pass


class Unreadable(Exception):
    pass


class WrongRoot(Exception):
    pass


def sha384(data):
    return hashlib.sha384(data).digest()


# --------------------------------------------------------------------------------------------
# ML-DSA verification (FIPS 204)

Q = 8380417


def _bitrev8(i):
    return int(format(i, "08b")[::-1], 2)


ZETAS = [pow(1753, _bitrev8(i), Q) for i in range(256)]

# name: (k, l, tau, lambda, gamma1, gamma2, omega, beta)
ML_DSA = {
    "ML-DSA-65": (6, 5, 49, 192, 1 << 19, (Q - 1) // 32, 55, 196),
    "ML-DSA-87": (8, 7, 60, 256, 1 << 19, (Q - 1) // 32, 75, 120),
}


def _ntt(w):
    m = 0
    length = 128
    while length:
        for start in range(0, 256, 2 * length):
            m += 1
            z = ZETAS[m]
            for j in range(start, start + length):
                t = z * w[j + length] % Q
                w[j + length] = w[j] - t
                w[j] += t
        length >>= 1
    return w


def _intt(w):
    m = 256
    length = 1
    while length < 256:
        for start in range(0, 256, 2 * length):
            m -= 1
            z = -ZETAS[m]
            for j in range(start, start + length):
                t = w[j]
                w[j] = t + w[j + length]
                w[j + length] = z * (t - w[j + length]) % Q
        length <<= 1
    return [x * 8347681 % Q for x in w]


def _unpack(data, bits):
    """256 numbers of `bits` bits each, least significant first."""
    value = int.from_bytes(data, "little")
    mask = (1 << bits) - 1
    return [(value >> (i * bits)) & mask for i in range(256)]


def _uniform_poly(seed):
    """RejNTTPoly: a polynomial of the public matrix, from SHAKE128."""
    size = 894
    while True:
        stream = hashlib.shake_128(seed).digest(size)
        out = []
        for i in range(0, size - 2, 3):
            z = stream[i] | stream[i + 1] << 8 | (stream[i + 2] & 0x7F) << 16
            if z < Q:
                out.append(z)
                if len(out) == 256:
                    return out
        size *= 2


def _sample_in_ball(seed, tau):
    size = 272
    stream = hashlib.shake_256(seed).digest(size)
    signs = int.from_bytes(stream[:8], "little")
    at = 8
    c = [0] * 256
    for i in range(256 - tau, 256):
        while True:
            if at == len(stream):
                size *= 2
                stream = hashlib.shake_256(seed).digest(size)
            j = stream[at]
            at += 1
            if j <= i:
                break
        c[i] = c[j]
        c[j] = 1 - 2 * ((signs >> (i + tau - 256)) & 1)
    return c


def _hints(y, k, omega):
    """HintBitUnpack: the positions of the hints, or None when not canonically encoded."""
    hints = []
    index = 0
    for i in range(k):
        end = y[omega + i]
        if end < index or end > omega:
            return None
        positions = y[index:end]
        if any(a >= b for a, b in zip(positions, positions[1:])):
            return None
        hints.append(set(positions))
        index = end
    if any(y[index:omega]):
        return None
    return hints


class MlDsaKey:
    """One public key, with the matrix it expands to computed once."""

    def __init__(self, alg, public):
        self.params = ML_DSA[alg]
        k, l = self.params[0], self.params[1]
        if len(public) != 32 + 320 * k:
            raise Tampered(f"a public key of {alg} has the wrong length")
        rho = public[:32]
        self.a = [[_uniform_poly(rho + bytes((s, r))) for s in range(l)] for r in range(k)]
        self.t1 = [
            _ntt([x << 13 for x in _unpack(public[32 + 320 * i : 352 + 320 * i], 10)])
            for i in range(k)
        ]
        self.tr = hashlib.shake_256(public).digest(64)

    def verify(self, message, context, signature):
        k, l, tau, lam, gamma1, gamma2, omega, beta = self.params
        head = lam // 4
        if len(signature) != head + l * 640 + omega + k or len(context) > 255:
            return False
        challenge = signature[:head]
        z = []
        for i in range(l):
            poly = [gamma1 - v for v in _unpack(signature[head + 640 * i : head + 640 * (i + 1)], 20)]
            if max(map(abs, poly)) >= gamma1 - beta:
                return False
            z.append(_ntt(poly))
        hints = _hints(signature[head + l * 640 :], k, omega)
        if hints is None:
            return False
        prefixed = bytes((0, len(context))) + context + message
        mu = hashlib.shake_256(self.tr + prefixed).digest(64)
        c = _ntt(_sample_in_ball(challenge, tau))
        a2 = 2 * gamma2
        m = (Q - 1) // a2
        encoded = bytearray()
        for r in range(k):
            row = [-x * y for x, y in zip(c, self.t1[r])]
            for s in range(l):
                row = [acc + x * y for acc, x, y in zip(row, self.a[r][s], z[s])]
            w = _intt([x % Q for x in row])
            high = []
            for i, value in enumerate(w):
                low = value % a2
                if low > gamma2:
                    low -= a2
                if value - low == Q - 1:
                    top, low = 0, low - 1
                else:
                    top = (value - low) // a2
                if i in hints[r]:
                    top = (top + 1) % m if low > 0 else (top - 1) % m
                high.append(top)
            encoded += bytes(high[2 * i] | high[2 * i + 1] << 4 for i in range(128))
        return hashlib.shake_256(mu + bytes(encoded)).digest(head) == challenge


# --------------------------------------------------------------------------------------------
# SLH-DSA-SHA2-256s verification (FIPS 205)

SLH_NAME = "SLH-DSA-SHA2-256s"
N, H, D, HP, A, K, LEN, M_BYTES = 32, 64, 8, 8, 14, 22, 67, 47
SLH_SIG_LEN = N + K * (A + 1) * N + (H + D * LEN) * N

WOTS_HASH, WOTS_PK, TREE, FORS_TREE, FORS_ROOTS = 0, 1, 2, 3, 4


def _word(value):
    return value.to_bytes(4, "big")


class _Slh:
    def __init__(self, seed):
        self.f_state = hashlib.sha256(seed + bytes(64 - N))
        self.h_state = hashlib.sha512(seed + bytes(128 - N))

    def f(self, adrs, data):
        state = self.f_state.copy()
        state.update(adrs + data)
        return state.digest()[:N]

    def h(self, adrs, data):
        state = self.h_state.copy()
        state.update(adrs + data)
        return state.digest()[:N]


def _adrs(layer, tree, kind, a=0, b=0, c=0):
    """The compressed address of the SHA-2 parameter sets: 22 bytes."""
    return (
        bytes((layer,))
        + tree.to_bytes(8, "big")
        + bytes((kind,))
        + _word(a)
        + _word(b)
        + _word(c)
    )


def _base_2b(data, bits, count):
    value = int.from_bytes(data, "big")
    total = len(data) * 8
    return [(value >> (total - bits * (i + 1))) & ((1 << bits) - 1) for i in range(count)]


def _wots_public(hashes, signature, message, layer, tree, pair):
    digits = _base_2b(message, 4, 2 * N)
    checksum = sum(15 - d for d in digits) << 4
    digits += _base_2b(checksum.to_bytes(2, "big"), 4, 3)
    ends = []
    for i, start in enumerate(digits):
        node = signature[i * N : (i + 1) * N]
        for step in range(start, 15):
            node = hashes.f(_adrs(layer, tree, WOTS_HASH, pair, i, step), node)
        ends.append(node)
    return hashes.h(_adrs(layer, tree, WOTS_PK, pair), b"".join(ends))


def _climb(hashes, node, path, index, address):
    """Hash up a tree. `address(height, index)` names the parent being computed."""
    for level in range(len(path) // N):
        sibling = path[level * N : (level + 1) * N]
        pair = node + sibling if index % 2 == 0 else sibling + node
        index >>= 1
        node = hashes.h(address(level + 1, index), pair)
    return node


def slh_verify(public, message, context, signature):
    if len(public) != 2 * N or len(signature) != SLH_SIG_LEN or len(context) > 255:
        return False
    seed, root = public[:N], public[N:]
    prefixed = bytes((0, len(context))) + context + message
    r = signature[:N]
    inner = hashlib.sha512(r + seed + root + prefixed).digest()
    digest = hashlib.sha512(r + seed + inner + _word(0)).digest()[:M_BYTES]
    md = digest[:39]
    tree = int.from_bytes(digest[39:46], "big") % (1 << (H - HP))
    leaf = digest[46] % (1 << HP)

    hashes = _Slh(seed)
    roots = []
    at = N
    for i, index in enumerate(_base_2b(md, A, K)):
        position = (i << A) + index
        node = hashes.f(_adrs(0, tree, FORS_TREE, leaf, 0, position), signature[at : at + N])
        path = signature[at + N : at + (A + 1) * N]
        for level in range(A):
            sibling = path[level * N : (level + 1) * N]
            pair = node + sibling if (index >> level) % 2 == 0 else sibling + node
            position >>= 1
            node = hashes.h(_adrs(0, tree, FORS_TREE, leaf, level + 1, position), pair)
        roots.append(node)
        at += (A + 1) * N
    node = hashes.h(_adrs(0, tree, FORS_ROOTS, leaf), b"".join(roots))

    for layer in range(D):
        if layer:
            leaf = tree % (1 << HP)
            tree >>= HP
        wots = signature[at : at + LEN * N]
        path = signature[at + LEN * N : at + (LEN + HP) * N]
        at += (LEN + HP) * N
        node = _wots_public(hashes, wots, node, layer, tree, leaf)
        node = _climb(
            hashes, node, path, leaf, lambda height, index: _adrs(layer, tree, TREE, 0, height, index)
        )
    return node == root


# --------------------------------------------------------------------------------------------
# Byte formats

FRAME_MAX = 64 * 1024 * 1024
MAX_TEXT = 65536
NO_TARGET = 0xFFFFFFFF


class Reader:
    def __init__(self, data, what):
        self.data, self.at, self.what = data, 0, what

    def take(self, n):
        if n < 0 or self.at + n > len(self.data):
            raise Tampered(f"{self.what} is cut short or altered")
        out = self.data[self.at : self.at + n]
        self.at += n
        return out

    def number(self, size, signed=False):
        return int.from_bytes(self.take(size), "little", signed=signed)

    def field(self, size=None):
        out = self.take(self.number(4))
        if size is not None and len(out) != size:
            raise Tampered(f"{self.what} holds a field of the wrong size")
        return out

    def text(self):
        try:
            return self.field().decode("utf-8")
        except UnicodeDecodeError:
            raise Tampered(f"{self.what} holds text that is not UTF-8") from None

    def uint(self, size):
        return int.from_bytes(self.field(size), "little")

    def int64(self):
        return int.from_bytes(self.field(8), "little", signed=True)

    def done(self):
        if self.at != len(self.data):
            raise Tampered(f"{self.what} has bytes left over")


def next_frame(data, at):
    """('frame', body, end) | ('end' | 'torn' | 'corrupt', None, at)"""
    left = len(data) - at
    if left == 0:
        return "end", None, at

    def zeros(start):
        return data.count(0, start) == len(data) - start

    if left < 8:
        return "torn", None, at
    length, inverse = struct.unpack_from("<II", data, at)
    if inverse != length ^ 0xFFFFFFFF or length > FRAME_MAX:
        return ("torn" if zeros(at) else "corrupt"), None, at
    end = at + 8 + length + 8
    if left < 8 + length + 8:
        return "torn", None, at
    body = data[at + 8 : end - 8]
    if sha384(data[at : at + 4] + body)[:8] != data[end - 8 : end]:
        return ("torn" if zeros(end) else "corrupt"), None, at
    return "frame", body, end


def whole_frames(data, start, end, what):
    """The frames of data[start:end], every byte of which must belong to one."""
    part = data[:end]
    at = start
    while at < end:
        kind, body, after = next_frame(part, at)
        if kind != "frame":
            raise Tampered(f"{what} was altered at byte {at}")
        yield body
        at = after


def log_header(data, magic):
    """(store id, tenant, header length) or None."""
    if len(data) < 36 or data[:8] != magic or data[8:10] != b"\x01\x00":
        return None
    tenant_len = int.from_bytes(data[10:12], "little")
    end = 28 + tenant_len
    if len(data) < end + 8 or sha384(data[:end])[:8] != data[end : end + 8]:
        return None
    try:
        tenant = data[28:end].decode("utf-8")
    except UnicodeDecodeError:
        return None
    return data[12:28], tenant, end + 8


WAL_HEADER_LEN = 44


def wal_header(data):
    """(ledger length, audit length, epoch) or None."""
    if len(data) < WAL_HEADER_LEN or data[:8] != b"ICWAL003" or data[8:10] != b"\x01\x00":
        return None
    if sha384(data[:36])[:8] != data[36:44]:
        return None
    return struct.unpack_from("<QQQ", data, 12)


def edges_hash(edges):
    return sha384(
        len(edges).to_bytes(4, "little")
        + b"".join(target.to_bytes(4, "little") + bytes((kind, weight)) for target, kind, weight in edges)
    )


class Record:
    """One version of one record, as its signature covers it."""

    def __init__(self, raw):
        if not raw.startswith(b"icarus.record.v2"):
            raise Tampered("a ledger entry is not a record")
        r = Reader(raw[16:], "a signed record")
        self.raw = raw
        self.tenant = r.text()
        self.store = r.field(16)
        self.id = r.field(16)
        self.generation = r.uint(8)
        self.layer = r.uint(1)
        self.created_at = r.int64()
        self.valid_from = r.int64()
        self.text_hash = r.field(48)
        self.vector_hash = r.field(48)
        self.edges_hash = r.field(48)
        self.epoch = r.uint(8)
        self.alg = r.text()
        self.key_id = r.text()
        kind = r.uint(1)
        self.slot = r.uint(4)
        state = r.uint(1)
        self.entity_bitmap = r.uint(8)
        r.done()
        if self.alg not in ML_DSA or kind not in (1, 2) or state not in range(4):
            raise Tampered("a signed record holds a value ICARUS never writes")
        self.deleted = kind == 2
        self.superseded = bool(state & 1)
        self.adopted = bool(state & 2)

    def touched(self):
        """What the audit entry of this write must say about it."""
        return (self.slot, self.id, self.generation, self.deleted, sha384(self.raw))

    def mismatch(self, image):
        """The first thing about `image` that is not what was signed."""
        for name, signed, found in (
            ("deletion state", self.deleted, image.deleted),
            ("superseded state", self.superseded, image.superseded),
            ("layer", self.layer, image.layer),
            ("creation time", self.created_at, image.created_at),
            ("valid-from time", self.valid_from, image.valid_from),
            ("entity bitmap", self.entity_bitmap, image.entity_bitmap),
        ):
            if signed != found:
                return name
        if self.text_hash != sha384(image.text):
            return "text"
        if self.vector_hash != sha384(image.vector):
            return "vector"
        if self.edges_hash != edges_hash(image.edges):
            return "edges"
        return None


SOURCES = ("api", "cli", "daemon", "mcp", "migration", "node", "python", "tui")


class AuditEntry:
    def __init__(self, raw):
        if not raw.startswith(b"icarus.audit.v1"):
            raise Tampered("an audit entry cannot be read")
        r = Reader(raw[15:], "an audit entry")
        self.tenant = r.text()
        self.store = r.field(16)
        self.seq = r.uint(8)
        self.prev = r.field(48)
        r.int64()
        op = r.uint(1)
        source = r.text()
        self.alg = r.text()
        self.key_id = r.text()
        changes = r.field()
        r.done()
        if op not in range(1, 9) or source not in SOURCES or self.alg not in ML_DSA or len(changes) % 77:
            raise Tampered("an audit entry holds a value ICARUS never writes")
        self.changes = []
        for at in range(0, len(changes), 77):
            slot, identity, generation, kind, digest = struct.unpack_from("<I16sQB48s", changes, at)
            if kind not in (1, 2):
                raise Tampered("an audit entry holds a value ICARUS never writes")
            self.changes.append((slot, identity, generation, kind == 2, digest))


class Checkpoint:
    def __init__(self, raw):
        if not raw.startswith(b"icarus.audit.checkpoint.v1"):
            raise Tampered("the audit checkpoints were altered")
        r = Reader(raw[26:], "an audit checkpoint")
        self.tenant = r.text()
        self.store = r.field(16)
        self.seq = r.uint(8)
        self.head = r.field(48)
        r.int64()
        r.done()


def lz4_block(data, size):
    out = bytearray()
    at = 0

    def extended(value):
        nonlocal at
        if value == 15:
            while True:
                byte = data[at]
                at += 1
                value += byte
                if byte != 255 or value > size:
                    break
        return value

    while at < len(data):
        token = data[at]
        at += 1
        literals = extended(token >> 4)
        if at + literals > len(data) or len(out) + literals > size:
            raise ValueError("bad block")
        out += data[at : at + literals]
        at += literals
        if at >= len(data):
            break
        offset = data[at] | data[at + 1] << 8
        at += 2
        length = extended(token & 15) + 4
        if offset == 0 or offset > len(out) or len(out) + length > size:
            raise ValueError("bad block")
        start = len(out) - offset
        for i in range(length):
            out.append(out[start + i])
    if len(out) != size:
        raise ValueError("bad block")
    return bytes(out)


class Image:
    def __init__(self, deleted, superseded, layer, created_at, valid_from, entity_bitmap,
                 text=b"", vector=b"", edges=()):
        self.deleted, self.superseded, self.layer = deleted, superseded, layer
        self.created_at, self.valid_from = created_at, valid_from
        self.entity_bitmap, self.text, self.vector = entity_bitmap, text, vector
        self.edges = list(edges)


class Segment:
    """The slot files of a store: shard.amr, .vec, .txt and .edg.

    A compaction that was stopped after its commit point left its journal, shard.compaction.
    It is applied here in memory, as ICARUS does on disk when it next opens the store.
    """

    def __init__(self, folder):
        self.amr = read_file(os.path.join(folder, "shard.amr"))
        self.vec = read_file(os.path.join(folder, "shard.vec"))
        journal = read_file(os.path.join(folder, "shard.compaction"), missing=b"")
        self.moved = compaction_moves(journal) if journal else {}

        def region(name):
            # With a journal, the new file is the one to read until it has been renamed.
            after = os.path.join(folder, f"shard.{name}.next")
            return after if journal and os.path.exists(after) else os.path.join(folder, f"shard.{name}")

        self.txt = read_file(region("txt"))
        self.edg = read_file(region("edg"), missing=b"")
        if len(self.amr) < 4096 or self.amr[:6] != b"AMR\x00\x00\x00":
            raise Tampered("shard.amr is not a slot file")
        version = int.from_bytes(self.amr[6:8], "little")
        self.dim, count = struct.unpack_from("<II", self.amr, 8)
        committed = int.from_bytes(self.amr[36:40], "little")
        if version > 1 or not 0 < self.dim <= 65536:
            raise Tampered("the header of shard.amr was altered")
        held = min((len(self.amr) - 4096) // 202, len(self.vec) // (4 * self.dim))
        if (count if version == 0 else max(count, committed)) > held:
            raise Tampered(f"shard.amr claims more slots than the files hold ({held})")
        # Slots appended after the last flush are dropped, as ICARUS does when it opens.
        self.count = min(count, committed) if version else count

    def image(self, i):
        slot = self.amr[4096 + 202 * i : 4096 + 202 * (i + 1)]
        ident, flags, created_at, valid_from, ptr, packed, raw = struct.unpack_from("<IHqqIII", slot, 0)
        if ident != i:
            raise ValueError(f"slot {i} carries the id {ident}")
        image = Image(
            bool(flags & 0x01), bool(flags & 0x20), (flags >> 8) & 3, created_at, valid_from,
            int.from_bytes(slot[162:170], "little"),
        )
        if image.deleted:
            return image
        new_ptr, new_edges = self.moved.get(i, (None, None))
        ptr = ptr if new_ptr is None else new_ptr
        if raw > MAX_TEXT or packed > 2 * MAX_TEXT:
            raise ValueError("impossible length")
        if packed:
            if ptr + packed > len(self.txt):
                raise ValueError("text outside the text file")
            image.text = lz4_block(self.txt[ptr : ptr + packed], raw)
        image.vector = self.vec[4 * self.dim * i : 4 * self.dim * (i + 1)]
        adjacency = slot[170:202]
        if flags & 0x10:
            start, count = struct.unpack_from("<II", adjacency, 0)
            start = start if new_edges is None else new_edges
            if start + 8 * count > len(self.edg):
                raise ValueError("edges outside the edge file")
            image.edges = [struct.unpack_from("<IBB", self.edg, start + 8 * n) for n in range(count)]
        else:
            inline = (struct.unpack_from("<IBB", adjacency, 8 * n) for n in range(4))
            image.edges = [e for e in inline if e[0] != NO_TARGET and e[1] != 0]
        return image


def compaction_moves(journal):
    """The new text and edge offsets per slot, from the journal of a compaction."""
    body, checksum = journal[:-8], journal[-8:]
    value = 0xCBF29CE484222325
    for byte in body:
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    if (
        len(body) < 28
        or body[:8] != b"ICRSCMP1"
        or value.to_bytes(8, "little") != checksum
        or len(body) != 28 + 13 * int.from_bytes(body[24:28], "little")
    ):
        raise Tampered("the compaction journal shard.compaction is damaged")
    moves = {}
    for at in range(28, len(body), 13):
        slot, kinds, text_ptr, edge_ptr = struct.unpack_from("<IBII", body, at)
        moves[slot] = (text_ptr if kinds & 1 else None, edge_ptr if kinds & 2 else None)
    return moves


def read_file(path, missing=None):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        if missing is not None:
            return missing
        raise Unreadable(f"{path} is not there") from None
    except OSError as e:
        raise Unreadable(f"{path} cannot be read: {e.strerror}") from None


# --------------------------------------------------------------------------------------------
# The key vault: only its public half

CTX_BUNDLE = b"icarus.bundle.v1"
CTX_TRANSITION = b"icarus.transition.v1"
CTX_RECORD = b"icarus.record.v1"
CTX_AUDIT = b"icarus.audit.v1"
CTX_CHECKPOINT = b"icarus.checkpoint.v1"


def fields(*parts):
    return b"".join(len(p).to_bytes(4, "little") + p for p in parts)


def unb64(text):
    return base64.b64decode(text, validate=True)


def key_id_of(alg, public):
    return sha384(fields(alg.encode(), public))[:16].hex()


class Vault:
    def __init__(self, keys, pinned):
        path = os.path.join(keys, "vault.json") if os.path.isdir(keys) else keys
        try:
            outer = json.loads(read_file(path))
            if outer["format"] != "icarus.vault.v1":
                raise Unreadable(f"key vault format {outer['format']} is not known to this verifier")
            text = outer["bundle"]
            signature = unb64(outer["bundle_signature"])
            bundle = json.loads(text)
            root = unb64(bundle["root"]["public"])
        except (ValueError, KeyError, TypeError):
            raise Tampered("the key vault cannot be read") from None
        self.fingerprint = hashlib.sha384(root).hexdigest()
        if self.fingerprint != pinned:
            raise WrongRoot(
                f"the root key of this vault is {self.fingerprint}, not the one you gave"
            )
        if not slh_verify(root, text.encode(), CTX_BUNDLE, signature):
            raise Tampered("the public key bundle does not match its root signature")
        self.bundle = bundle
        self.generation = bundle["generation"]
        self.cache = {}
        for tenant, entry in bundle["tenants"].items():
            for change in entry["transitions"]:
                message = fields(
                    bundle["vault_id"].encode(), tenant.encode(), change["old_key_id"].encode(),
                    change["new_key_id"].encode(), change["at"].to_bytes(8, "little"),
                )
                if not self.verify(tenant, change["old_key_id"], None, message, CTX_TRANSITION,
                                   unb64(change["signature"])):
                    raise Tampered(f"tenant {tenant}: a key change is not signed by the key it replaced")

    def verify(self, tenant, key_id, alg, message, context, signature):
        """A signature by a key this tenant has or had. A key of another tenant never counts."""
        if (tenant, key_id) not in self.cache:
            keys = self.bundle["tenants"].get(tenant, {}).get("signing_keys", [])
            found = None
            for key in keys:
                if key["key_id"] == key_id and key["alg"] in ML_DSA:
                    public = unb64(key["public"])
                    if key_id_of(key["alg"], public) == key_id:
                        found = (key["alg"], MlDsaKey(key["alg"], public))
                    break
            self.cache[(tenant, key_id)] = found
        found = self.cache[(tenant, key_id)]
        if found is None or (alg is not None and found[0] != alg):
            return False
        return found[1].verify(message, context, signature)

    def verify_checkpoint(self, key_id, message, signature):
        for key in self.bundle["checkpoint_keys"]:
            if key["key_id"] == key_id and key["alg"] == SLH_NAME:
                public = unb64(key["public"])
                return key_id_of(SLH_NAME, public) == key_id and slh_verify(
                    public, message, CTX_CHECKPOINT, signature
                )
        return False


# --------------------------------------------------------------------------------------------
# The store

GENESIS = b"icarus.audit.genesis"


class Chain:
    """The audit log as it is read: every entry must follow the one before it."""

    def __init__(self, store, tenant):
        self.store, self.tenant = store, tenant
        self.seq = 0
        self.head = sha384(GENESIS + fields(store, tenant.encode()))
        self.heads = [self.head]
        self.slots = {}

    def push(self, raw):
        entry = AuditEntry(raw)
        number = self.seq + 1
        if entry.tenant != self.tenant or entry.store != self.store:
            raise Tampered("an audit entry belongs to another store")
        if entry.seq != number or entry.prev != self.head:
            raise Tampered(
                f"the audit log is broken at write {number}: an entry was removed, moved or altered"
            )
        self.seq = number
        self.head = sha384(raw)
        self.heads.append(self.head)
        for change in entry.changes:
            self.slots[change[0]] = change[4]
        return entry


class Report:
    def __init__(self):
        self.verified = self.deleted = self.writes = self.checkpointed = self.pending = 0
        self.adopted = 0
        self.unsigned = []
        self.failures = []


def read_write_log(wal, epoch):
    """The committed transactions not yet copied out. An unfinished last one never happened."""
    at = WAL_HEADER_LEN
    out = []
    while True:
        kind, body, after = next_frame(wal, at)
        if kind in ("end", "torn"):
            return out
        if kind == "corrupt":
            raise Tampered("the write log was altered")
        r = Reader(body, "the write log")
        if r.number(8) != epoch + len(out) + 1:
            raise Tampered("the write log is out of order")
        entry, entry_signature = r.field(), r.field()
        changes = []
        for _ in range(r.number(2)):
            record = Record(r.field())
            signature = r.field()
            text = r.field()
            vector = r.take(4 * r.number(4))
            edges = [struct.unpack("<IBB", r.take(6)) for _ in range(r.number(4))]
            if record.epoch != epoch + len(out) + 1:
                raise Tampered("the write log was altered")
            image = Image(
                record.deleted, record.superseded, record.layer, record.created_at,
                record.valid_from, record.entity_bitmap, text, vector, edges,
            )
            changes.append((record, signature, image))
        r.done()
        out.append((entry, entry_signature, changes))
        at = after


def read_checkpoints(folder, store, tenant):
    data = read_file(os.path.join(folder, "audit.checkpoints"), missing=b"")
    if not data:
        return []
    header = log_header(data, b"ICACKPT1")
    if header is None or header[:2] != (store, tenant):
        raise Tampered("the audit checkpoints are not those of this store")
    at = header[2]
    out = []
    while True:
        kind, body, after = next_frame(data, at)
        if kind in ("end", "torn"):
            return out
        if kind == "corrupt":
            raise Tampered("the audit checkpoints were altered")
        r = Reader(body, "an audit checkpoint")
        message, key_id, signature = r.field(), r.text(), r.field()
        r.done()
        out.append((Checkpoint(message), message, key_id, signature))
        at = after


def verify_store(folder, tenant, vault, report):
    """Everything about the store but its age. Returns (store id, chain)."""
    there = lambda name: os.path.exists(os.path.join(folder, name))
    if not os.path.isdir(folder):
        raise Unreadable(f"{folder} is not a folder")
    if not there("shard.ledger"):
        if there("shard.amr"):
            raise Tampered(
                "there is no signature ledger: a store of ICARUS 0.1.x, or the ledger was removed"
            )
        raise Unreadable(f"there is no ICARUS store in {folder}")
    path = lambda name: os.path.join(folder, name)
    for left in ("shard.txt.compact", "shard.edg.compact"):
        if there(left):
            report.failures.append(
                f"a compaction by an earlier ICARUS was interrupted and left {left}: ICARUS refuses to open this store"
            )
    ledger = read_file(path("shard.ledger"))
    header = log_header(ledger, b"ICLEDGR2")
    if header is None:
        raise Tampered("the signature ledger header was altered")
    store, named, ledger_start = header
    if named != tenant:
        raise Tampered(f"this signature ledger belongs to tenant {named}, not {tenant}")
    if not there("audit.log"):
        raise Tampered("the audit log is missing")
    audit = read_file(path("audit.log"))
    audit_head = log_header(audit, b"ICAUDIT1")
    if audit_head is None or audit_head[:2] != (store, tenant):
        raise Tampered("the audit log header was altered")
    audit_start = audit_head[2]
    if not there("shard.wal"):
        raise Tampered("the write log is missing")
    wal = read_file(path("shard.wal"))
    at = wal_header(wal)
    if at is None:
        raise Tampered("the write log was altered")
    # A compaction that stopped between replacing the ledger and replacing the write log.
    if len(wal) == WAL_HEADER_LEN and at[0] != len(ledger) and there("shard.wal.tmp"):
        next_wal = read_file(path("shard.wal.tmp"))
        if wal_header(next_wal) == (len(ledger), at[1], at[2]):
            wal, at = next_wal, wal_header(next_wal)
    trusted, audit_len, epoch = at
    logged = read_write_log(wal, epoch)

    if not ledger_start <= trusted <= len(ledger):
        raise Tampered("the signature ledger is shorter than its checkpoint")
    latest = {}
    last_epoch = 0
    for body in whole_frames(ledger, ledger_start, trusted, "the signature ledger"):
        r = Reader(body, "a ledger entry")
        record, signature = Record(r.field()), r.field()
        r.done()
        if record.tenant != tenant or record.store != store:
            raise Tampered("a ledger entry belongs to another store")
        if record.epoch < last_epoch:
            raise Tampered("the signature ledger is out of order")
        before = latest.get(record.slot)
        if before and before[0].id == record.id and before[0].generation >= record.generation:
            raise Tampered("the signature ledger repeats an older version")
        last_epoch = record.epoch
        latest[record.slot] = (record, signature)
    if last_epoch > epoch:
        raise Tampered("the write log is older than the signature ledger")

    if not audit_start <= audit_len <= len(audit):
        raise Tampered("the audit log is shorter than its checkpoint")
    checkpoints = read_checkpoints(folder, store, tenant)
    chain = Chain(store, tenant)

    def entry_signed(entry, raw, signature):
        if not vault.verify(tenant, entry.key_id, entry.alg, raw, CTX_AUDIT, signature):
            report.failures.append(f"audit entry {entry.seq} is not validly signed")

    for body in whole_frames(audit, audit_start, audit_len, "the audit log"):
        r = Reader(body, "an audit entry")
        raw, signature = r.field(), r.field()
        r.done()
        entry_signed(chain.push(raw), raw, signature)
    if chain.seq != epoch:
        raise Tampered("the audit log does not reach the last checkpoint: it was cut")

    overlay = {}
    if not logged:
        if len(ledger) != trusted:
            raise Tampered("the write log does not account for the end of the signature ledger")
        if len(audit) != audit_len:
            raise Tampered("the write log does not account for the end of the audit log")
    else:
        final = epoch + len(logged)
        # Whatever was already copied out must be writes this log knows.
        for data, start, parse, what in (
            (ledger, trusted, lambda body: Record(Reader(body, "a ledger entry").field()).epoch,
             "signature ledger"),
            (audit, audit_len, lambda body: AuditEntry(Reader(body, "an audit entry").field()).seq,
             "audit log"),
        ):
            while True:
                kind, body, after = next_frame(data, start)
                if kind != "frame":
                    break
                if parse(body) > final:
                    raise Tampered(f"the write log is older than the {what}")
                start = after
        for raw, entry_signature, changes in logged:
            entry = chain.push(raw)
            entry_signed(entry, raw, entry_signature)
            if entry.changes != [record.touched() for record, _, _ in changes]:
                raise Tampered("the write log holds an entry that does not verify")
            for record, signature, image in changes:
                if record.tenant != tenant or record.store != store:
                    raise Tampered("the write log belongs to another store")
                if record.mismatch(image):
                    raise Tampered("the write log holds an entry that does not verify")
                overlay[record.slot] = image
                latest[record.slot] = (record, signature)
        report.pending = len(logged)
    report.writes = chain.seq

    for checkpoint, message, key_id, signature in checkpoints:
        if checkpoint.seq > chain.seq:
            report.failures.append(
                f"the audit log ends at write {chain.seq}, but write {checkpoint.seq} has a "
                "checkpoint: it was cut"
            )
        elif (checkpoint.store, checkpoint.tenant) != (store, tenant) or chain.heads[
            checkpoint.seq
        ] != checkpoint.head:
            report.failures.append(f"the checkpoint at write {checkpoint.seq} is of another history")
        elif not vault.verify_checkpoint(key_id, message, signature):
            report.failures.append(f"the checkpoint at write {checkpoint.seq} is not validly signed")
        else:
            report.checkpointed = max(report.checkpointed, checkpoint.seq)

    # The log names exactly the latest version of every slot.
    for slot, (record, _) in latest.items():
        if chain.slots.get(slot) != sha384(record.raw):
            report.failures.append(f"the signature ledger and the audit log disagree on slot {slot}")
    for slot in chain.slots:
        if slot not in latest:
            report.failures.append(f"slot {slot} is in the audit log but was removed from the ledger")

    check_slots(folder, tenant, vault, latest, overlay, report)
    return store, chain


def check_slots(folder, tenant, vault, latest, overlay, report):
    segment = Segment(folder)
    count = max([segment.count] + [slot + 1 for slot in overlay])
    ids = {}
    for slot in range(max([count] + [s + 1 for s in latest])):
        found = latest.get(slot)
        if found is None:
            if slot >= count:
                continue
            flags = int.from_bytes(segment.amr[4096 + 202 * slot + 4 : 4096 + 202 * slot + 6], "little")
            if flags & 1:
                report.failures.append(f"slot {slot}: deleted without a signed tombstone")
            else:
                report.unsigned.append(slot)
            continue
        record, signature = found
        if slot >= count:
            report.failures.append(f"slot {slot}: the record was removed from the store")
            continue
        try:
            image = overlay.get(slot) or segment.image(slot)
        except (ValueError, IndexError, struct.error) as e:
            report.failures.append(f"slot {slot}: cannot be read: {e}")
            continue
        wrong = None
        if image.deleted and not record.deleted:
            wrong = "deleted without a signed tombstone"
        elif record.deleted and not image.deleted:
            wrong = "a deleted record reappeared"
        elif record.mismatch(image):
            wrong = f"the {record.mismatch(image)} is not what was signed"
        elif not vault.verify(tenant, record.key_id, record.alg, record.raw, CTX_RECORD, signature):
            wrong = "the signature is not valid"
        if wrong:
            report.failures.append(f"slot {slot}: {wrong}")
        elif record.deleted:
            report.deleted += 1
        elif record.id in ids:
            report.failures.append(f"slot {slot}: carries the same record id as slot {ids[record.id]}")
        else:
            ids[record.id] = slot
            report.verified += 1
            report.adopted += record.adopted


# --------------------------------------------------------------------------------------------
# The anchor

ANCHOR_KEYS = {"format", "tenant", "store", "epoch", "head", "root", "vault_generation"}


def read_anchor(path):
    try:
        anchor = json.loads(read_file(path))
        if set(anchor) != ANCHOR_KEYS or anchor["format"] != "icarus.anchor.v1":
            raise ValueError
        if not all(isinstance(anchor[k], int) for k in ("epoch", "vault_generation")):
            raise ValueError
    except (ValueError, TypeError):
        raise Unreadable(f"{path} is not an ICARUS anchor this verifier knows") from None
    return anchor


def judge(anchor, tenant, store, chain, vault):
    """Why the store is older than, or other than, what the anchor saw; None when it is not."""
    epoch = anchor["epoch"]
    if anchor["tenant"] != tenant:
        return f"the anchor is of tenant {anchor['tenant']}"
    if anchor["store"] != store.hex():
        return "the anchor saw another store here: this one replaced it"
    if anchor["root"] != vault.fingerprint:
        return "the key vault is not the one the anchor saw"
    if vault.generation < anchor["vault_generation"]:
        return "the key vault is older than the one the anchor saw"
    if chain.seq < epoch:
        return (
            f"the store is at write {chain.seq}, the anchor has seen write {epoch}: "
            "an older copy was put back"
        )
    if epoch < 0 or chain.heads[epoch].hex() != anchor["head"]:
        return f"the store's history differs from what the anchor saw at write {epoch}"
    return None


# --------------------------------------------------------------------------------------------


class Arguments(argparse.ArgumentParser):
    def error(self, message):
        self.print_usage(sys.stderr)
        sys.stderr.write(f"error: {message}\n")
        sys.exit(UNREADABLE)


def run(args):
    pinned = "".join(c for c in (args.root or "") if c in "0123456789abcdefABCDEF").lower()
    if not pinned:
        raise WrongRoot("give the root fingerprint you noted outside the store: --root")
    folder = os.path.abspath(args.store)
    tenant = args.org or os.path.basename(folder)
    anchor = read_anchor(args.anchor) if args.anchor else None
    vault = Vault(args.keys, pinned)
    report = Report()
    store, chain = verify_store(folder, tenant, vault, report)

    for failure in report.failures:
        print(f"FAIL {failure}")
    for slot in report.unsigned:
        print(f"FAIL slot {slot}: no signature")
    print(
        f"{report.verified} verified, {report.deleted} signed deletions, "
        f"{len(report.unsigned)} unsigned, {len(report.failures)} failed."
    )
    if report.adopted:
        print(
            f"{report.adopted} of the verified records were adopted from a 0.1.x store: they are "
            "signed, but nothing proves who wrote them before that."
        )
    print(f"audit log: {report.writes} writes, {report.checkpointed} under a signed checkpoint.")
    if report.pending:
        print(f"{report.pending} committed writes are still only in the write log (not closed cleanly).")
    rolled = None
    if anchor is None:
        print("rollback not checked: no anchor was given.")
    else:
        rolled = judge(anchor, tenant, store, chain, vault)
        if rolled:
            print(f"ROLLED BACK: {rolled}.")
        else:
            print(f"not rolled back: at or after write {anchor['epoch']}, the last one the anchor saw.")

    if report.failures or report.unsigned:
        print(f'store "{tenant}" did NOT verify.')
        return TAMPERED
    if rolled:
        print(f'store "{tenant}" did NOT verify.')
        return ROLLED_BACK
    if anchor is None:
        print(f'store "{tenant}": every record and the audit log verify; its age was not checked.')
        return NOT_CHECKED
    print(f'store "{tenant}": every record and the audit log verify.')
    return OK


def main(argv=None):
    parser = Arguments(
        description="Check an ICARUS store with the Python standard library only.",
        epilog="exit status: 0 verified, 1 cannot be read, 2 altered, 3 rolled back, "
        "4 wrong or missing root fingerprint, 5 verified but rollback not checked",
    )
    parser.add_argument("store", help="the folder of one tenant: <data folder>/<org>")
    parser.add_argument("--keys", required=True, help="the folder that holds vault.json")
    parser.add_argument("--root", help="the root fingerprint you expect")
    parser.add_argument("--anchor", help="an exported anchor, to check the store is not older")
    parser.add_argument("--org", help="the tenant, if the folder was renamed")
    args = parser.parse_args(argv)
    try:
        return run(args)
    except Unreadable as e:
        print(f"cannot verify: {e}", file=sys.stderr)
        return UNREADABLE
    except WrongRoot as e:
        print(f"cannot verify: {e}", file=sys.stderr)
        return WRONG_ROOT
    except Tampered as e:
        print(f"FAIL {e}")
        print("the store did NOT verify.")
        return TAMPERED
    except OSError as e:
        print(f"cannot verify: {e}", file=sys.stderr)
        return UNREADABLE
    except Exception as e:  # nothing unexpected may ever read as success
        print(f"FAIL malformed data ({type(e).__name__})")
        print("the store did NOT verify.")
        return TAMPERED


if __name__ == "__main__":
    sys.exit(main())
