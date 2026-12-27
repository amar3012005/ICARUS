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

Every record the engine writes is signed with **ML-DSA-65 (NIST FIPS 204)**, a post-quantum
lattice signature (ML-DSA-87 can be chosen per tenant). There is no setting that turns this off.
The property is *tamper-evidence and authorship*: an attacker who can write to the database
cannot forge a record that verifies, because the signing key is never in the database.

A signature covers the whole record: text, vector, relationships, times, the slot it sits in,
whether it was superseded or deleted, the tenant and the store it belongs to. It cannot be moved
to another tenant or another record. A deletion leaves a signed tombstone. The signed entry is
written and flushed to `shard.ledger` through the write log `shard.wal` before the record changes,
so a crash does not leave an unsigned record behind. `icarus verify --org <name>` checks the whole
store and exits with code 2 when anything does not match.

Records written by 0.1.x keep their old, narrower signatures (text and slot number only) until the
store is migrated.

- Secret signing keys are stored only encrypted, in a key vault made by `icarus init`: data
  keys and signing seeds are sealed with AES-256-GCM-SIV under a key that comes from the OS key
  store, a separate key file, or a passphrase (Argon2id, 64 MiB). Public keys are listed in a
  bundle signed by an SLH-DSA-SHA2-256s root key.
- Upgrading from 0.1.x destroys the old unencrypted secret key files after the vault is written.
  Old signatures still verify against the old public keys.

### Known limitations of the signing layer

- **A removed store file or an older copy of the whole folder is not detected yet.** Someone who
  can write to the data folder can put back an earlier, correctly signed state of it, or remove
  records together with their ledger entries. A signed manifest and an anchor outside the folder
  are planned for this.
- **Signed is not true.** A signature proves who wrote a record and that it did not change, not
  that what it says is correct.
- **The search indexes are derived and not signed** (`shard.mnsw`, compressed codes). Changing
  them can change which records a search returns, not what a returned record says.
- **A swapped vault is only detected with the fingerprint pin.** Someone who can write to
  `~/.icarus/keys` can replace the whole vault with their own. Set `ICARUS_ROOT_FINGERPRINT` to
  the fingerprint `icarus init` printed, and keep it elsewhere.
- **A process running as you can use your keys.** With an unattended key source (keychain, key
  file, `ICARUS_PASSPHRASE`), code running as your user can sign. The vault protects keys at
  rest, not against a compromised account.
- **The background daemon keeps the unlocked keys in memory.** With a passphrase vault it signs
  only for a caller that presents the passphrase with the write, and it does not keep the
  passphrase in its environment. The passphrase goes over the loopback interface only, after the
  daemon has proved it holds the daemon token. With a keychain or key file source, any process
  that can read the daemon token can ask the daemon to write.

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
