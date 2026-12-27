# Security Policy

## Reporting a vulnerability

Please report security issues **privately** — do not open a public issue.

Use GitHub's [private vulnerability reporting](https://github.com/amar3012005/ICARUS/security/advisories/new)
on this repository. Include a description, affected version/commit, and a reproduction if
you have one. You'll get an acknowledgement, and we'll tell you our assessment and a fix
timeline once we've reproduced it.

**Never include a real `.amr` shard or its contents in a report.** A shard holds a
tenant's memories. Send the 202-byte header, slot ids, and the error instead.

## What mneme does and does not protect

Being precise here matters more than sounding strong.

### Integrity + authenticity (what the signing layer gives you)

Records can be signed with **ML-DSA-65 (NIST FIPS 204)**, a post-quantum lattice
signature. The property is *tamper-evidence and authorship*: an attacker who can write to
the database cannot forge a record that verifies, because the signing key is never in the
database.

- Secret signing keys are stored only encrypted, in a key vault made by `icarus init`: data
  keys and signing seeds are sealed with AES-256-GCM-SIV under a key that comes from the OS key
  store, a separate key file, or a passphrase (Argon2id, 64 MiB). Public keys are listed in a
  bundle signed by an SLH-DSA-SHA2-256s root key.
- Upgrading from 0.1.x destroys the old unencrypted secret key files after the vault is written.
  Old signatures still verify against the old public keys.

### Known limitations of the signing layer

- **A swapped vault is only detected with the fingerprint pin.** Someone who can write to
  `~/.icarus/keys` can replace the whole vault with their own. Set `ICARUS_ROOT_FINGERPRINT` to
  the fingerprint `icarus init` printed, and keep it elsewhere.
- **A process running as you can use your keys.** With an unattended key source (keychain, key
  file, `ICARUS_PASSPHRASE`), code running as your user can sign. The vault protects keys at
  rest, not against a compromised account.
- **A write and its signature are two steps.** A write is refused up front when the keys cannot
  be opened. A crash or disk error between storing a record and writing its signature can still
  leave that record unsigned, so verify explicitly if you depend on it.
- **Signing can be switched off** with `signing.disabled` in `config.json`.

### NOT provided

- **Encryption at rest.** `.amr` is not encrypted. A reader with filesystem access reads
  the records. Use full-disk/volume encryption and filesystem permissions. Shard files are
  created `0600` in a `0700` directory by the reference maintenance tooling; if you copy
  or back up shards yourself, preserve that.
- **Access control.** The format has no notion of users or roles. Tenant isolation is
  *one shard per tenant* — enforced by whatever opens the file, not by the file.
- **Multi-writer safety across processes.** A shard takes a per-open lock. Two processes
  opening the same shard is a bug in the caller, not something the format arbitrates.

## Supported versions

Pre-1.0. Fixes land on `main`; there are no backported release branches yet. Pin a commit
or a published `singulance-amr` version, and read `CHANGELOG.md` before upgrading.

## Handling shard data

- A `.amr` file is tenant data. Treat backups with the same controls as a database dump.
- Deleted records are **tombstoned, not erased**, until `compact()` reclaims the bytes. If
  you must guarantee erasure (e.g. a GDPR request), run compaction afterwards and make
  sure any snapshot taken before it is expired too.
