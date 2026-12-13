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
- (Planned) Page 0 will become a header page: magic bytes, format version,
  root page of the B+ tree, free-list head.

### Pager

`Pager` is a trait with `read_page`, `write_page`, `allocate_page`,
`num_pages` and `sync`. It moves whole pages and knows nothing about their
contents.

- `FilePager` uses positional I/O (`pread`/`pwrite` via `FileExt`): one
  syscall per page, no shared seek cursor.
- `MemPager` keeps pages in a `Vec` and counts reads and writes. Tests use it
  to check exactly how much I/O the buffer pool did.
- (Planned) `MmapPager`, to compare against `FilePager`.

### Buffer pool

- A fixed number of **frames** (capacity), each holding one page plus a
  `dirty` flag.
- A `page_table: HashMap<PageId, FrameId>` says which frame holds which page.
- Access is through closures, `read_page(id, |page| ...)` and
  `write_page(id, |page| ...)`. The borrow ends when the closure returns, so
  a page cannot be evicted while in use. This replaces pin counts while we
  are single-threaded. Stage 2 adds pins and latches.
- Writes are lazy: a dirty page goes to disk only when it is evicted or on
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

## Testing strategy

- Tests are written before the code.
- Unit tests for each layer, plus `proptest` "model tests": run random
  operations against our structure and against a trivially correct model
  (`Vec`, `HashMap`, `BTreeMap`) and require identical results.
