"""Every test writes, and every write is signed, so each gets its own throwaway vault."""
import pytest
from mneme_python import init_vault


@pytest.fixture(autouse=True)
def vault(tmp_path, monkeypatch):
    home = tmp_path / "icarus-home"
    monkeypatch.setenv("ICARUS_HOME", str(home))
    monkeypatch.setenv("ICARUS_ANCHOR_DIR", str(tmp_path / "anchors"))
    monkeypatch.delenv("MNEME_HOME", raising=False)
    monkeypatch.delenv("ICARUS_PASSPHRASE", raising=False)
    monkeypatch.delenv("ICARUS_KEY_FILE", raising=False)
    monkeypatch.delenv("ICARUS_ROOT_FINGERPRINT", raising=False)
    key_file = tmp_path / "secret" / "icarus.key"
    init_vault(str(tmp_path / "unused-data"), key_file=str(key_file))
    return {"home": home, "keys": home / "keys", "key_file": key_file}
