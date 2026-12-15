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
| Transport | Hybrid X25519 + ML-KEM-768 key exchange | FIPS 203 (lattice KEM) |
| Audit trail | SLH-DSA-SHA2-128s hash-chained, append-only | FIPS 205 (hash-based) |
| Verification | Public endpoints: `/api/security/pqc` · `/verify-memory` · `/audit-verify` | — |

- **Key separation.** Signing keys live only in the runtime environment, never in the database.

## What happens on recall