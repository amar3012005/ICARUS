#!/usr/bin/env python3
"""Tests of the standalone verifier: NIST and RFC vectors, and stores made by the real engine.

    python3 -I test_icarus_verify.py

The store tests need Node and a built engine in ../crate/mneme-node; without them they are
skipped, the vectors are not. Set ICARUS_REQUIRE_ENGINE=1 to fail instead of skipping.
"""

import contextlib
import importlib.util
import io
import json
import os
import shutil
import struct
import subprocess
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ENGINE = os.path.join(os.path.dirname(HERE), "crate", "mneme-node")

_spec = importlib.util.spec_from_file_location("icarus_verify", os.path.join(HERE, "icarus_verify.py"))
v = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(v)


class NistVectors(unittest.TestCase):
    def test_signature_verification_matches_nist(self):
        with open(os.path.join(HERE, "testdata", "acvp-sigver.json")) as f:
            vectors = json.load(f)["vectors"]
        self.assertGreaterEqual(len(vectors), 20)
        for t in vectors:
            public, message, context, signature = (
                bytes.fromhex(t[k]) for k in ("pk", "message", "context", "signature")
            )
            if t["alg"] == v.SLH_NAME:
                got = v.slh_verify(public, message, context, signature)
            else:
                got = v.MlDsaKey(t["alg"], public).verify(message, context, signature)
            with self.subTest(alg=t["alg"], tc=t["tc"], reason=t["reason"]):
                self.assertEqual(got, t["pass"])


class DecryptionVectors(unittest.TestCase):
    def test_aes_256_gcm_siv_matches_rfc_8452(self):
        with open(os.path.join(HERE, "testdata", "rfc8452-aes256.json")) as f:
            vectors = json.load(f)["vectors"]
        self.assertGreaterEqual(len(vectors), 20)
        for i, t in enumerate(vectors):
            key, nonce, aad, plain, sealed = (
                bytes.fromhex(t[k]) for k in ("key", "nonce", "aad", "plaintext", "ciphertext")
            )
            with self.subTest(i):
                self.assertEqual(v.gcm_siv_open(key, nonce, sealed, aad), plain)
                self.assertIsNone(v.gcm_siv_open(key, nonce, flip(sealed, 0), aad))
                self.assertIsNone(v.gcm_siv_open(key, nonce, sealed, aad + b"x"))

    def test_argon2id_matches_rfc_9106(self):
        out = v.argon2id(
            b"\x01" * 32, b"\x02" * 16, 32, 3, 4, 32, secret=b"\x03" * 8, data=b"\x04" * 12
        )
        self.assertEqual(out.hex(), "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659")


def engine_built():
    if not shutil.which("node"):
        return False
    probe = "require(process.argv[1])"
    return subprocess.run(
        ["node", "-e", probe, os.path.join(ENGINE, "native.js")], capture_output=True
    ).returncode == 0


def frame(body):
    head = struct.pack("<II", len(body), len(body) ^ 0xFFFFFFFF)
    return head + body + v.sha384(head[:4] + body)[:8]


def split_log(data):
    """A log file as (header, [frame bodies])."""
    start = v.log_header(data, data[:8])[2]
    bodies = []
    while True:
        kind, body, after = v.next_frame(data, start)
        if kind != "frame":
            return data[: v.log_header(data, data[:8])[2]], bodies
        bodies.append(body)
        start = after


def flip(data, at, bit=1):
    out = bytearray(data)
    out[at] ^= bit
    return bytes(out)


def gcm_siv_seal(key, nonce, plain, aad):
    """AES-256-GCM-SIV encryption, which the verifier itself never needs."""
    outer = v.Aes256(key)
    halves = [outer.block(i.to_bytes(4, "little") + nonce)[:8] for i in range(6)]
    auth, inner = halves[0] + halves[1], v.Aes256(b"".join(halves[2:]))
    padded = lambda b: b + bytes(-len(b) % 16)
    lengths = (8 * len(aad)).to_bytes(8, "little") + (8 * len(plain)).to_bytes(8, "little")
    digest = bytearray(v.polyval(auth, padded(aad) + padded(plain) + lengths).to_bytes(16, "little"))
    for i in range(12):
        digest[i] ^= nonce[i]
    digest[15] &= 0x7F
    tag = inner.block(bytes(digest))
    counter = int.from_bytes(tag[:4], "little")
    rest = tag[4:15] + bytes((tag[15] | 0x80,))
    stream = b"".join(
        inner.block(((counter + i) & 0xFFFFFFFF).to_bytes(4, "little") + rest)
        for i in range((len(plain) + 15) // 16)
    )
    return bytes(a ^ b for a, b in zip(plain, stream)) + tag


def seal(key, context, plain):
    """A sealed blob as ICARUS writes it, under the store key `key`."""
    salt, nonce = os.urandom(32), os.urandom(12)
    header = v.SEAL_MAGIC + b"\x01\x00\x01" + key.id + salt + nonce
    blob_key = v.derive(key.root, salt, b"icarus.seal.v1")
    aad = v.encode_parts(header, key.store, key.tenant, *context)
    return header + gcm_siv_seal(blob_key, nonce, plain, aad)


def run_verifier(argv, **secrets):
    """(exit status, output), with no secret of the caller's environment and no terminal."""
    env = {k: val for k, val in os.environ.items() if not k.startswith("ICARUS_")}
    env.update(secrets)
    out = io.StringIO()
    with mock.patch.dict(os.environ, env, clear=True), mock.patch.object(v.sys, "stdin", io.StringIO()):
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = v.main(argv)
    return code, out.getvalue()


def make_stores(work, *init, **secrets):
    """Keys and stores made by the real engine in `work`. Returns the root fingerprint."""
    env = {k: val for k, val in os.environ.items() if not k.startswith(("ICARUS_", "MNEME_"))}
    env.update(
        ICARUS_HOME=os.path.join(work, "home"),
        ICARUS_ANCHOR_DIR=os.path.join(work, "anchors"),
        NO_COLOR="1",
        **secrets,
    )

    def node(*args):
        done = subprocess.run(["node", *args], env=env, capture_output=True, text=True, timeout=600)
        if done.returncode:
            raise AssertionError(f"{args[0]}: {done.stdout}{done.stderr}")
        return done.stdout

    node(os.path.join(ENGINE, "mneme-cli.js"), "init", *init)
    out = node(os.path.join(HERE, "make_test_store.mjs"), ENGINE, work)
    return out.strip().splitlines()[-1]


class Stores(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not engine_built():
            if os.environ.get("ICARUS_REQUIRE_ENGINE") == "1":
                raise AssertionError("the engine is not built")
            raise unittest.SkipTest("Node or the built engine is missing")
        cls.base = tempfile.mkdtemp(prefix="icarus-verify-")
        cls.work = os.path.join(cls.base, "work")
        os.makedirs(os.path.join(cls.work, "secret"))
        cls.root = make_stores(
            cls.work, "--key-source", "keyfile",
            "--key-file", os.path.join(cls.work, "secret", "vault.key"),
        )
        cls.keys = os.path.join(cls.work, "home", "keys")

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.base, ignore_errors=True)

    def setUp(self):
        self.tmp = tempfile.mkdtemp(dir=self.base)
        self.store = self.copy("home/data/acme")

    def copy(self, source, name="acme"):
        target = os.path.join(tempfile.mkdtemp(dir=self.tmp), name)
        shutil.copytree(os.path.join(self.work, source), target)
        return target

    def path(self, name):
        return os.path.join(self.store, name)

    def read(self, name):
        with open(self.path(name), "rb") as f:
            return f.read()

    def write(self, name, data):
        with open(self.path(name), "wb") as f:
            f.write(data)

    def verify(self, store=None, anchor="anchor.json", root=None, keys=None, extra=(), secrets=None):
        argv = [store or self.store, "--keys", keys or self.keys]
        if root != "":
            argv += ["--root", root or self.root]
        if anchor:
            argv += ["--anchor", os.path.join(self.work, anchor)]
        return run_verifier(argv + list(extra), **(secrets or {}))

    def expect(self, code, says=None, **kwargs):
        got, out = self.verify(**kwargs)
        self.assertEqual(got, code, out)
        if says:
            self.assertIn(says, out)
        return out

    def edit_log(self, name, change):
        header, bodies = split_log(self.read(name))
        change(bodies)
        self.write(name, header + b"".join(map(frame, bodies)))

    # ---- an unaltered store

    def test_clean_store_with_anchor(self):
        out = self.expect(v.OK, "0 unsigned, 0 failed")
        self.assertIn("signed deletions", out)
        self.assertNotIn(" 0 signed deletions", " " + out)

    def test_without_an_anchor_rollback_is_not_checked(self):
        self.expect(v.NOT_CHECKED, "rollback not checked", anchor=None)

    def test_an_earlier_anchor_accepts_a_newer_store(self):
        self.expect(v.OK, anchor="anchor-early.json")

    def test_writes_still_in_the_write_log_are_verified(self):
        self.expect(v.OK, "only in the write log", store=self.copy("open-copy/acme"))

    def test_root_fingerprint_is_required_and_must_match(self):
        self.expect(v.WRONG_ROOT, root="")
        self.expect(v.WRONG_ROOT, root="ab" * 48)
        grouped = ":".join(self.root[i : i + 4] for i in range(0, 96, 4)).upper()
        self.expect(v.OK, root=grouped)

    def files(self):
        return sorted(
            os.path.relpath(os.path.join(folder, name), self.store)
            for folder, _, names in os.walk(self.store)
            for name in names
        )

    def test_the_store_is_not_written(self):
        before = {n: self.read(n) for n in self.files()}
        self.expect(v.OK)
        self.assertEqual(before, {n: self.read(n) for n in self.files()})

    def test_no_file_holds_the_text(self):
        for name in self.files():
            data = self.read(name)
            for marker in (b"Tuesday", b"Wednesday", b"newer key"):
                self.assertNotIn(marker, data, name)

    # ---- rollback

    def test_an_older_copy_is_rolled_back(self):
        older = self.copy("older/acme")
        self.expect(v.ROLLED_BACK, "ROLLED BACK", store=older)
        self.expect(v.NOT_CHECKED, "rollback not checked", store=older, anchor=None)

    def test_an_anchor_that_cannot_be_read(self):
        with open(os.path.join(self.work, "bad-anchor.json"), "w") as f:
            f.write('{"format":"icarus.anchor.v1"}')
        self.expect(v.UNREADABLE, anchor="bad-anchor.json")
        self.expect(v.UNREADABLE, anchor="no-such-file.json")

    # ---- the signature ledger, with checksums recomputed as an attacker would

    def test_an_altered_record_signature(self):
        self.edit_log("shard.ledger", lambda b: b.__setitem__(-1, flip(b[-1], len(b[-1]) - 9)))
        self.expect(v.TAMPERED, "signature is not valid")

    def test_a_removed_ledger_entry(self):
        self.edit_log("shard.ledger", lambda b: b.pop())
        self.expect(v.TAMPERED)

    def test_a_missing_ledger(self):
        os.remove(self.path("shard.ledger"))
        self.expect(v.TAMPERED, "no signature ledger")

    # ---- the audit log

    def test_a_removed_audit_entry(self):
        self.edit_log("audit.log", lambda b: b.pop(2))
        self.expect(v.TAMPERED)

    def test_a_cut_audit_log(self):
        self.write("audit.log", self.read("audit.log")[:-20])
        self.expect(v.TAMPERED)

    def test_an_altered_audit_signature(self):
        self.edit_log("audit.log", lambda b: b.__setitem__(1, flip(b[1], len(b[1]) - 9)))
        self.expect(v.TAMPERED, "audit entry 2 is not validly signed")

    def test_a_missing_audit_log(self):
        os.remove(self.path("audit.log"))
        self.expect(v.TAMPERED, "audit log is missing")

    def test_one_byte_anywhere_in_the_checkpoints(self):
        whole = self.read("audit.checkpoints")
        for at in (0, len(whole) // 3, len(whole) // 2, len(whole) - 40, len(whole) - 1):
            with self.subTest(at=at):
                self.write("audit.checkpoints", whole[:at] + bytes([whole[at] ^ 1]) + whole[at + 1 :])
                code, out = self.verify()
                self.assertEqual(code, v.TAMPERED, out)
        self.write("audit.checkpoints", whole)

    def test_an_altered_checkpoint_signature(self):
        self.edit_log("audit.checkpoints", lambda b: b.__setitem__(0, flip(b[0], len(b[0]) - 9)))
        self.expect(v.TAMPERED, "not validly signed")

    # ---- the stored content, as someone with the data key but no signing key can change it

    def store_key(self):
        vault = v.Vault(self.keys, self.root)
        data_key, why = v.data_key_of(vault, "acme", None)
        self.assertIsNone(why)
        index = self.read("sealed/index")
        return v.StoreKey(data_key, index[8:24], "acme")

    def rewrite(self, region, change):
        """Reseal one region after `change(bytearray)`, and the index with its new hashes."""
        key = self.store_key()
        index = self.read("sealed/index")
        plain = key.open([b"index"], index[24:], "the index")
        r = v.Reader(plain, "the index")
        head = r.take(59)
        regions = []
        for _ in range(6):
            length = r.number(8)
            regions.append((length, [(r.number(8), r.take(48)) for _ in range(r.number(4))]))
        length, chunks = regions[region]
        self.assertEqual(len(chunks), 1, "the test store is small")
        generation = chunks[0][0]
        name = lambda g: f"sealed/{region}-{0:06}-{g:010}"
        context = lambda g: [b"chunk", bytes((region,)), bytes(4), g.to_bytes(8, "little")]
        content = bytearray(key.open(context(generation), self.read(name(generation)), "a chunk"))
        change(content)
        sealed = seal(key, context(generation + 1), bytes(content))
        os.remove(self.path(name(generation)))
        self.write(name(generation + 1), sealed)
        regions[region] = (len(content), [(generation + 1, v.sha384(sealed))])
        out = head
        for length, chunks in regions:
            out += struct.pack("<QI", length, len(chunks))
            out += b"".join(struct.pack("<Q", g) + digest for g, digest in chunks)
        self.write("sealed/index", index[:24] + seal(key, [b"index"], out))

    def poke(self, region, at, bit=1):
        def change(data):
            data[at] ^= bit

        self.rewrite(region, change)

    SLOTS, VECTORS, TEXT = 0, 1, 2

    def test_altered_text(self):
        def change(data):
            data[data.rindex(b"Tuesday")] ^= 0x20

        self.rewrite(self.TEXT, change)
        self.expect(v.TAMPERED, "the text is not what was signed")

    def test_altered_vector(self):
        self.poke(self.VECTORS, 1)
        self.expect(v.TAMPERED, "the vector is not what was signed")

    def flags(self, slot):
        return 4096 + 202 * slot + 4

    def test_a_deletion_nobody_signed(self):
        self.poke(self.SLOTS, self.flags(1))
        self.expect(v.TAMPERED, "slot 1: deleted without a signed tombstone")

    def test_a_deleted_record_put_back(self):
        def change(data):
            dead = [s for s in range(8) if data[self.flags(s)] & 1]
            self.assertTrue(dead, "the test store holds a tombstone")
            data[self.flags(dead[0])] ^= 1

        self.rewrite(self.SLOTS, change)
        self.expect(v.TAMPERED, "a deleted record reappeared")

    def test_altered_edges(self):
        # Slot 1 keeps one edge inline: target, type, weight.
        self.poke(self.SLOTS, 4096 + 202 * 1 + 170 + 5)
        self.expect(v.TAMPERED, "slot 1: the edges is not what was signed")

    def test_slots_cut_from_the_header(self):
        def change(data):
            data[12:16] = data[36:40] = (2).to_bytes(4, "little")

        self.rewrite(self.SLOTS, change)
        self.expect(v.TAMPERED, "removed from the store")

    # ---- the stored content, as someone without the key can change it

    def sealed_files(self):
        return [n for n in self.files() if n.startswith("sealed" + os.sep)]

    def test_one_changed_byte_in_any_sealed_file(self):
        self.assertGreaterEqual(len(self.sealed_files()), 4)
        for name in self.sealed_files():
            whole = self.read(name)
            for at in (0, 30, len(whole) // 2, len(whole) - 1):
                with self.subTest(file=name, at=at):
                    self.write(name, flip(whole, at))
                    self.expect(v.TAMPERED)
            self.write(name, whole)
        self.expect(v.OK)

    def test_a_removed_or_exchanged_file(self):
        chunks = [n for n in self.sealed_files() if not n.endswith("index")]
        first, second = self.read(chunks[0]), self.read(chunks[1])
        self.write(chunks[0], second)
        self.write(chunks[1], first)
        self.expect(v.TAMPERED, "not what was written")
        os.remove(self.path(chunks[0]))
        self.expect(v.TAMPERED, "not what was written")
        os.remove(self.path("sealed/index"))
        self.expect(v.TAMPERED, "index of the encrypted store is missing")
        shutil.rmtree(self.path("sealed"))
        self.expect(v.TAMPERED, "encrypted content of the store is missing")

    def test_older_data_under_newer_logs(self):
        shutil.rmtree(self.path("sealed"))
        shutil.copytree(os.path.join(self.work, "older", "acme", "sealed"), self.path("sealed"))
        self.expect(v.TAMPERED, "not as new as its logs")

    def test_a_readable_file_in_the_store(self):
        for name in ("shard.txt", "signatures.jsonl"):
            with self.subTest(name):
                self.write(name, b"a memory in the open")
                self.expect(v.TAMPERED, f"{name} is a readable file")
                os.remove(self.path(name))

    def test_what_a_stopped_flush_leaves_is_accepted(self):
        self.write("sealed/index.new", b"half written")
        self.write("sealed/2-000000-0000000999", b"never listed")
        self.expect(v.OK)

    def test_an_altered_sealed_write_log(self):
        self.store = self.copy("open-copy/acme")
        self.edit_log_after_header("shard.wal", lambda b: b.__setitem__(0, flip(b[0], len(b[0]) - 1)))
        self.expect(v.TAMPERED, "the write log was altered or moved")

    def edit_log_after_header(self, name, change):
        data = self.read(name)
        bodies, at = [], v.WAL_HEADER_LEN
        while True:
            kind, body, after = v.next_frame(data, at)
            if kind != "frame":
                break
            bodies.append(body)
            at = after
        self.assertTrue(bodies, "the write log holds writes")
        change(bodies)
        self.write(name, data[: v.WAL_HEADER_LEN] + b"".join(map(frame, bodies)))

    # ---- without the key

    def test_without_the_key_the_content_is_never_verified(self):
        missing = ["--key-file", os.path.join(self.tmp, "nothing")]
        self.expect(v.UNREADABLE, extra=missing)
        other = os.path.join(self.tmp, "other.key")
        with open(other, "wb") as f:
            f.write(os.urandom(32))
        self.expect(v.UNREADABLE, "does not open this key vault", extra=["--key-file", other])

    def test_the_key_file_can_be_elsewhere(self):
        moved = os.path.join(self.tmp, "moved.key")
        shutil.copy(os.path.join(self.work, "secret", "vault.key"), moved)
        self.expect(v.OK, extra=["--key-file", moved])
        self.expect(v.OK, secrets={"ICARUS_KEY_FILE": moved})

    # ---- keys, identity, damage

    def test_an_altered_key_bundle(self):
        keys = tempfile.mkdtemp(dir=self.tmp)
        with open(os.path.join(self.keys, "vault.json")) as f:
            vault = json.load(f)
        vault["bundle"] = vault["bundle"].replace('"generation":', '"generation":1', 1)
        with open(os.path.join(keys, "vault.json"), "w") as f:
            json.dump(vault, f)
        self.expect(v.TAMPERED, "does not match its root signature", keys=keys)

    def test_a_store_passed_off_as_another_tenant(self):
        other = self.copy("home/data/acme", name="globex")
        self.expect(v.TAMPERED, "belongs to tenant acme", store=other)

    def test_no_store(self):
        self.expect(v.UNREADABLE, store=os.path.join(self.tmp, "nothing"))

    def test_damaged_files_never_read_as_verified(self):
        names = self.sealed_files() + ["shard.ledger", "shard.wal", "audit.log", "audit.checkpoints"]
        for name in names:
            whole = self.read(name)
            half = len(whole) // 2
            for label, data in (
                ("empty", b""),
                ("noise", os.urandom(len(whole))),
                ("cut", whole[:half]),
            ):
                with self.subTest(file=name, damage=label):
                    self.write(name, data)
                    code, out = self.verify()
                    self.assertEqual(code, v.TAMPERED, out)
                    self.assertNotIn("Traceback", out)
            self.write(name, whole)


class PassphraseStore(unittest.TestCase):
    """A store whose key comes from a passphrase. Deriving it here takes about a minute."""

    def test_the_passphrase_opens_the_content(self):
        if not engine_built():
            if os.environ.get("ICARUS_REQUIRE_ENGINE") == "1":
                raise AssertionError("the engine is not built")
            raise unittest.SkipTest("Node or the built engine is missing")
        phrase = "a passphrase for the tests only"
        with tempfile.TemporaryDirectory(prefix="icarus-verify-") as work:
            root = make_stores(work, "--key-source", "passphrase", ICARUS_PASSPHRASE=phrase)
            argv = [
                os.path.join(work, "home", "data", "acme"),
                "--keys", os.path.join(work, "home", "keys"),
                "--root", root,
                "--anchor", os.path.join(work, "anchor.json"),
            ]
            code, out = run_verifier(argv)
            self.assertEqual(code, v.UNREADABLE, out)
            self.assertIn("CONTENT NOT CHECKED", out)
            self.assertIn("its content was NOT verified", out)
            code, out = run_verifier(argv, ICARUS_PASSPHRASE=phrase)
            self.assertEqual(code, v.OK, out)
            self.assertIn("0 unsigned, 0 failed", out)


if __name__ == "__main__":
    unittest.main()
