# MiniVecDB

An embedded, single-file database in Rust that does **SQL**, **full-text
search (BM25)** and **vector search (HNSW)**, and merges keyword and vector
results with Reciprocal Rank Fusion. Built as a private local knowledge base
for RAG over your notes, PDFs and slides.

> Status: **Stage 1 of 5 (storage engine) done.** No crash safety yet (Stage 2), so not ready for real data.

## Why

Keyword search misses synonyms. Vector search misses exact names and code
identifiers. Running Elasticsearch plus a vector database server is too heavy
for one person. MiniVecDB is one file that does both.

## Architecture

```mermaid
flowchart TD
    CLI["mvdb CLI / TCP server (Stage 5)"] --> SQL
    SQL["SQL parser + optimizer + volcano executor (Stage 3)"] --> IDX
    SQL --> TXN
    IDX["BM25 inverted index + HNSW + RRF (Stage 4)"] --> TXN
    TXN["Transactions: WAL, recovery, concurrency (Stage 2)"] --> BT
    BT["B+ tree (Stage 1)"] --> BP
    BP["Buffer pool, LRU eviction (Stage 1)"] --> PG
    PG["Pager: pread / mmap (Stage 1)"] --> FILE[("one .mvdb file")]
```

<!-- TODO(stage 5): GIF demo of `mvdb ask` here -->

## Roadmap

| Stage | What | Status |
|---|---|---|
| 1 | Paged file, LRU buffer pool, B+ tree, mmap vs pread | done |
| 2 | WAL, checkpoints, crash recovery, 2PL or MVCC | planned |
| 3 | SQL subset, volcano executor, joins, cost-based optimizer | planned |
| 4 | BM25 inverted index, HNSW, RRF, recall@k benchmark | planned |
| 5 | `mvdb` RAG CLI, TCP server with a binary protocol, Python binding | planned |

## Benchmarks

Honest numbers, measured on one 4-vCPU cloud VM; method, caveats and what
they mean are in [docs/design.md](docs/design.md). Run `cargo bench` yourself.

| Benchmark | MiniVecDB | Baseline |
|---|---|---|
| 1024 random 4 KiB page reads (warm) | pread 360 µs / mmap 168 µs | — |
| Insert 100k random keys | 501 ms | SQLite: 90 ms |
| Point lookup, 100k keys | 538 ns | SQLite: 2.57 µs (includes its SQL VM) |
| recall@10 / p50 latency | TBD | hnswlib: TBD |

## Build and test

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo bench
```

## Design

See [docs/design.md](docs/design.md).

## License

Apache-2.0. See [LICENSE](LICENSE).
