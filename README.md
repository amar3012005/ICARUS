## The performance profile

Real `bge-m3` embeddings compared with Qdrant 1.18.2. Every number has a reproduction path—see
[`BENCHMARKS.md`](./BENCHMARKS.md) for machine details, methodology, and limitations.

| Benchmark @ 1M vectors | ICARUS | Qdrant |
|:--|--:|--:|
| Recall latency, top 10 | **1.33 ms** | 2.06 ms via REST |
| Recall quality, recall@5 vs exact | **1.00** | 1.00 |
| Bi-temporal + two graph hops | **1.93 ms** | Multiple calls |
| Storage per memory | **~600 B** | ~4,500 B |
| Vector compression | **32× PQ** | 4× int8 |
| Operational footprint | **one file** | Cluster |

## Post-quantum security

Every memory ICARUS writes is signed by default, on both managed and self-host deployments — not a toggle, not a paid tier. Full design and numbers: [singulancelabs.com/research/post-quantum-cryptography](https://singulancelabs.com/research/post-quantum-cryptography).

| Surface | Post-quantum mechanism | Standard |
|:--|:--|:--|
| Memory writes | ML-DSA-65 signature per memory, on by default | FIPS 204 (lattice) |
| At rest | Store files, write log and backups sealed with AES-256-GCM-SIV | RFC 8452, 256-bit keys |
| Transport | [The server](SECURITY.md#the-server) speaks TLS 1.3 with the hybrid X25519MLKEM768 key exchange only; its certificate is classical | FIPS 203 (lattice KEM) |
| Audit trail | Hash-chained, append-only, SLH-DSA-SHA2-256s checkpoints | FIPS 205 (hash-based) |
| Verification | `/api/security/pqc` is public; `/verify-memory` and `/audit-verify` need a token of the tenant | — |

- **Keys.** Secret keys are stored only encrypted, never in the database.
- **At rest.** No file of a store holds readable memory content ([what stays visible](SECURITY.md#encryption-at-rest)).

### Keys: run `icarus init` once

```bash
icarus init                      # choose where the protecting key comes from; prints a root fingerprint
icarus key show                  # fingerprint and each tenant's keys
icarus key rotate --org acme     # new signing key; earlier signatures still verify
icarus key rewrap --key-source passphrase   # change the passphrase or key source
icarus verify --org acme         # check records, audit log and rollback anchor
icarus audit log --org acme      # who wrote what, when
icarus anchor export --org acme --out acme-anchor.json   # keep it away from this machine
icarus server token create --org acme                    # for someone who checks from outside
icarus server start --cert cert.pem --key key.pem        # port 8443, this machine only unless --host
```

Nothing can be saved or read before `icarus init`; keys are never made silently. The vault lives in
`~/.icarus/keys` and is protected by one of:

| Source | Where the protecting key is | Unattended (MCP server, daemon, CI) |
|:--|:--|:--|
| `keychain` | macOS Keychain or Windows Credential Manager | yes |
| `keyfile` | a file kept apart from the data (`--key-file`, or `ICARUS_KEY_FILE`) | yes |
| `passphrase` | typed, or `ICARUS_PASSPHRASE` (12 characters or more) | only with `ICARUS_PASSPHRASE` set |

Keep the root fingerprint somewhere else and set `ICARUS_ROOT_FINGERPRINT` to it: a vault that was
swapped for another one is then refused. Without that pin a swapped vault is not detected.
**If the passphrase or key is lost, the memories cannot be read again.** Reading needs the key as well
as writing.

**Coming from 0.1.x?** Your store opens again after a one-time migration, which signs and encrypts
it and keeps an encrypted backup of what was there:

```bash
icarus init                                  # once
icarus migrate store --org acme --dry-run    # what would be signed, and what would be held back
icarus migrate store --org acme
```

Only records whose old signature verifies are signed. The others are listed and kept out of recall
until you adopt them ([details](SECURITY.md#stores-written-by-01x)).

`icarus verify` exits with 2 when something was altered and 3 when the store was rolled back. To
check a store without trusting ICARUS itself, `verifier/icarus_verify.py` does it with Python's
standard library only ([details](SECURITY.md#checking-a-store-without-icarus)).

## What happens on recall