# MiniVecDB

An embedded, single-file database in Rust that does **SQL**, **full-text
search (BM25)** and **vector search (HNSW)**, and merges keyword and vector
results with Reciprocal Rank Fusion. Built as a private local knowledge base
for RAG over your notes, PDFs and slides.

> Status: **all 5 stages done**: storage, transactions + recovery, SQL, hybrid search, and the `mvdb` knowledge-base CLI with RAG answers and a TCP server. A Python binding is next.

## Why

Keyword search misses synonyms. Vector search misses exact names and code
identifiers. Running Elasticsearch plus a vector database server is too heavy
for one person. MiniVecDB is one file that does both.

## Architecture

```mermaid
flowchart TD
    subgraph app["mvdb (Stage 5)"]
        CLI["CLI: import / search / ask / sql"]
        SRV["TCP server, binary protocol"]
        CH["Chunker: Markdown, text, PDF"]
        EMB["Embedders: hash, Ollama, OpenAI-compatible, command"]
        LLM["LLMs: Ollama, OpenAI-compatible, Anthropic"]
    end
    CLI --> CH --> EMB
    CLI --> LLM
    CLI --> SQL
    SRV --> SQL
    CLI --> IDX
    SRV --> IDX
    SQL["SQL: parser, cost-based optimizer, volcano executor (Stage 3)"] --> TXN
    IDX["Hybrid search: BM25 + HNSW + RRF (Stage 4)"] --> TXN
    TXN["Transactions: strict 2PL, wait-die (Stage 2)"] --> BT
    BT["B+ tree (Stage 1)"] --> BP
    BP["Buffer pool, LRU eviction (Stage 1)"]
    BP --> WAL["WAL pager: log, recovery, checkpoint (Stage 2)"]
    WAL --> FILE[(".mvdb file + .mvdb-wal")]
```

![mvdb demo: importing notes, hybrid search, SQL over the same file, and a remote search over TCP](docs/demo.gif)

The GIF is a real session, recorded by [`scripts/demo_gif.py`](scripts/demo_gif.py).

## Roadmap

| Stage | What | Status |
|---|---|---|
| 1 | Paged file, LRU buffer pool, B+ tree, mmap vs pread | done |
| 2 | WAL, checkpoints, crash recovery, strict 2PL | done |
| 3 | SQL subset, volcano executor, joins, cost-based optimizer | done |
| 4 | BM25 inverted index, HNSW, RRF, recall@k benchmark | done |
| 5 | `mvdb` RAG CLI, TCP server with a binary protocol | done |
| next | Python binding, persisted HNSW graph, batch import transactions | planned |

## Benchmarks

Honest numbers, measured on one 4-vCPU cloud VM; method, caveats and what
they mean are in [docs/design.md](docs/design.md). Run `cargo bench` yourself.

| Benchmark | MiniVecDB | Baseline |
|---|---|---|
| 1024 random 4 KiB page reads (warm) | pread 360 µs / mmap 168 µs | — |
| Insert 100k random keys | 501 ms | SQLite: 90 ms |
| Point lookup, 100k keys | 538 ns | SQLite: 2.57 µs (includes its SQL VM) |
| Durable commit (1 put + WAL fsync) | 170 µs | — |
| SQL point select by primary key | 3.3 µs | SQLite: 1.2 µs |
| SQL join + filter (20k ⋈ 10k rows) | 4.6 ms | SQLite: 0.62 ms |
| recall@10 at ef=64 (20k × 128-d) | 0.985, 185 µs | hnswlib: 0.985, 65 µs |
| `mvdb search` as a new process, 5.8k passages | 27 ms | — |
| Hybrid search over TCP, 5.8k passages | 2.62 ms | — |

## Usage

### Knowledge base (`mvdb`)

```sh
cargo install --path crates/mvdb-cli      # installs the `mvdb` binary

mvdb import ~/notes ~/papers/raft.pdf     # Markdown, text and PDF; directories are walked
mvdb search "why is recovery redo-only"   # hybrid keyword + vector search
mvdb ask "how do checkpoints work?" --llm ollama:llama3.2
mvdb sql "SELECT title, passages FROM documents ORDER BY passages DESC LIMIT 5"
mvdb docs                                 # list documents
mvdb serve --addr 127.0.0.1:7878          # binary protocol, see docs/protocol.md
mvdb remote 127.0.0.1:7878 search "wal checksum"
```

The database file is `kb.mvdb` unless you pass `--db` or set `MVDB_DB`.
Running `import` again only re-reads files whose content has changed.

**Embedders** (`--embedder` or `MVDB_EMBEDDER`; use the same one every time,
because vectors from different models cannot be compared):

| Spec | Notes |
|---|---|
| `hash` (default) | Built in, offline. Matches words and word parts, but **not meaning**: it does not know that "car" ≈ "automobile". Good for trying the tool. |
| `ollama:nomic-embed-text` | A local model through [Ollama](https://ollama.com). Private and semantic. |
| `openai:<model>` | Any OpenAI-compatible `/embeddings` server (`OPENAI_BASE_URL`, `OPENAI_API_KEY`), such as llama.cpp, vLLM or LM Studio |
| `cmd:<program>` | Your own model: gets `{"texts": [...]}` on stdin, prints `{"embeddings": [[...]]}` |
| `none` | Keyword search only |

**LLMs for `ask`** (`--llm` or `MVDB_LLM`). Only the question and the top
passages are sent to the model:

| Spec | Notes |
|---|---|
| `none` (default) | No model: prints the retrieved passages |
| `ollama:llama3.2` | Local through Ollama (`OLLAMA_HOST`); nothing leaves your machine |
| `openai:<model>` | Any OpenAI-compatible `/chat/completions` server |
| `anthropic` | Anthropic Messages API (default model `claude-opus-5-5`, or `anthropic:<model>`); set `ANTHROPIC_API_KEY` |

### SQL (Stage 3)

```rust
use mvdb_sql::Database;

let db = Database::open("notes.mvdb")?;
db.execute("CREATE TABLE notes (id INT PRIMARY KEY, title TEXT NOT NULL)")?;
db.execute("INSERT INTO notes VALUES (1, 'B+ trees'), (2, 'ARIES')")?;
print!("{}", db.execute("SELECT title FROM notes WHERE id = 2")?);
print!("{}", db.execute("EXPLAIN SELECT title FROM notes WHERE id = 2")?);
```

Interactive shell: `cargo run -p mvdb-sql --example sql_repl -- my.mvdb`

### Storage API (Stage 2)

```rust
use mvdb_storage::{Db, Options};

let db = Db::open("notes.mvdb", Options::default())?;
let docs = db.tree(0)?; // tree in root slot 0, created on first use

let mut tx = db.begin();
tx.put(docs, b"doc:1", b"hello")?;
tx.commit()?; // durable once this returns

assert_eq!(db.begin().get(docs, b"doc:1")?, Some(b"hello".to_vec()));
```

## Build and test

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo bench
```

## Design

See [docs/design.md](docs/design.md) for every stage, and
[docs/protocol.md](docs/protocol.md) for the wire protocol.

## License

Apache-2.0. See [LICENSE](LICENSE).
