# Published test vectors

Copied, unchanged in value, from:

| Files | Source | Commit | Licence |
|---|---|---|---|
| `ML-DSA-*`, `ML-KEM-*`, `SLH-DSA-*` | usnistgov/ACVP-Server, `gen-val/json-files/<name>/internalProjection.json` | `3adf0837732eab0f801b387692b2db2166687208` | NIST, public domain (U.S. Government work) |
| `aes_gcm_siv_test.json`, `hkdf_sha384_test.json` | C2SP/wycheproof, `testvectors_v1/` | `cb2308fa39a7451e03405ef4796d62dc9924d82d` | Apache-2.0 |

Argon2id is checked against the vector of RFC 9106 section 5.3, written into `known_answer.rs`.

`subset.py` keeps only the parameter sets ICARUS uses. To refresh, download the upstream files into
a new folder and run `python3 -I subset.py <that folder> .`.

Passing these vectors is not FIPS validation.
