#!/usr/bin/env python3
"""Tests of the standalone verifier: NIST vectors, and stores made by the real engine.

    python3 -I test_icarus_verify.py

The store tests need Node and a built engine in ../crate/mneme-node; without them they are
skipped, the NIST vectors are not. Set ICARUS_REQUIRE_ENGINE=1 to fail instead of skipping.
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


def journal(text_len, edge_len, moves):
    """A compaction journal as ICARUS writes it: {slot: (text offset, edge offset)}."""
    body = b"ICRSCMP1" + struct.pack("<QQI", text_len, edge_len, len(moves))
    for slot, (text_ptr, edge_ptr) in sorted(moves.items()):
        kinds = (text_ptr is not None) + 2 * (edge_ptr is not None)
        body += struct.pack("<IBII", slot, kinds, text_ptr or 0, edge_ptr or 0)
    value = 0xCBF29CE484222325
    for byte in body:
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return body + value.to_bytes(8, "little")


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
        env = {k: val for k, val in os.environ.items() if not k.startswith(("ICARUS_", "MNEME_"))}
        env.update(
            ICARUS_HOME=os.path.join(cls.work, "home"),
            ICARUS_ANCHOR_DIR=os.path.join(cls.work, "anchors"),
            NO_COLOR="1",
        )

        def node(*args):
            done = subprocess.run(["node", *args], env=env, capture_output=True, text=True, timeout=600)
            if done.returncode:
                raise AssertionError(f"{args[0]}: {done.stdout}{done.stderr}")
            return done.stdout

        node(
            os.path.join(ENGINE, "mneme-cli.js"), "init", "--key-source", "keyfile",
            "--key-file", os.path.join(cls.work, "secret", "vault.key"),
        )
        out = node(os.path.join(HERE, "make_test_store.mjs"), ENGINE, cls.work)
        cls.root = out.strip().splitlines()[-1]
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

    def verify(self, store=None, anchor="anchor.json", root=None, keys=None):
        argv = [store or self.store, "--keys", keys or self.keys]
        if root != "":
            argv += ["--root", root or self.root]
        if anchor:
            argv += ["--anchor", os.path.join(self.work, anchor)]
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = v.main(argv)
        return code, out.getvalue()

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

    def test_the_store_is_not_written(self):
        before = {n: self.read(n) for n in os.listdir(self.store)}
        self.expect(v.OK)
        self.assertEqual(before, {n: self.read(n) for n in os.listdir(self.store)})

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

    def test_an_altered_checkpoint_signature(self):
        self.edit_log("audit.checkpoints", lambda b: b.__setitem__(0, flip(b[0], len(b[0]) - 9)))
        self.expect(v.TAMPERED, "not validly signed")

    # ---- the stored content

    def stage_compaction(self):
        """Leave the store as a compaction does at its commit point; return the moves."""
        amr, txt, edg = self.read("shard.amr"), self.read("shard.txt"), self.read("shard.edg")
        new_txt, new_edg, moves = b"", b"", {}
        for i in range(struct.unpack_from("<I", amr, 12)[0]):
            at = 4096 + 202 * i
            flags = struct.unpack_from("<H", amr, at + 4)[0]
            if flags & 0x01:
                continue
            text_ptr, packed = struct.unpack_from("<II", amr, at + 22)
            moved = [None, None]
            if packed:
                moved[0] = len(new_txt)
                new_txt += txt[text_ptr : text_ptr + packed]
            if flags & 0x10:
                start, count = struct.unpack_from("<II", amr, at + 170)
                moved[1] = len(new_edg)
                new_edg += edg[start : start + 8 * count]
            moves[i] = tuple(moved)
        self.assertLess(len(new_txt), len(txt), "the test store has nothing to reclaim")
        self.assertTrue(any(e is not None for _, e in moves.values()), "no overflowing edges")
        self.write("shard.txt.next", new_txt)
        self.write("shard.edg.next", new_edg)
        self.write("shard.compaction", journal(len(new_txt), len(new_edg), moves))
        return moves

    def move_slots(self, moves, slots):
        amr = bytearray(self.read("shard.amr"))
        for slot in slots:
            text_ptr, edge_ptr = moves[slot]
            if text_ptr is not None:
                struct.pack_into("<I", amr, 4096 + 202 * slot + 22, text_ptr)
            if edge_ptr is not None:
                struct.pack_into("<I", amr, 4096 + 202 * slot + 170, edge_ptr)
        self.write("shard.amr", bytes(amr))

    def test_a_compaction_stopped_at_any_step_still_verifies(self):
        moves = self.stage_compaction()
        slots = sorted(moves)
        for label, step in [
            ("committed", lambda: None),
            ("half the slots moved", lambda: self.move_slots(moves, slots[: len(slots) // 2])),
            ("all slots moved", lambda: self.move_slots(moves, slots)),
            ("text renamed", lambda: os.replace(self.path("shard.txt.next"), self.path("shard.txt"))),
            ("edges renamed", lambda: os.replace(self.path("shard.edg.next"), self.path("shard.edg"))),
        ]:
            step()
            with self.subTest(label):
                code, out = self.verify()
                self.assertEqual(code, 0, out)

    def test_a_leftover_of_an_old_compaction_is_reported(self):
        self.write("shard.txt.compact", b"half written")
        self.expect(v.TAMPERED, "shard.txt.compact")

    def test_a_damaged_compaction_journal_is_refused(self):
        self.stage_compaction()
        data = self.read("shard.compaction")
        self.write("shard.compaction", flip(data, len(data) // 2))
        code, out = self.verify()
        self.assertEqual(code, 2, out)

    def test_altered_text(self):
        data = self.read("shard.txt")
        self.write("shard.txt", flip(data, data.rindex(b"Tuesday"), 0x20))
        self.expect(v.TAMPERED, "the text is not what was signed")

    def test_altered_vector(self):
        self.write("shard.vec", flip(self.read("shard.vec"), 1))
        self.expect(v.TAMPERED, "the vector is not what was signed")

    def flags(self, slot):
        return 4096 + 202 * slot + 4

    def test_a_deletion_nobody_signed(self):
        self.write("shard.amr", flip(self.read("shard.amr"), self.flags(1)))
        self.expect(v.TAMPERED, "slot 1: deleted without a signed tombstone")

    def test_a_deleted_record_put_back(self):
        amr = self.read("shard.amr")
        dead = [s for s in range(8) if amr[self.flags(s)] & 1]
        self.assertTrue(dead, "the test store holds a tombstone")
        self.write("shard.amr", flip(amr, self.flags(dead[0])))
        self.expect(v.TAMPERED, "a deleted record reappeared")

    def test_altered_edges(self):
        # Slot 1 keeps one edge inline: target, type, weight.
        at = 4096 + 202 * 1 + 170 + 5
        self.write("shard.amr", flip(self.read("shard.amr"), at))
        self.expect(v.TAMPERED, "slot 1: the edges is not what was signed")

    def test_slots_cut_from_the_header(self):
        amr = bytearray(self.read("shard.amr"))
        amr[12:16] = amr[36:40] = (2).to_bytes(4, "little")
        self.write("shard.amr", bytes(amr))
        self.expect(v.TAMPERED, "removed from the store")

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
        names = ["shard.amr", "shard.vec", "shard.txt", "shard.ledger", "shard.wal", "audit.log",
                 "audit.checkpoints"]
        for name in names:
            whole = self.read(name)
            # The slot and vector files are allocated ahead: cut them inside the used part.
            half = {"shard.amr": 4096 + 202 * 2, "shard.vec": 32 * 2}.get(name, len(whole) // 2)
            for label, data in (
                ("empty", b""),
                ("noise", os.urandom(len(whole))),
                ("cut", whole[:half]),
            ):
                with self.subTest(file=name, damage=label):
                    self.write(name, data)
                    code, out = self.verify()
                    # A checkpoint file cut at the end is an interrupted append, not an attack.
                    if name == "audit.checkpoints" and label != "noise":
                        self.assertIn(code, (v.OK, v.TAMPERED), out)
                    else:
                        self.assertEqual(code, v.TAMPERED, out)
                    self.assertNotIn("Traceback", out)
            self.write(name, whole)


if __name__ == "__main__":
    unittest.main()
