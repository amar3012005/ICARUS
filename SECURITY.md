# Security Policy

## Reporting a vulnerability

Please report security issues **privately** — do not open a public issue.

Use GitHub's [private vulnerability reporting](https://github.com/singulancelabs/ICARUS/security/advisories/new)
on this repository. Include a description, affected version/commit, and a reproduction if
you have one. You'll get an acknowledgement, and we'll tell you our assessment and a fix
timeline once we've reproduced it.

**Never include a real store or its contents in a report.** A store holds a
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
to another tenant or another record. A deletion leaves a signed tombstone. Each write is signed, and
its signed content is made durable in the write log `shard.wal` (an fsync, the commit point) before any record
changes. The signed entries reach `shard.ledger` after the change and are synced at the next checkpoint; if a crash
comes first, opening the store replays the write log, so no record is left without its signature. `icarus verify --org <name>` checks the whole
store and exits with code 2 when anything does not match.

### Encryption at rest

A tenant's memory text, vectors, links, record headers, codebook and search graph are stored only
sealed, in the `sealed/` folder of the store, with AES-256-GCM-SIV under keys derived from that
tenant's data key with HKDF-SHA-384. The write log and backups are sealed too. There is no setting
that turns this off, and no memory text or vector is written to a temporary file. These are
256-bit symmetric primitives, which no known quantum attack breaks. Each sealed blob has its own
key, from a random salt, and is bound to its store, tenant and place, so it cannot be moved or
swapped. The sealed index lists a SHA-384 hash of every chunk.

- **Reading needs the key as well as writing.** With a passphrase vault, an agent or MCP server
  needs `ICARUS_PASSPHRASE` to read. The daemon serves a read only to a caller that presents it.
- **If the passphrase or key file is lost, the memories are lost.** There is no second key yet.
- **Not hidden:** file names and sizes (so roughly how many records and how much text), when
  files changed, and what the signature ledger and audit log hold: tenant name, record ids, slot
  numbers, times, and hashes. The content hashes are keyed (HMAC-SHA-384), so they confirm no
  guess about a memory.
- **In memory the content is decrypted.** It is kept in anonymous memory that is wiped when given
  back; the process asks the system to keep it out of swap (`mlock`) and out of core dumps, and
  turns core dumps off. This is best effort: a system may refuse, hibernation writes memory to
  disk, and another process running as you, or as an administrator, can read it.
- **Text you give to other tools is theirs.** Harness files, skill files and exported output that
  you ask ICARUS to write are ordinary readable files.
- **A migration cannot reach copies made earlier**: git history, snapshots, backups of your own,
  or blocks a disk has not yet overwritten.

### Stores written by 0.1.x

0.1.x signed a record's text and slot number only, kept in `signatures.jsonl`, and encrypted
nothing. Such a store is not opened for use until a person runs `icarus migrate store --org <name>`
(`--dry-run` shows the plan and writes nothing). The migration first writes an encrypted backup of
the store as it was into its `backup/` folder, then signs and encrypts, and removes the readable
signature files. The 0.1.x `audit.jsonl` (the event hash chain kept beside the data; it holds
no memory content) is not removed by the migration and stays readable: delete it yourself
once the migrated store has been checked with `icarus verify`. The signing rules are these:

- **Only a record whose old signature verifies is signed** with the new, full signature.
- A record with no old signature, a bad one, or one over an earlier text of that slot is **listed,
  left unsigned and held back**: recall and every read refuse it. Nothing is deleted.
- A person can take such records over with `--adopt <slots|superseded|all>`. They are signed with a
  permanent, signed "adopted" mark that `icarus verify` reports: they are unchanged since the
  adoption, and their origin is not proven.
- What the old signature never covered (vector, layer, times, links) is signed as it is found. A
  change to those made before the migration cannot be detected.
- 0.1.x signed no deletion. A deleted record is signed as a deletion as it is found, with no proof
  from the old key: who deleted it, and whether it was meant, cannot be known.
- The old public key is the one in `~/.icarus/keys`; for a store from another machine pass its
  `ml-dsa-pk` with `--old-key <file>`. Old signatures count only during the migration.
- An interrupted migration is finished by running the same command again. The old signatures are
  kept sealed (`signatures.sealed`).
- `icarus migrate restore <backup file> --into <empty folder>` writes the plain store back from the
  backup, readable again; remove it when you are done. Delete `backup/` once you are sure you no
  longer need the old store.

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
  anchor, verification says "rollback not checked". An anchor that is there but altered counts as
  damaged: verification fails and writes are refused until a person runs `icarus anchor accept`.
- **Reading does not check every signature.** What `recall` returns was authenticated when its
  chunk was decrypted, but the signature ledger, the audit log and the write log are not read
  again. `recall` warns when it can tell the store is damaged or rolled back, and a damaged store
  with nothing to show is an error. `icarus verify` checks everything.
- **A vault entry is checked when it is used.** A change to the key of a tenant you have not opened,
  or to the checkpoint key, shows only when that key is needed. A damaged checkpoint key does not
  stop writes: each write after it is due warns that no checkpoint was signed.
- **Signed is not true.** A signature proves who wrote a record and that it did not change, not
  that what it says is correct.
- **The search data is derived and not signed**: the graph index, the codebook and the compressed
  codes in each slot. Without the data key they cannot be changed unnoticed. A process that holds
  it can change which records a search returns or their order, not what a returned record says.
- **Nothing loads a search graph from disk at open** (F11). A saved `.mnsw` holds the slot vectors,
  not the graph, and it is written only once the graph is complete. Opening a store with the graph
  enabled returns at once; the graph is built again from the records in a background thread. A damaged
  or crafted file therefore never reaches usearch's loader, and no usearch graph is read from a store
  file. Until the graph is complete, recall is an exact scan of the live records and gives the same
  answers. A write made during the build is queued behind it. Closing a store stops a build that has
  not finished. The build time is measured in BENCHMARKS.md (F11).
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

### Erasure of a tenant (`icarus erase`)

Erasure is crypto-shredding. `icarus erase --org <name>` asks for the name again (typed, or
`--confirm <name>`) and then, in three steps that can each be repeated:

1. The key vault commits one write: the tenant's data key and its signing secrets are destroyed,
   every signing key of the tenant is marked inactive, and an erasure record is stored in the vault.
   The record is signed by the tenant's last signing key. Public keys stay, so the record and every
   old record still verify.
2. The record is appended to `keys/erasures.jsonl`, beside the vault. That file is in no store
   folder, so it survives the erasure. `icarus audit erasures` checks each line against the
   tenant's public key.
3. The store's folder is removed and its rollback anchor forgotten.

The record holds the tenant name, the store's id, the number of its last write and the head of its
audit chain. It holds no memory text, vector, edge or memory name. A tenant that was erased cannot
be made again: the vault refuses it (`ICARUS_VAULT_ERASED`), so a new store under the same name
cannot be started with the old key. A crash between the steps is finished by running
`icarus erase` again; nothing is signed twice. Erasure is refused while another process holds the
store open (a daemon or a server keeps the key in memory): the CLI stops the daemon first, and a
handle opened earlier in the same process needs a new command.

`/delete` and the `delete_org` operation are erasures now. They refuse when there is no key vault,
because then no signed record can be made.

**Export** (`icarus export --org <name> --out <file>`) verifies the whole store first and writes
nothing if it does not verify. The default file is the sealed backup format: its contents are
encrypted under the tenant's key, and `icarus export restore` puts it back as an encrypted store.
`--plaintext` writes each live memory's text, times and links as JSON lines, and only when that flag
is given. Both files are new and mode 0600, and an export is never written over an existing file.

**What erasure cannot shred:**

- **Copies of `vault.json` made before the erasure still wrap the key.** Anyone who has such a copy
  and the passphrase, key file or key store entry that was in use then can open the backups, exports
  and copies of the store that were made under that key. Erasure cannot reach copies that already
  exist. Keep no old copies of `vault.json`, and keep the passphrase or key file apart from them.
  Changing the passphrase does not help: an old copy opens with the old one. A test pins this
  behaviour (`a_copy_of_the_vault_made_before_erasure_still_opens_the_old_key`).
- **Sealed copies under the old key.** `icarus backup`, `icarus migrate` backups and any copy of a
  store folder are sealed under the tenant's key. They open only with a vault copy that still holds
  that key (the point above).
- **The erasure record itself** names the tenant, the store's id, the last write number and the
  audit head. That is what an auditor needs; it is not memory content.
- **Overwriting is not done.** The store files are removed, not overwritten. Flash storage,
  filesystem journals, snapshots and sync services can keep the bytes. They are sealed under a key
  that no longer exists.
- **A copy of the text outside ICARUS** is not reached: an embedding or LLM provider that received
  the text, a plaintext export made earlier, or an agent that quoted the memory elsewhere keeps it.
- **A folder removed by hand** is not an erasure: no key is destroyed and no record is made.
- **Processes that already hold the key.** A process that unlocked the vault before the erasure
  keeps the key in memory until it exits.

### Interrupted writes and compaction

Changed data is written as new chunk files, and one rename of the sealed index makes them current.
A crash at any moment leaves the store as it was before or after that write of the index, and the
write log brings it up to the last committed write.
An entry of the ledger or the audit log that does not read while the write log still holds its
write, which can be some way back from the end, is written again from the write log. The content is
the same, and no message is shown. The audit checkpoint file is never appended to: it is written whole and renamed into place, so
any byte in it that does not read is reported as tampering.

Builds before 0.4.0 moved the record offsets first. If one was stopped, it left `shard.txt.compact`
or `shard.edg.compact`, and this version refuses to open the store and changes nothing. Do not run
the old `compact` again: it overwrites that file, which may hold the only good copy. Copy the whole
folder, then restore it from a backup. Without one, text written to the new offsets is in
`shard.txt.compact` and the rest is still in `shard.txt`, so some records can be recovered by hand.

### Checking a store without ICARUS

`verifier/icarus_verify.py` checks a tenant folder with Python's standard library only. It has its
own code for FIPS 204, FIPS 205, AES-256-GCM-SIV and Argon2id, and shares nothing with the Rust
engine. It needs the files, the vault and the root fingerprint you noted. To check the content of
a store it also needs the vault's key file or passphrase; without them it checks the signatures
and the audit log, says that the content was not checked, and does not exit with 0. It cannot read
a key held by the operating system's key store.

```bash
python3 -I verifier/icarus_verify.py ~/.icarus/data/acme --keys ~/.icarus/keys \
    --root <fingerprint> --anchor acme-anchor.json
```

Exit status: 0 verified and not older than the anchor, 1 cannot be read or content not checked,
2 altered or damaged, 3 rolled back, 4 wrong or missing fingerprint, 5 verified but rollback not
checked. Run it on a stopped store or a copy. It decrypts about 1 MB a second, and takes about a
minute to derive a key from a passphrase. It passes NIST's ACVP signature-verification vectors for
the sets it uses, and the published vectors of RFC 8452 (in `verifier/testdata/`) and of RFC 9106 (in
`verifier/test_icarus_verify.py`). That is a correctness test, not an audit or a validation.

### The server

`icarus server start --cert <file> --key <file>` lets someone who is not on the machine check a
store. It runs from your own files with your own vault. `icarus server setup --org <name>` does the
steps around it in one command: it makes a self-signed certificate when none is given, makes one verify
token for that tenant and starts the server (`--no-start` stops before listening). A certificate made
that way is kept in the server folder with its key in plain text, mode 0600: it identifies the server
and protects nothing in the memory store, but whoever can read that key can impersonate the server to
clients that trust that certificate. Protect the server folder like the keys. It speaks TLS 1.3 with the hybrid key
exchange X25519MLKEM768 and nothing else, using the OpenSSL that comes with Node (3.5 or newer),
and it does not start where that is missing. There is no unencrypted mode. **Its certificate is an
ordinary one (not post-quantum):** the key exchange protects recorded traffic against a future
quantum computer, the certificate only says who answers today.

| Path | Who | Answers |
|:--|:--|:--|
| `GET /health` | anyone | that it runs |
| `GET /api/security/pqc` | anyone | the algorithms in use; no tenant, no secret |
| `POST /verify-memory` `{"slot_id": 0}` | `verify` token | whether that record's signature holds |
| `GET /audit-verify` | `verify` token | the whole check of the tenant: records, audit log, rollback |
| `GET`, `PUT /api/security/anchor` | `witness` token | the newest rollback anchor shown to it |

`/verify-memory` and `/audit-verify` also answer under `/api/security/`. No answer holds memory content.

- **Tokens** come from `icarus server token create --org <name>`, are shown once, open one tenant
  in one role and expire (90 days unless set, at most 365). Only a SHA-384 of the secret is kept,
  and each entry is signed with the vault's root key, so editing the file gives nobody access.
  `icarus server token revoke <id>` takes effect at the next request. **Putting back an older copy
  of the token file brings a revoked token back:** protect the server's folder like the keys.
- **Limits:** 10 refused tokens a minute per address, 240 requests per address and 60 per token.
  Once an address has had ten tokens refused, its further refused tokens get `429` for the rest of the
  minute; its `/health` check and its valid tokens are still answered (F11). They are held in memory and
  start again with the server. Behind a proxy every caller shares one address.
- **The server is not the only lock on the door.** It listens on this machine only unless you pass
  `--host`. Before you open it to the internet, put a firewall in front of it.
- **A check stops the local daemon** (it starts again at the next use), as `icarus verify` does,
  so that the answer comes from what is on disk. A check made while another process writes answers
  `store_in_use`.
- **The witness** catches a store put back to an earlier state even when the local anchor went
  back with it: `icarus anchor push --server https://… --org acme` after writing, `icarus anchor
  witness` to check, with the token in `ICARUS_SERVER_TOKEN` or `--token-file`. It only protects
  if it runs on another machine. It takes what a `witness` token sends, so keep that token where
  the data is written and nowhere else. After a restore made on purpose, run `icarus server anchor
  reset --org acme` on the server.

### NOT provided

- **Protection of a bare `.amr` file.** The format itself is not encrypted; ICARUS encrypts the
  stores it opens. A shard written by other tools is readable by whoever reads the file.
- **Access control.** The format has no notion of users or roles. Tenant isolation is
  *one shard per tenant* — enforced by whatever opens the file, not by the file.
- **Multi-writer safety across processes.** A shard takes a per-open lock. Two processes
  opening the same shard is a bug in the caller, not something the format arbitrates.

## Supported versions

Pre-1.0. Fixes land on `main`; there are no backported release branches yet. Pin a commit
or a published `singulance-amr` version, and read `CHANGELOG.md` before upgrading.

## Handling shard data

- A store is tenant data. It is encrypted, but keep the key apart from any copy of it.
- Deleted records are **tombstoned, not erased**, until `compact()` reclaims the bytes. To erase
  a whole tenant use `icarus erase` (see "Erasure of a tenant"): it destroys the tenant's key and
  logs a signed record. It cannot reach copies of `vault.json` made before it, so expire those too.
