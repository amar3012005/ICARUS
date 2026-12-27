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

### Stores written by 0.1.x

0.1.x signed a record's text and slot number only, kept in `signatures.jsonl`. Such a store can be
read, but not written, until a person runs `icarus migrate store --org <name>` (`--dry-run` shows
the plan and writes nothing):

- **Only a record whose old signature verifies is signed** with the new, full signature.
- A record with no old signature, a bad one, or one over an earlier text of that slot is **listed,
  left unsigned and held back**: recall and every read refuse it. Nothing is deleted.
- A person can take such records over with `--adopt <slots|superseded|all>`. They are signed with a
  permanent, signed "adopted" mark that `icarus verify` reports: they are unchanged since the
  adoption, and their origin is not proven.
- What the old signature never covered (vector, layer, times, links) is signed as it is found. A
  change to those made before the migration cannot be detected.
- The old public key is the one in `~/.icarus/keys`; for a store from another machine pass its
  `ml-dsa-pk` with `--old-key <file>`. Old signatures count only during the migration.
- An interrupted migration (`migration.pending` is in the store folder) is finished by running the
  same command again. `signatures.jsonl` and `audit.jsonl` are left as they were.

- Secret signing keys are stored only encrypted, in a key vault made by `icarus init`: data
  keys and signing seeds are sealed with AES-256-GCM-SIV under a key that comes from the OS key
  store, a separate key file, or a passphrase (Argon2id, 64 MiB). Public keys are listed in a
  bundle signed by an SLH-DSA-SHA2-256s root key.
- Upgrading from 0.1.x destroys the old unencrypted secret key files after the vault is written.
  Old signatures still verify against the old public keys.

### Known limitations of the signing layer

- **An older copy of the whole folder is only detected with an anchor.** Every record in an
  earlier copy is correctly signed. ICARUS keeps an anchor (the last write number and the head of
  the audit log) in the OS key store on macOS and Windows, and otherwise in a state folder outside
  the data folder (`ICARUS_ANCHOR_DIR`). Someone who can replace both the data folder and the
  anchor can roll back unnoticed. `icarus anchor export` writes a copy to keep elsewhere. With no
  anchor, verification says "rollback not checked".
- **Signed is not true.** A signature proves who wrote a record and that it did not change, not
  that what it says is correct.
- **The search data is derived and not signed**: the graph index (`shard.mnsw`), the codebook
  (`.mpq`) and the compressed codes in each slot. `icarus verify` does not check them. Changing
  them can change which records a search returns or their order, not what a returned record says.
- **A running process keeps the files it opened.** Before restoring a backup under a running
  daemon, stop it (`icarus daemon stop`).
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

### The audit log

Every committed write is also one signed entry in `audit.log`, chained to the entry before it: what
changed (record ids, generations and hashes), when, and which program wrote it. It holds no memory
text and no free-text reason. The head of the chain is signed with a second algorithm,
SLH-DSA-SHA2-256s, every 1024 writes and on demand (`icarus audit checkpoint`). A removed, moved or
altered entry, a removed record and a log cut short are reported by `icarus verify` and
`icarus audit verify`. Writes after the last checkpoint rest on ML-DSA alone, and a clean cut of
both the store and the log back to an earlier write is what the anchor is for.

### Interrupted compaction

`compact` writes the new text and edge files beside the old ones and commits them with a journal,
`shard.compaction`, before any record is pointed at them. A crash at any moment leaves every memory
readable: the next open finishes a committed compaction and discards an uncommitted one. The
standalone verifier applies the journal in memory and changes nothing.

Builds before 0.2.0 moved the record offsets first. If one was stopped, it left `shard.txt.compact`
or `shard.edg.compact`, and this version refuses to open the store and changes nothing. Do not run
the old `compact` again: it overwrites that file, which may hold the only good copy. Copy the whole
folder, then restore it from a backup. Without one, text written to the new offsets is in
`shard.txt.compact` and the rest is still in `shard.txt`, so some records can be recovered by hand.

### Checking a store without ICARUS

`verifier/icarus_verify.py` checks a tenant folder with Python's standard library only. It has its
own FIPS 204 and FIPS 205 verification code and shares nothing with the Rust engine. It needs the
files, the public half of the vault and the root fingerprint you noted; no passphrase and no secret.

```bash
python3 -I verifier/icarus_verify.py ~/.icarus/data/acme --keys ~/.icarus/keys \
    --root <fingerprint> --anchor acme-anchor.json
```

Exit status: 0 verified and not older than the anchor, 1 cannot be read, 2 altered or damaged,
3 rolled back, 4 wrong or missing fingerprint, 5 verified but rollback not checked. Run it on a
stopped store or a copy. It passes NIST's ACVP signature-verification vectors for the sets it uses
(a subset is in `verifier/testdata/`). That is a correctness test, not an audit or a validation.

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
