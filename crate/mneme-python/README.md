# mneme-python

Python binding for [mneme](https://github.com/amar3012005/ICARUS) — a memory filesystem for AI
agents: per-tenant mmap'd vector + temporal + graph store, plus native BM25 lexical search. Same
engine and on-disk format the Node binding (`singulance-amr`) wraps — one Rust core, two language
bindings, identical behavior and identical `.amr` files. Not a reimplementation.

## Install

Build the Python binding from source with [maturin](https://www.maturin.rs/):

```bash
git clone https://github.com/amar3012005/ICARUS
cd ICARUS/crate/mneme-python
pip install maturin
maturin develop --release
```

## Quickstart

The engine does not embed text itself — you provide the vectors (from whatever embedding model
you already use). This mirrors the Node binding's contract exactly.

```python
from mneme_python import MnemeStore, init_vault

# Once per computer or server: the vault that holds the signing keys. Keep the key file away from
# the data folder. `icarus init` in the command line tool does the same.
init_vault("/path/to/data", key_file="/path/to/secret/icarus.key")

store = MnemeStore("/path/to/data", "my-org", dim=1024)

vec = my_embedding_model.embed("user prefers dark mode")
slot_id = store.insert("user prefers dark mode", vec, valid_from=0)

hits = store.recall(my_embedding_model.embed("ui settings"), top_k=5)
for h in hits:
    print(h.slot_id, h.score, h.text)
```

### Signed writes

Every insert, edge and delete is signed with the tenant's ML-DSA-65 key before it is committed.
Without the key nothing is written; reading needs no secret.

```python
store.verify_slot(slot_id)  # {"status": "verified", "key_id": ..., "alg": "ML-DSA-65", ...}
store.verify_all()          # {"ok": True, "verified": 1, "unsigned": [], "failures": [], ...}
```

A store written by 0.1.x has no signed ledger: it opens for reading, and writing is refused
with `ICARUS_STORE_NEEDS_MIGRATION` until it is migrated.

### Native BM25 lexical search

Real document-frequency/IDF statistics, not a substring heuristic — the same algorithm the Node
binding uses (both call the shared `mneme-bm25` crate, so scores are identical across languages).

```python
hits = store.bm25_search("warranty terms", top_k=10)
# [MnemeHit(slot_id=.., score=.., text=..), ...] -- best match first, non-matches absent
```

### PQ/ADC recall — an alternative to HNSW, not a universal upgrade

```python
store.train_pq(seed=42)       # one-time, blocks for its duration -- call after a bulk load
hits = store.recall_pq(query_vec, top_k=5)  # raises ValueError if train_pq() hasn't run
```

Real, measured tradeoff (bge-m3, see `mneme/bench/RESULTS.md`): at 10k vectors PQ beats
`enable_hnsw()` on both build time and query latency at equal recall; at 100k it still builds
~6x faster but queries ~3x slower at equal recall (PQ scans every live code at O(n) with a cheap
per-item cost; HNSW's near-O(log n) traversal wins once the shard grows). Good fit: shards you
rebuild often — dev/test, small orgs, frequently-retrained data. Measure your own shard size
before reaching for this over `enable_hnsw()` at real scale.

### Layers, graph edges, lifecycle

```python
# 0=memory, 1=evidence, 2=cognitive — one shard holds all three, filterable at recall time.
store.insert_layered("supporting evidence text", vec, valid_from=0, layer=1)
evidence_only = store.recall_layer(query_vec, top_k=5, layer=1)

store.add_edge(slot_a, slot_b, edge_type=1, weight=255)
reachable = store.traverse_typed(slot_a, edge_type=1, max_hops=2)

store.delete(slot_id)
store.flush()  # explicit durability point; the engine already flushes on write
print(store.live_count())
```

## Framework integrations

Optional, pure-Python adapters that import their framework lazily — neither is a hard dependency
of `mneme-python` itself.

### LangChain

Not on PyPI yet (see Install above) — after building from source, `pip install langchain-core`
alongside it gets you this adapter (it's a lazy-imported extra, no separate build step):

```python
from mneme_python import MnemeStore
from mneme_integrations.langchain import MnemeRetriever

store = MnemeStore("/path/to/data", "my-org", dim=1024)
retriever = MnemeRetriever(store=store, embed_query=my_embedding_model.embed, top_k=5)
docs = retriever.invoke("what's our warranty policy?")
```

### LlamaIndex

Same story — `pip install llama-index-core` after building from source:

```python
from mneme_python import MnemeStore
from mneme_integrations.llamaindex import MnemeVectorStore
from llama_index.core.schema import TextNode
from llama_index.core.vector_stores.types import VectorStoreQuery

vstore = MnemeVectorStore(mneme=MnemeStore("/path/to/data", "my-org", dim=1024))
vstore.add([TextNode(text="...", embedding=my_embedding_model.embed("..."))])
result = vstore.query(VectorStoreQuery(query_embedding=query_vec, similarity_top_k=5))
```

## API coverage

Open, insert (plain and layered), vector recall, native BM25 lexical search, typed graph
edges/traversal, and lifecycle operations including delete, flush, and live-count inspection.

## Testing

```bash
pip install -e ".[test]"
pytest tests/ -v
```

## License

Apache-2.0, same as the rest of the repository.
