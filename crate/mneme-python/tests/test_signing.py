"""Writes are signed before they are committed, and any change to stored content is reported."""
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


def test_changed_text_on_disk_is_reported(tmp_path):
    data = tmp_path / "data"
    store = MnemeStore(str(data), "tamper-org", DIM)
    slot = store.insert("pay the supplier 100 euros", VEC, 0)
    store.flush()
    del store

    holders = files_containing(data, b"100 euros")
    assert holders, "the text is stored somewhere in the data folder"
    for path in holders:
        path.write_bytes(path.read_bytes().replace(b"100 euros", b"900 euros"))

    reopened = MnemeStore(str(data), "tamper-org", DIM)
    assert reopened.verify_slot(slot)["status"] == "failed"
    assert reopened.verify_all()["ok"] is False


def test_without_the_key_nothing_is_written(tmp_path, vault):
    data = tmp_path / "data"
    store = MnemeStore(str(data), "locked-org", DIM)
    store.insert("first", VEC, 0)
    vault["key_file"].unlink()
    del store

    reopened = MnemeStore(str(data), "locked-org", DIM)
    with pytest.raises(ValueError, match="ICARUS_"):
        reopened.insert("second", VEC, 0)
    assert reopened.live_count() == 1
    assert reopened.verify_all()["ok"] is True


def test_without_a_vault_nothing_is_written(tmp_path):
    store = MnemeStore(str(tmp_path / "data"), "no-vault", DIM, key_dir=str(tmp_path / "none"))
    with pytest.raises(ValueError, match="ICARUS_"):
        store.insert("not signed, not stored", VEC, 0)
    assert store.live_count() == 0


def test_an_existing_vault_is_never_overwritten(tmp_path, vault):
    before = sorted((p.name, p.read_bytes()) for p in vault["keys"].iterdir())
    with pytest.raises(ValueError, match="ICARUS_"):
        init_vault(str(tmp_path / "data"), passphrase="another passphrase entirely")
    assert sorted((p.name, p.read_bytes()) for p in vault["keys"].iterdir()) == before
