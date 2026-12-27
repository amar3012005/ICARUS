"""Stores are encrypted, writes are signed before they are committed, and any change is caught."""
import pytest
from mneme_python import MnemeStore, init_vault

DIM = 4
VEC = [0.25, 0.5, 0.75, 1.0]


def files_containing(data_root, needle):
    return [p for p in data_root.rglob("*") if p.is_file() and needle in p.read_bytes()]


def test_every_write_is_signed(tmp_path):
    store = MnemeStore(str(tmp_path / "data"), "signed-org", DIM)
    slot = store.insert("the meeting is on Tuesday", VEC, 0)
    result = store.verify_slot(slot)
    assert result["status"] == "verified"
    assert result["alg"] == "ML-DSA-65"
    assert result["deleted"] is False
    report = store.verify_all()
    assert report["ok"] is True
    assert report["verified"] == 1
    assert report["unsigned"] == []


def test_a_delete_leaves_a_signed_tombstone(tmp_path):
    store = MnemeStore(str(tmp_path / "data"), "tombstone-org", DIM)
    slot = store.insert("to be removed", VEC, 0)
    store.delete(slot)
    result = store.verify_slot(slot)
    assert result["status"] == "verified"
    assert result["deleted"] is True


def contents(data_root):
    return {p: p.read_bytes() for p in data_root.rglob("*") if p.is_file()}


def test_nothing_stored_can_be_read_and_a_changed_byte_is_caught(tmp_path):
    data = tmp_path / "data"
    store = MnemeStore(str(data), "tamper-org", DIM)
    slot = store.insert("pay the supplier 100 euros", VEC, 0)
    store.flush()
    del store

    assert not files_containing(data, b"100 euros")
    sealed = [p for p in data.rglob("*") if p.is_file() and p.parent.name == "sealed"]
    assert len(sealed) >= 2, "the store is kept in encrypted files"
    for path in sealed:
        as_written = path.read_bytes()
        changed = bytearray(as_written)
        changed[len(changed) // 2] ^= 1
        path.write_bytes(bytes(changed))
        before = contents(data)
        try:
            reopened = MnemeStore(str(data), "tamper-org", DIM)
        except ValueError as refused:
            assert "ICARUS_STORE_TAMPERED" in str(refused), path.name
        else:
            assert reopened.verify_all()["ok"] is False, path.name
            del reopened
        assert contents(data) == before, "what was altered is kept, not repaired"
        path.write_bytes(as_written)

    reopened = MnemeStore(str(data), "tamper-org", DIM)
    assert reopened.verify_slot(slot)["status"] == "verified"


def test_without_the_key_nothing_is_read_or_written(tmp_path, vault):
    data = tmp_path / "data"
    store = MnemeStore(str(data), "locked-org", DIM)
    store.insert("first", VEC, 0)
    del store
    key = vault["key_file"].read_bytes()
    vault["key_file"].unlink()
    before = contents(data)

    with pytest.raises(ValueError, match="ICARUS_VAULT_LOCKED"):
        MnemeStore(str(data), "locked-org", DIM)
    assert contents(data) == before

    vault["key_file"].write_bytes(key)
    vault["key_file"].chmod(0o600)
    reopened = MnemeStore(str(data), "locked-org", DIM)
    assert reopened.live_count() == 1
    assert reopened.verify_all()["ok"] is True


def test_without_a_vault_nothing_is_written(tmp_path):
    data = tmp_path / "data"
    with pytest.raises(ValueError, match="ICARUS_VAULT_NOT_INITIALISED"):
        MnemeStore(str(data), "no-vault", DIM, key_dir=str(tmp_path / "none"))
    assert not contents(data)


def test_an_existing_vault_is_never_overwritten(tmp_path, vault):
    before = sorted((p.name, p.read_bytes()) for p in vault["keys"].iterdir())
    with pytest.raises(ValueError, match="ICARUS_"):
        init_vault(str(tmp_path / "data"), passphrase="another passphrase entirely")
    assert sorted((p.name, p.read_bytes()) for p in vault["keys"].iterdir()) == before
