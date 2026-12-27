use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::*;

/// A folder removed when the test ends.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("icarus-vault-{}", hex(&sig::random(8).unwrap())));
        create_private_dir(&dir).unwrap();
        Self(dir)
    }
    fn keys(&self) -> PathBuf {
        self.0.join("home/keys")
    }
    fn key_file(&self) -> PathBuf {
        self.0.join("apart/vault.key")
    }
    fn apart(&self) -> Vec<PathBuf> {
        vec![self.0.join("home")]
    }
    fn init(&self) -> InitReport {
        init(
            &self.keys(),
            &NewSource::Keyfile(self.key_file()),
            &self.apart(),
        )
        .unwrap()
    }
    fn open(&self) -> Result<Vault> {
        Vault::open(&self.keys(), &Credentials::default(), &self.apart(), None)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn passphrase(text: &str) -> Credentials {
    Credentials {
        passphrase: Some(Zeroizing::new(text.to_string())),
        key_file: None,
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn snapshot(dir: &Path) -> BTreeSet<(PathBuf, Vec<u8>)> {
    files(dir)
        .into_iter()
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

/// Edit the signed public bundle without re-signing it, or the outer file.
fn edit_file(keys: &Path, edit: impl FnOnce(&mut VaultFile)) {
    let path = keys.join("vault.json");
    let mut file: VaultFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut file);
    fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
}

#[test]
fn signs_and_verifies_per_tenant() {
    let t = Temp::new();
    let report = t.init();
    let mut vault = t.open().unwrap();
    assert_eq!(vault.public().fingerprint(), report.fingerprint);
    assert_eq!(report.fingerprint.len(), 96);

    let a = vault.sign_record("alpha", b"one").unwrap();
    let b = vault.sign_record("beta", b"one").unwrap();
    assert_ne!(a.key_id, b.key_id);
    assert_eq!(a.alg, Algorithm::MlDsa65);
    let public = vault.public();
    assert!(public.verify_record("alpha", &a.key_id, b"one", &a.signature));
    assert!(!public.verify_record("alpha", &a.key_id, b"two", &a.signature));
    assert!(!public.verify_record("beta", &a.key_id, b"one", &a.signature));
    assert!(!public.verify_record("beta", &b.key_id, b"one", &a.signature));
    // A record signature is not a checkpoint signature, even over the same bytes.
    let c = vault.sign_checkpoint(b"one").unwrap();
    assert_eq!(c.alg, Algorithm::SlhDsa256s);
    assert!(vault
        .public()
        .verify_checkpoint(&c.key_id, b"one", &c.signature));
    assert!(!vault
        .public()
        .verify_checkpoint(&a.key_id, b"one", &a.signature));

    // Read without any secret.
    let loaded = Loaded::read(&t.keys(), Some(&report.fingerprint)).unwrap();
    assert!(loaded.verify_record("alpha", &a.key_id, b"one", &a.signature));
}

#[test]
fn no_secret_is_stored_in_clear() {
    let t = Temp::new();
    t.init();
    let mut vault = t.open().unwrap();
    vault.sign_record("alpha", b"x").unwrap();
    let data = vault.data_key("alpha").unwrap();

    let mut secrets = vec![data.to_vec()];
    let key = vault.cache.bundle.tenants["alpha"].signing_keys[0].clone();
    secrets.push(
        signing_secret(&vault.kek, &vault.cache, "alpha", &key)
            .unwrap()
            .to_vec(),
    );
    let checkpoint = vault.cache.bundle.checkpoint_keys[0].clone();
    let slh = signing_secret(&vault.kek, &vault.cache, "", &checkpoint).unwrap();
    secrets.push(slh[..64].to_vec()); // the secret half; the rest is the public key
    let root = root_secret(&vault.kek, &vault.cache.bundle, &vault.cache.file.secrets).unwrap();
    secrets.push(root[..64].to_vec());
    secrets.push(vault.kek.to_vec());

    for path in files(&t.0.join("home")) {
        let bytes = fs::read(&path).unwrap();
        for secret in &secrets {
            assert!(!contains(&bytes, secret), "raw secret in {path:?}");
            assert!(
                !contains(&bytes, b64(secret).as_bytes()),
                "base64 secret in {path:?}"
            );
            assert!(
                !contains(&bytes, hex(secret).as_bytes()),
                "hex secret in {path:?}"
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [t.keys().join("vault.json"), t.key_file()] {
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{path:?}");
        }
    }
}

#[test]
fn passphrase_wrong_one_changes_nothing() {
    let t = Temp::new();
    let good = "correct horse battery staple";
    let report = init(
        &t.keys(),
        &NewSource::Passphrase(Zeroizing::new(good.into())),
        &t.apart(),
    )
    .unwrap();
    match report.source {
        Source::Passphrase { m_kib, t: time, .. } => {
            assert!(m_kib >= ARGON_M_KIB && time >= ARGON_T)
        }
        other => panic!("{other:?}"),
    }
    let before = snapshot(&t.0);
    let open = |creds: &Credentials| Vault::open(&t.keys(), creds, &t.apart(), None);
    assert!(matches!(
        open(&passphrase("correct horse battery stapl3")),
        Err(Error::WrongSecret)
    ));
    assert!(matches!(
        open(&Credentials::default()),
        Err(Error::Locked(_))
    ));
    assert_eq!(before, snapshot(&t.0));
    open(&passphrase(good))
        .unwrap()
        .sign_record("a", b"m")
        .unwrap();
}

#[test]
fn weak_passphrases_and_parameters_are_refused() {
    let t = Temp::new();
    let short = NewSource::Passphrase(Zeroizing::new("too short".into()));
    assert!(matches!(
        init(&t.keys(), &short, &t.apart()),
        Err(Error::Invalid(_))
    ));
    assert!(!exists(&t.keys()));

    // Lowered parameters are signed away: the edit breaks the signature.
    init(
        &t.keys(),
        &NewSource::Passphrase(Zeroizing::new("long enough passphrase".into())),
        &t.apart(),
    )
    .unwrap();
    edit_file(&t.keys(), |f| {
        f.bundle = f.bundle.replace("\"m_kib\":65536", "\"m_kib\":8")
    });
    assert!(matches!(
        Loaded::read(&t.keys(), None),
        Err(Error::Tampered(_))
    ));
}

#[test]
fn rotation_and_rewrap_keep_old_signatures_valid() {
    let t = Temp::new();
    let report = t.init();
    let mut vault = t.open().unwrap();
    let old = vault.sign_record("alpha", b"old record").unwrap();
    let data = vault.data_key("alpha").unwrap();

    // New passphrase source.
    let phrase = "a brand new passphrase";
    let source = vault
        .rewrap(
            &NewSource::Passphrase(Zeroizing::new(phrase.into())),
            &t.apart(),
        )
        .unwrap();
    assert_eq!(source.kind(), "passphrase");
    assert!(matches!(t.open(), Err(Error::Locked(_))));
    let mut vault = Vault::open(&t.keys(), &passphrase(phrase), &t.apart(), None).unwrap();
    assert_eq!(vault.data_key("alpha").unwrap().as_slice(), data.as_slice());

    // Change it again.
    let next = "another passphrase again";
    vault
        .rewrap(
            &NewSource::Passphrase(Zeroizing::new(next.into())),
            &t.apart(),
        )
        .unwrap();
    assert!(matches!(
        Vault::open(&t.keys(), &passphrase(phrase), &t.apart(), None),
        Err(Error::WrongSecret)
    ));
    let mut vault = Vault::open(&t.keys(), &passphrase(next), &t.apart(), None).unwrap();

    // Then a signing key, to the larger parameter set.
    let new_id = vault
        .rotate_signing_key("alpha", Some(Algorithm::MlDsa87))
        .unwrap();
    assert_ne!(new_id, old.key_id);
    let new = vault.sign_record("alpha", b"new record").unwrap();
    assert_eq!(
        (new.key_id.as_str(), new.alg),
        (new_id.as_str(), Algorithm::MlDsa87)
    );

    let public = Loaded::read(&t.keys(), Some(&report.fingerprint)).unwrap();
    public.check_transitions().unwrap();
    assert!(public.verify_record("alpha", &old.key_id, b"old record", &old.signature));
    assert!(public.verify_record("alpha", &new.key_id, b"new record", &new.signature));
    // The retired secret is gone.
    let vault = Vault::open(&t.keys(), &passphrase(next), &t.apart(), None).unwrap();
    assert!(!vault.cache.file.secrets.keys.contains_key(&old.key_id));
}

#[test]
fn an_edited_or_replaced_vault_is_refused() {
    let t = Temp::new();
    let report = t.init();
    t.open().unwrap().sign_record("alpha", b"m").unwrap();
    let good = fs::read(t.keys().join("vault.json")).unwrap();
    let restore = || fs::write(t.keys().join("vault.json"), &good).unwrap();

    edit_file(&t.keys(), |f| f.bundle = f.bundle.replace("alpha", "alphb"));
    assert!(matches!(t.open(), Err(Error::Tampered(_))));
    restore();

    // A swapped wrapped secret does not unwrap under the other label.
    edit_file(&t.keys(), |f| {
        let data = f.secrets.data_keys["alpha"].clone();
        f.secrets.root = data;
    });
    assert!(matches!(t.open(), Err(Error::WrongSecret)));
    restore();

    // A whole new vault under a new root is consistent in itself, but not the pinned one.
    let other = Temp::new();
    other.init();
    fs::copy(other.keys().join("vault.json"), t.keys().join("vault.json")).unwrap();
    assert!(matches!(
        Loaded::read(&t.keys(), Some(&report.fingerprint)),
        Err(Error::Tampered(_))
    ));
    assert!(matches!(
        Vault::open(
            &t.keys(),
            &Credentials::default(),
            &t.apart(),
            Some(&report.fingerprint)
        ),
        Err(Error::Tampered(_))
    ));
}

#[test]
fn the_key_file_stays_apart_and_private() {
    let t = Temp::new();
    for inside in [t.keys().join("k"), t.0.join("home/k")] {
        let result = init(&t.keys(), &NewSource::Keyfile(inside), &t.apart());
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    assert!(!exists(&t.keys()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        t.init();
        fs::set_permissions(t.key_file(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(t.open(), Err(Error::Invalid(_))));
    }
}

#[test]
fn a_second_init_does_not_replace_the_vault() {
    let t = Temp::new();
    t.init();
    let before = snapshot(&t.0);
    let again = init(&t.keys(), &NewSource::Keyfile(t.key_file()), &t.apart());
    assert!(matches!(again, Err(Error::AlreadyInitialised)));
    assert_eq!(before, snapshot(&t.0));
}

#[test]
fn old_keys_are_kept_for_verifying_and_their_secrets_destroyed() {
    let t = Temp::new();
    create_private_dir(&t.keys()).unwrap();
    let record = sig::generate(Algorithm::MlDsa65).unwrap();
    let audit = sig::generate(Algorithm::SlhDsa128s).unwrap();
    for (name, bytes) in [
        ("ml-dsa-sk", &record.secret[..]),
        ("ml-dsa-pk", &record.public[..]),
        ("slh-dsa-sk", &audit.secret[..]),
        ("slh-dsa-pk", &audit.public[..]),
    ] {
        fs::write(t.keys().join(name), bytes).unwrap();
    }
    let old = sig::sign(Algorithm::MlDsa65, &record.secret, b"old", &[]).unwrap();
    let old_cp = sig::sign(Algorithm::SlhDsa128s, &audit.secret, b"cp", &[]).unwrap();
    assert!(verify_legacy_files(&t.keys(), false, b"old", &old));
    assert!(verify_legacy_files(&t.keys(), true, b"cp", &old_cp));

    let report = t.init();
    assert_eq!(report.removed_legacy_secrets, ["ml-dsa-sk", "slh-dsa-sk"]);
    assert!(!t.keys().join("ml-dsa-sk").exists());
    assert!(!t.keys().join("slh-dsa-sk").exists());
    let public = Loaded::read(&t.keys(), None).unwrap();
    assert!(public.verify_legacy_record(b"old", &old));
    assert!(!public.verify_legacy_record(b"new", &old));
    assert!(public.verify_legacy_checkpoint(b"cp", &old_cp));

    // Left over from an init that stopped half way: removed on the next open. A file that is
    // not the recorded key is left alone.
    fs::write(t.keys().join("ml-dsa-sk"), &record.secret[..]).unwrap();
    let stranger = sig::generate(Algorithm::SlhDsa128s).unwrap();
    fs::write(t.keys().join("slh-dsa-sk"), &stranger.secret[..]).unwrap();
    t.open().unwrap();
    assert!(!t.keys().join("ml-dsa-sk").exists());
    assert!(t.keys().join("slh-dsa-sk").exists());
}

#[test]
fn two_holders_see_each_others_changes() {
    let t = Temp::new();
    t.init();
    let mut first = t.open().unwrap();
    let mut second = t.open().unwrap();
    let a = first.sign_record("alpha", b"m").unwrap();
    let b = second.sign_record("beta", b"m").unwrap();
    first.ensure_tenant("beta").unwrap();
    assert_eq!(first.sign_record("beta", b"m").unwrap().key_id, b.key_id);
    assert_eq!(second.sign_record("alpha", b"m").unwrap().key_id, a.key_id);
    let id = first.rotate_signing_key("alpha", None).unwrap();
    assert_eq!(second.sign_record("alpha", b"m").unwrap().key_id, id);
}

#[test]
fn concurrent_first_writes_make_one_key_per_tenant() {
    let t = Temp::new();
    t.init();
    let ids: BTreeSet<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let mut vault = t.open().unwrap();
                scope.spawn(move || vault.sign_record("alpha", b"m").unwrap().key_id)
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(ids.len(), 1);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[test]
fn the_os_key_store_is_refused_where_it_does_not_exist() {
    let t = Temp::new();
    let result = init(&t.keys(), &NewSource::Keychain, &t.apart());
    assert!(matches!(result, Err(Error::Unsupported(_))));
    assert!(!exists(&t.keys()));
}
