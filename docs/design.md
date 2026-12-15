# MiniVecDB design

This file is updated at the end of every stage. It records what we built,
why, and what we measured.

## Stage 1: storage engine

### File layout

- The database is one file, split into fixed-size **pages** of 4096 bytes.
- Page `n` starts at byte `n * 4096`. A `PageId` is a `u32`, so the file can
  hold up to 2^32 pages (16 TiB).
- The file length must always be a multiple of the page size. A file that is
  not is rejected on open (it was probably cut off mid-write).
- New pages are created by growing the file with `set_len`; the OS fills
  them with zeros.
- Page 0 is the header (`meta.rs`): magic `MVDB\0\0\0\x01`, format version,
  head of the free-page list, and 64 "root slots" where higher layers store
  root page ids (Stage 3 will keep the catalog there).
- Freed pages form a linked list through their first bytes and are reused
  before the file grows.

### Pager

`Pager` is a trait with `read_page`, `write_page`, `allocate_page`,
`num_pages` and `sync`. It moves whole pages and knows nothing about their
contents.

- `FilePager` uses positional I/O (`pread`/`pwrite` via `FileExt`): one
  syscall per page, no shared seek cursor.
- `MemPager` keeps pages in a `Vec` and counts reads and writes. Tests use it
  to check exactly how much I/O the buffer pool did.
- `MmapPager` maps the file with `memmap2`. Reads and writes are `memcpy`
  into/out of the mapping; `sync` is `msync` + `fsync`. The mapping grows by
  doubling so allocation does not remap every time.
- Both file pagers produce byte-identical files and pass the same tests.

### Buffer pool

- A fixed number of **frames** (capacity), each holding one page plus a
  `dirty` flag.
- A `page_table: HashMap<PageId, FrameId>` says which frame holds which page.
- Access is through closures, `read_page(id,### LRU replacer

Tracks frame ids only. `touch` on every access, `pop_lru` to choose a victim.

- Implemented as a doubly linked list stored in two `Vec`s (`prev`, `next`)
  indexed by frame id. Frame ids are dense `0..capacity`, so the `Vec` is the
  node table and every operation is O(1) with no allocation after `new`.
- Known weakness: one big scan (e.g. a full range scan) pushes every hot page
  out ("sequential flooding"). LRU-K or CLOCK with a scan-resistant variant
  would fix it; revisit when the query layer issues scans.

### Buffer pool miss path

On a miss the page is read into a fresh buffer **before** a victim is
chosen. If the read fails, nothing has changed: no cached page lost its
frame, and no frame is half-filled. If writing back a dirty victim fails,
the victim goes back into the LRU. (`failed_read_leaves_pool_usable` checks
this.)

### B+ tree

Code: `btree.rs`. Keys and values are byte strings (keys 1–256 bytes, values
up to 1024 bytes; bigger values need overflow pages, planned for Stage 3).

Page formats (little endian):

```text
leaf:     [1][n: u16][next_leaf: u32]  n × ([klen: u16][vlen: u16][key][value])
internal: [2][n: u16][child_0: u32]    n × ([klen: u16][key][child_i+1: u32])
```

`child_i` holds keys `k` with `key_{i-1} <= k < key_i`. Leaves are linked
left to right; page 0 (the header) doubles as the "no next leaf" marker.

Decisions:

- **Split by bytes, not by count.** Entries vary in size, so a node is "full"
  when its encoded size passes 4089 bytes. A split picks the point that makes
  the two halves closest in bytes. Because one entry is at most 1284 bytes
  (≤ a third of a page; checked at compile time), both halves always fit.
- **Delete rebalances.** A node under a quarter full asks its parent to fix
  it. The parent concatenates it with a sibling: if the result fits in one
  page it is a merge (right page freed, separator removed), otherwise the
  entries are split evenly again (redistribution, separator replaced). A
  longer separator can overflow the parent, so delete can also cause splits.
- **Stable root id.** When the root splits, its contents move to a new page
  and the root page becomes the new parent. When the root has one child left,
  the child is pulled up into the root page. So a tree's root id never
  changes, and the catalog can store it once.
- **Decode to modify, scan to read.** Modifications decode a node into Rust
  `Vec`s, change it, and encode it back. Lookups and the descent part of
  insert/delete scan page bytes directly and decode only the nodes that
  actually change. That one change made inserts 2.2× faster.
- **Single-threaded.** Every call takes `&mut BufferPool`. Stage 2 adds
  latching (crabbing) and the WAL.

Testing: unit tests, plus two proptest model tests that run random
insert/delete/get/range sequences against `std::collections::BTreeMap` (one
with small keys, one with max-size keys so internal nodes split and merge
constantly), then run `BTree::check`, which verifies: sorted keys, keys
inside parent bounds, all leaves at one depth, no page reachable twice, no
empty non-root nodes, and that the leaf chain matches the in-order leaves.
Set `PROPTEST_CASES=2000` for a long fuzz run.

### mmap vs pread

`benches/pager.rs`. 64 MiB file, warm in the OS page cache, 1024 page
accesses per iteration. This measures the CPU cost of each path, not disk.

Results on a 4-vCPU cloud VM (Intel Xeon @ 2.3 GHz, ext4), criterion
medians. Cloud VMs are noisy; rerun on your own machine before quoting.

| Workload | pread / pwrite | mmap |
|---|---|---|
| 1024 random 4 KiB reads | 360 µs (10.9 GiB/s) | 168 µs (23.3 GiB/s) |
| 1024 sequential 4 KiB reads | 439 µs | 210 µs |
| 1024 random 4 KiB writes (no sync) | 505 µs | 214 µs |
| B+ tree get, 200k keys, 64-frame pool | 941 ns | 778 ns |

Reading the numbers:

- On a warm cache, mmap wins by about 2× on raw page access: there is no
  syscall, just a `memcpy` from already-mapped memory.
- Through the buffer pool the gap shrinks to about 1.2×, because most of the
  time goes to the B+ tree search and the pool, not the copy.
- The mmap write number does not include `msync`, and the OS may write mmap
  pages to disk whenever it likes. That is the real problem for a database:
  with a WAL (Stage 2) we must guarantee a page is **not** written before its
  log record, and mmap gives us no way to stop the OS. Errors also arrive as
  `SIGBUS` instead of `io::Error`. See Crotty, Leis, Pavlo, "Are You Sure You
  Want to Use MMAP in Your Database Management System?" (CIDR 2022).
- Decision: `FilePager` (pread) stays the default; `MmapPager` is kept for
  experiments and read-only use.

Cold-cache variant (Linux): drop caches between runs with
`sync; echo 3 | sudo tee /proc/sys/vm/drop_caches`, then rerun. Expect both
paths to be dominated by device latency, with mmap paying page-fault costs.

### B+ tree vs SQLite

`benches/btree_vs_sqlite.rs`. 100k random 8-byte keys, 32-byte values,
16 MiB cache on both sides. SQLite uses a `WITHOUT ROWID` table (a B-tree
keyed by `k`), `journal_mode=OFF`, `synchronous=OFF`, all inserts in one
transaction, prepared statements. MiniVecDB has no WAL yet and does one
`fsync` at the end of the insert run (SQLite does none).

| Workload | MiniVecDB | SQLite 3 (bundled) |
|---|---|---|
| Insert 100k random keys | 501 ms (≈200k/s) | 90 ms (≈1.1M/s) |
| Point lookup (warm) | 538 ns | 2.57 µs |

Honest reading:

- Inserts are about 5.5× slower than SQLite. Every insert decodes and
  re-encodes the whole leaf (dozens of small `Vec` allocations). SQLite edits
  its slotted pages in place. Fix: slotted-page layout with in-place insert
  (planned before Stage 3).
- Lookups are about 4.8× faster, but this is not a fair win for the storage
  engine: SQLite's path includes its bytecode VM, statement reset and value
  marshalling, which we do not have yet. Re-measure after Stage 3 through our
  own SQL layer.

re lazy: a dirty page goes to disk only when it is evicted or on
  `flush_all`.
- Eviction policy: LRU (see below). Counters: hits, misses, evictions, dirty
  writebacks.

### LRU replacer

Tracks frame ids only. `touch` on every access, `pop_lru` to choose a victim.
(Design notes added after the exercise is reviewed.)

### B+ tree

(Coming next.)

### mmap vs pread

(Coming next: method and results.)

## Stage 2: transactions and recovery

### Concepts in short

- **Transaction:** a group of reads and writes that behaves as one unit.
  **ACID** = Atomic (all or nothing), Consistent (invariants hold),
  Isolated (concurrent transactions do not see each other's half-done
  work), Durable (once commit returns, a crash cannot undo it).
- **Write-ahead log (WAL):** before changing data, append a description of
  the change to a log and fsync the log. After a crash, replay the log.
  The rule is "log first, data later".
- **Checkpoint:** copy logged changes into the main file so the log can be
  emptied and recovery stays short.
- **ARIES** (the classic recovery algorithm) has three passes after a
  crash: *analysis* (what was running, which pages were dirty), *redo*
  (repeat history from the log), *undo* (roll back losers). It allows
  "steal" (uncommitted pages may be written to the data file) and
  "no-force" (committed pages need not be written at commit), which is why
  it needs both redo and undo.
- **Two-phase locking (2PL):** take locks while running, release none until
  the end. Gives serializability. **Strict** 2PL releases at commit/abort,
  so nobody reads uncommitted data.
- **MVCC** (the alternative we did not pick): keep several versions of each
  row so readers never block writers. Better for read-heavy concurrency, but
  needs version chains and garbage collection.

### Design

```
Txn (buffered writes, key/tree locks)
   │ commit: under the db mutex
   ▼
B+ tree ──► BufferPool ──► WalPager ──► x.mvdb-wal  (append-only, fsync on commit)
                                └─────► x.mvdb      (written only by checkpoint)
```

- **WalPager** (`wal.rs`) implements the same `Pager` trait, so the B+ tree
  and buffer pool did not change. Page writes append full-page frames to the
  WAL; `commit` appends a commit frame and fsyncs. Reads look in the WAL
  index first, then the database file.
- **No-steal towards the data file, no-force at commit.** The database file
  only receives pages from already-committed WAL frames during a checkpoint,
  so it never holds uncommitted data. Recovery is therefore ARIES's
  analysis + redo only, no undo. This is the same idea as SQLite's WAL mode.
  The buffer pool may still evict uncommitted dirty pages during a commit;
  they go to the WAL as page frames with no commit frame after them, and
  recovery discards them.
- **Torn writes and stale frames.** Each frame has a checksum chained from
  the previous frame and a random per-generation salt. Recovery stops at the
  first frame that fails the chain; anything after the last commit frame is
  dropped. Resetting the WAL writes a new salt first, so leftovers from the
  previous generation can never be replayed.
- **Checkpoint order:** copy pages → fsync database file → write new WAL
  header (new salt) → truncate WAL. A crash at any point either replays the
  same pages again (idempotent) or finds an empty WAL.
- **Isolation: strict 2PL, serializable** (`lock.rs`). Lock targets are a
  whole tree or one key (multiple-granularity locking with IS/IX/S/X). Point
  reads take IS(tree)+S(key), writes IX(tree)+X(key), range scans S(tree),
  which conflicts with writers' IX and prevents phantoms.
- **Deadlocks: wait-die.** Older transactions wait for younger ones; younger
  ones abort with `Error::Conflict` and retry with the same timestamp
  (`Db::begin_retry`), so they cannot starve. No deadlock detector needed.
- **Writes are buffered in the transaction** and applied to the B+ trees
  only at commit, under one database mutex. That keeps physical page access
  single-threaded (no latch crabbing yet) while transactions still run and
  lock concurrently. Abort is free: drop the buffer.
- If applying or logging a commit fails half-way, `rollback` truncates the
  WAL back to the last commit and the buffer pool is emptied.

### Testing

- `tests/wal.rs`: recovery without checkpoint; uncommitted tail lost; WAL
  cut at many byte offsets (torn writes); a flipped byte in a frame; a stale
  tail from an older WAL generation.
- `lock.rs` unit tests: compatibility matrix, upgrade, wait-die both ways.
- `tests/txn.rs`: read-your-writes, abort, a transaction larger than the
  cache, phantom prevention, and 4 threads × 200 concurrent bank transfers
  (total conserved, every committed transfer counted once).
- `tests/crash.rs` + `src/bin/mvdb-crash-worker.rs`: a child process runs
  transfers plus inserts/deletes across two trees; the test SIGKILLs it at
  random moments, reopens, and checks durability (no acknowledged commit
  lost), atomicity across trees, the balance invariant, and B+ tree
  structure. 300 kills and 53,056 committed transactions with no violation.
  Sanity check: making commits non-atomic (one commit per write) is caught
  in the 2nd round.
- Limitation: SIGKILL does not lose the OS page cache, so this does not
  prove fsync placement against power loss. A fault-injecting pager that
  drops un-fsynced writes is the next step.

### Numbers (same 4-vCPU cloud VM)

| Workload | Time |
|---|---|
| Durable commit, one 32-byte put (WAL fsync) | 170 µs |
| Read-only transaction, one get | 845 ns |

The durable commit is almost all fsync latency. Group commit (one fsync for
many concurrent committers) is the standard fix.

## Stage 3: query layer (`crates/mvdb-sql`)

### Concepts in short

- **Relational algebra:** queries are trees of operators: selection σ
  (filter rows), projection π (pick columns), join ⋈, sort, limit. SQL is
  parsed into such a tree, then rewritten into a cheaper equivalent one.
- **Volcano (iterator) model:** every operator has `next()` that returns one
  row. The root pulls rows from its children, which pull from theirs. Simple
  and composable; costs one virtual call per row per operator.
- **Join algorithms:** *nested loop* compares every pair (works for any
  condition, O(L·R)); *index nested loop* probes an index of the inner table
  for each outer row (O(L·log R)); *hash join* builds a hash table on the
  smaller side and probes it with the other (O(L+R), equality only).
- **Cost-based optimizer:** estimate how many rows each operator produces
  (cardinality) and how much work it costs, then pick the cheapest plan.
  Estimates come from statistics (here: row counts) and default
  selectivities (System R style: `col = const` keeps 10%, ranges a third).

### Pipeline

```
SQL ─► lexer ─► recursive-descent parser ─► AST ─► binder ─► optimizer ─► physical plan ─► executor
```

- **Supported:** `CREATE TABLE` (INT, FLOAT, TEXT, BOOL, `INTEGER PRIMARY
  KEY`, `NOT NULL`), `INSERT` (multi-row, column list), `SELECT` with inner
  joins (`JOIN ... ON` and comma joins), `WHERE` with three-valued logic,
  `ORDER BY`, `LIMIT`, `UPDATE`, `DELETE`, `EXPLAIN`.
- **Catalog:** a B+ tree in storage root slot 8, one entry per table (tree
  id, columns, primary key, next row id, row count).
- **Rows:** each table is a B+ tree keyed by row id (encoded so byte order is
  numeric order). An `INTEGER PRIMARY KEY` *is* the row id, like SQLite, so
  primary-key lookups and range scans come for free.
- **Statements are autocommit transactions** with automatic retry on
  wait-die conflicts (keeping the original timestamp).

### Optimizer

1. Bind names to `(table, column)`; WHERE and all ON clauses become one list
   of conjuncts (equivalent for inner joins).
2. **Predicate pushdown:** single-table conjuncts go to that table's scan.
3. **Access path:** `pk = c` → `PkLookup`; `pk </<=/>/>= c` (combined) →
   `PkRange`; otherwise `SeqScan` with the filter.
4. **Join order (greedy):** start from the table with the fewest estimated
   rows; repeatedly add the table whose join is cheapest, skipping tables
   with no join predicate while connected ones remain (avoids cross
   products). Each step costs IndexNestedLoop, HashJoin and NestedLoop.
5. Leftover predicates → Filter; then Sort, Project, Limit.

Costs: SeqScan = N, PkLookup = 3, PkRange = 3 + matched, INL = outer +
3·outer rows, HashJoin = L + R (+ child costs), NestedLoop = L·R. The
optimizer really is cost-based: `orders JOIN users ON u.id = o.user_id`
uses a hash join when both tables have a handful of rows and switches to
an index nested loop once `users` has 1,000 rows (see
`explain_picks_access_paths_and_joins`).

### Executor

Volcano operators: Scan (streams 256-row batches from storage, so big
tables are never loaded whole), PkLookup, IndexNestedLoop, HashJoin (build
side = smaller estimate), NestedLoop (inner side materialized once),
Filter, Sort, Project, Limit. Expressions are bound once, then compiled to
row positions for the concrete row layout of each operator.

### Testing

Parser unit tests (precedence, syntax errors), end-to-end SQL tests (NULL
logic, constraints, atomic multi-row insert, joins in both syntaxes, 3-way
join with ORDER BY/LIMIT, UPDATE/DELETE, persistence, EXPLAIN choices), a
row-codec round-trip property test, and a property test that runs hash,
index-nested-loop and nested-loop joins on random data (with NULLs) and
compares against a brute-force join computed in the test.

### Numbers vs SQLite (same 4-vCPU VM, `benches/sql_vs_sqlite.rs`)

10k users, 20k orders. SQLite in WAL mode with `synchronous=FULL`, so
autocommit inserts are durable on both sides.

| Query | MiniVecDB | SQLite |
|---|---|---|
| `SELECT name FROM users WHERE id = ?` | 3.3 µs | 1.2 µs |
| Join + filter (`orders ⋈ users`, `total > 98`) | 4.6 ms | 0.62 ms |
| Durable single-row INSERT | 189 µs | 55 µs |

Honest reading:

- Point select: we parse and plan every statement (no prepared-statement
  cache), SQLite reuses a compiled statement. 2.8× slower.
- Join: 7.5× slower. Our scan decodes every row into `Vec<Value>` and the
  row-at-a-time `Box<dyn Operator>` calls add up; SQLite's bytecode VM reads
  columns lazily from the page. The default selectivity for `total > 98` is
  1/3 while the true value is 1%, so cost estimates are also far off;
  histograms would fix that.
- Insert: we log full 4 KiB page images for every page a statement touches
  (row leaf + catalog page + header) and fsync; SQLite's WAL also logs pages
  but touches fewer. Group commit and physiological logging are the fixes.

### Known limits

No aggregates/GROUP BY, no secondary indexes, no outer joins, rows up to
1 KiB (no overflow pages), primary key cannot be updated, statements are
autocommit only.

## Stage 4: full-text + vector search (`crates/mvdb-search`)

### Concepts in short

- **Inverted index:** for every term, the list of documents containing it
  (a *posting list*) with the term frequency. A query reads only the lists
  of its terms instead of every document.
- **BM25:** score(d) = Σ over query terms of
  `idf · tf·(k1+1) / (tf + k1·(1 − b + b·|d|/avgdl))`, with
  `idf = ln(1 + (N − df + 0.5)/(df + 0.5))`. Rare terms count more (idf),
  repeating a term helps but saturates (k1 = 1.2), and long documents are
  normalized (b = 0.75).
- **Cosine similarity:** the angle between two embedding vectors,
  `a·b / (|a||b|)`. We normalize vectors once on insert, so it is just a dot
  product.
- **HNSW:** a proximity graph searched greedily, with sparse upper layers
  (like a skip list) for long jumps. `M` = edges per node, `ef` = beam width:
  larger `ef` → higher recall, slower search.
- **Reciprocal Rank Fusion:** fused score = Σ 1/(60 + rank). Uses only ranks,
  so BM25 scores and cosine similarities need no calibration.

### Design

- **Tokenizer:** lowercase, split on non-word characters, keep code
  identifiers whole *and* split them (`read_page` → `read_page`, `read`,
  `page`; `BufferPool` → `bufferpool`, `buffer`, `pool`), drop stop words.
  No stemming: exact names matter here, and vectors cover word forms.
- **Postings are B+ tree keys** `term 0x00 doc_id` → (tf, doc length), so the
  index is transactional and crash-safe for free, and a posting list is a
  prefix range scan. The document length is copied into each posting:
  looking documents up one by one was 80% of query time (15 ms → 6.5 ms).
- **Vectors** are stored in the database (chunked to fit the 1 KiB value
  limit). The **HNSW graph lives in memory** and is rebuilt from the stored
  vectors on open. Trade-off: the graph can never disagree with committed
  data, but opening a large index costs a rebuild (≈ 1,900 inserts/s at 128
  dims). Persisting the graph is the next step for large collections.
- **HNSW details:** neighbour-selection heuristic (paper's Algorithm 4) with
  pruned-connection backfill, all vectors in one contiguous `Vec<f32>`, an
  8-lane dot product the compiler vectorizes, and a bitset for visited nodes
  (replacing a `HashSet` made search 2× faster). Deletes are tombstones.
- **Hybrid search** takes the top `max(4k, 20)` from each side and fuses with
  RRF; each hit reports its rank on both sides, which makes results
  explainable ("found by keyword", "found by meaning", or both).

### recall@k vs hnswlib

`examples/recall.rs` builds a dataset, computes exact top-10 by brute force,
writes `.fvecs` files, and `bench/hnswlib_recall.py` runs hnswlib 0.8 on the
same files with the same parameters (cosine, M=16, ef_construction=200, one
thread). 20,000 vectors × 128 dims, heavily overlapping Gaussian clusters,
500 queries. Same 4-vCPU VM.

| ef | MiniVecDB recall@10 | MiniVecDB µs/query | hnswlib recall@10 | hnswlib µs/query |
|---|---|---|---|---|
| 16 | 0.9754 | 66 | 0.9734 | 23 |
| 32 | 0.9802 | 109 | 0.9796 | 36 |
| 64 | 0.9846 | 185 | 0.9850 | 65 |
| 128 | 0.9914 | 374 | 0.9902 | 126 |
| 256 | 0.9970 | 749 | 0.9954 | 250 |

Build: MiniVecDB 10.7 s, hnswlib 4.3 s. Brute force: 1.4 ms/query.

Honest reading: **the recall curves match** (the graph quality is the same),
but hnswlib is about **3× faster per query** and 2.5× faster to build. It
uses hand-written SIMD distance kernels, prefetching, and a reused
visited-list pool; we use portable Rust and allocate a bitset and heaps per
query. Even so, ef=16 is 20× faster than brute force at 97.5% recall.

### Query latency (`benches/search.rs`, 10k docs)

| Query | Time |
|---|---|
| HNSW top-10, ef=64, 64 dims | 28 µs |
| BM25, two terms that each appear in ~72% of docs | 6.5 ms |
| Hybrid (both + RRF) | 4.9 ms |

The BM25 case is a worst case (≈14,500 postings to score). Top-k pruning
(WAND / block-max) would skip most of them.

### Testing

Tokenizer cases (identifiers, Unicode, stop words), BM25 ranking properties
(identifier match, tf saturation with length normalization, idf), upsert and
delete on both indexes, hybrid behaviour (a synonym query with no keyword
hit is found through the vector side, an exact identifier with a vague
vector is pulled up by the keyword side), persistence and HNSW rebuild,
HNSW recall > 0.95 and exact self-match, tombstones and replacement, RRF
arithmetic and tie-breaking.

## Stage 5: knowledge-base app (`crates/mvdb-cli`, binary `mvdb`)

### Concepts in short

- **RAG (retrieval-augmented generation):** do not ask a model to remember
  your notes. Search them first, paste the few best passages into the
  prompt, and ask the model to answer *only from those passages* and cite
  them. The answer is grounded and checkable, and the model never sees the
  rest of the knowledge base.
- **Chunking:** retrieval works on passages, not files. A passage should be
  small enough to be about one thing (here ≤ 640 bytes) and should keep its
  context: the heading path it sits under (`Recovery > Checkpoints`). The
  document title (the first `# ` heading) is stored once on the document.
- **Embeddings:** a model maps text to a vector so that texts with similar
  meaning get nearby vectors. Different models give vectors in different
  spaces, which cannot be compared, so a knowledge base must remember which
  model built it.
- **Wire protocol:** bytes on a socket have no message boundaries. A
  length-prefixed frame (`u32 length, u8 opcode, payload`) tells the reader
  exactly how much to read before parsing. See [protocol.md](protocol.md).

### Design

```
Markdown / text / PDF ─► chunk ─► embed ─┬─► SQL: documents, passages
                                          └─► SearchIndex: BM25 + HNSW (passage id = doc id)
question ─► hybrid search ─► top-k passages ─► prompt with [1]..[k] ─► LLM ─► answer + sources
```

- **Everything is in the one database file.** `documents` and `passages`
  are ordinary SQL tables, so `mvdb sql "SELECT ..."` works on them. The
  passage id is also its id in the search index.
- **Chunker:** paragraphs and fenced code blocks are the units. Blocks under
  the same heading are packed greedily up to 640 bytes. A block that is too
  long is cut at a line end, then a sentence end, then a space, in the
  second half of the window. It is only cut mid-word as a last resort, and
  always on a UTF-8 boundary. Front matter is skipped. A row (ids, heading,
  body) must fit one 1 KiB B+ tree value, because overflow pages are not
  implemented, and that is where the 640-byte limit comes from. A proptest
  checks that every word of the input (except heading lines) comes out, in
  order, and that no passage is over the limit.
- **What gets indexed** is `title + heading + body`, so a question about
  "WAL recovery" matches a passage under the heading "Recovery" in the
  document titled "Write-ahead log", even when the body says neither word.
- **Re-import is incremental:** a content hash (FNV-1a) per document. If
  the hash is unchanged, the file is skipped. If it changed, the old
  passages and index entries are deleted and the file is re-chunked.
- **Crash safety across two indexes:** each SQL statement and each index
  update is its own transaction (there is no cross-statement transaction
  API in the SQL layer yet). Import writes passages first and the
  `documents` row last, so a document row means "complete". On open,
  passages whose document row is missing are deleted from both the table
  and the index. Search skips index entries that have no row.
- **Embedders** are a trait with four implementations, chosen by a spec
  string: `hash` (built-in, offline, deterministic feature hashing of words
  and character trigrams; it is lexical and does *not* know synonyms, and
  the docs say so), `ollama:<model>`, `openai:<model>` (any
  OpenAI-compatible server), and `cmd:<program>` (JSON on stdin/stdout, a
  hook for your own model). The name is stored in `kb_meta`, and opening
  with a different embedder is an error.
- **LLMs** are a trait too: `ollama:<model>` (local and private),
  `openai:<model>`, and `anthropic[:<model>]`. The Anthropic client calls
  the Messages API over plain HTTP, because there is no official Rust SDK.
  It uses `claude-opus-5-5` with adaptive thinking by default, turns on
  server-side refusal fallback, and reads only the `text` blocks of the
  reply. With `--llm none` (the default), `ask` prints the retrieved
  passages, so the tool is useful with no model at all.
- **Prompt:** numbered sources `[n] title > heading (path)` followed by the
  passage. The system prompt says to answer only from the sources, cite
  them as `[n]`, and say so when the sources do not contain the answer. If
  retrieval finds nothing, the LLM is not called.
- **Server:** one thread per connection (`std::thread::scope`), all sharing
  one `Kb`. The storage engine's locks make concurrent use safe. A malformed
  frame gets an error reply and the connection is closed. Every other error
  leaves the connection open. Frames are capped at 16 MiB, and every count
  in a message is checked against the bytes left, so a forged count cannot
  cause a huge allocation (fuzzed with proptest).
- **Flat vector search for small collections:** in Stage 4 the HNSW graph
  was rebuilt on every open. For a one-shot CLI command on 5,800 passages,
  that rebuild was 3.2 s of a 3.2 s search. `Params::flat_below` now keeps
  the index flat (exact brute-force scan) until the collection reaches
  20,000 vectors, and builds the graph once at that point. Scanning 5,800
  × 256 floats takes well under a millisecond. **Open + search went from
  3.2 s to 27 ms.** It is also exact (recall 1.0). This is the same advice
  FAISS gives: use a flat index for small collections.

### Numbers (same 4-vCPU VM)

Corpus: 500 generated Markdown notes, 4 MB, 5,812 passages, `hash`
embedder with 256 dims.

| What | Time |
|---|---|
| `mvdb import` (chunk, embed, SQL insert, index; durable) | 8.6 s (≈ 680 passages/s) |
| `mvdb search` as a fresh process (open + search) | 27 ms (was 3.2 s before flat search) |
| `Kb::search` top-5 hybrid, in process (`benches/kb.rs`) | 2.38 ms |
| Same search over TCP on loopback | 2.62 ms |
| Ping round trip over TCP | 32 µs |

Import is bound by one durable commit per index update. A batch import
transaction would remove most of the fsyncs. Search time is mostly BM25 on
a vocabulary of only 60 words, where every term is in most passages (the
worst case, as in Stage 4).

### Testing

- Chunker: unit cases (heading paths, title fallback, packing, code fences,
  sentence splits, PDF page breaks), plus proptests for word preservation,
  size limits and UTF-8 safety.
- Knowledge base: import a fixture directory (Markdown, text and a
  hand-written two-page PDF); incremental re-import (unchanged, changed,
  removed); reopen with HNSW rebuild; refusing a different embedder;
  keyword-only mode; a broken PDF is reported but does not stop the import;
  SQL injection-shaped and Unicode text; cleanup of an interrupted import;
  the RAG prompt shape with a fake LLM.
- Providers: every embedder and LLM client against a mock HTTP server on
  localhost. The tests check the exact request (path, headers, JSON body)
  and the reply parsing, including Anthropic thinking blocks, refusals, and
  API error messages. No network or API keys needed.
- Protocol: request/response round-trip proptests, a garbage-input fuzz
  test, frame limits, pinned wire bytes, and an end-to-end server test with
  8 concurrent clients.
- CLI: runs the real `mvdb` binary for import, search, ask, sql (argument
  and stdin), docs, stats, and `serve` + `remote`.

### Known limits

- No file lock: two processes opening the same file at once are not
  detected.
- The server has no authentication and no TLS. It binds to localhost by
  default.
- PDF text extraction handles text PDFs, not scanned images (no OCR).
- Import is not one transaction (see "Crash safety" above).

## Testing strategy

- Tests are written before the code.
- Unit tests for each layer, plus `proptest` "model tests": run random
  operations against our structure and against a trivially correct model
  (`Vec`, `HashMap`, `BTreeMap`) and require identical results.
