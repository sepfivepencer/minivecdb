//! Search index end-to-end tests.

use mvdb_search::SearchIndex;
use mvdb_storage::{Db, Options};

fn open(dir: &tempfile::TempDir) -> Db {
    Db::open(dir.path().join("s.mvdb"), Options::default()).unwrap()
}

const DOCS: [(u64, &str); 5] = [
    (1, "The buffer pool caches pages in memory and evicts with LRU."),
    (2, "read_page copies one page from disk into a frame."),
    (3, "A B+ tree keeps keys sorted; leaves are linked for range scans."),
    (4, "Write-ahead logging makes commits durable before data pages are written."),
    (5, "LRU LRU LRU: least recently used eviction, explained again and again in a long note about caching policies."),
];

#[test]
fn bm25_ranks_and_finds_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let idx = SearchIndex::open(&db).unwrap();
    for (id, t) in DOCS {
        idx.upsert(id, t, None).unwrap();
    }
    assert_eq!(idx.len().unwrap(), 5);
    // Exact code identifier.
    assert_eq!(idx.search_text("read_page", 3).unwrap()[0].0, 2);
    // A part of an identifier also matches.
    assert_eq!(idx.search_text("page frame", 3).unwrap()[0].0, 2);
    // Higher term frequency wins, but saturates and is length-normalized:
    // doc 5 says LRU three times, doc 1 once.
    let r = idx.search_text("lru", 5).unwrap();
    assert_eq!(r.iter().map(|x| x.0).collect::<Vec<_>>(), vec![5, 1]);
    // Rare terms weigh more (IDF): "durable" appears once.
    assert_eq!(idx.search_text("durable pages", 5).unwrap()[0].0, 4);
    assert!(idx.search_text("zebra", 5).unwrap().is_empty());
}

#[test]
fn upsert_replaces_and_remove_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let idx = SearchIndex::open(&db).unwrap();
    idx.upsert(1, "alpha beta", Some(&[1.0, 0.0])).unwrap();
    idx.upsert(1, "gamma delta", Some(&[0.0, 1.0])).unwrap();
    assert!(idx.search_text("alpha", 5).unwrap().is_empty());
    assert_eq!(idx.search_text("gamma", 5).unwrap()[0].0, 1);
    assert_eq!(idx.len().unwrap(), 1);
    assert_eq!(idx.search_vector(&[0.0, 1.0], 1, 10)[0].0, 1);
    idx.remove(1).unwrap();
    assert!(idx.search_text("gamma", 5).unwrap().is_empty());
    assert!(idx.search_vector(&[0.0, 1.0], 1, 10).is_empty());
    assert_eq!(idx.len().unwrap(), 0);
}

#[test]
fn hybrid_combines_keyword_and_meaning() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let idx = SearchIndex::open(&db).unwrap();
    // Toy 3-d "embeddings": axis 0 = caching, axis 1 = durability, axis 2 = trees.
    idx.upsert(1, "buffer pool eviction policy", Some(&[1.0, 0.1, 0.0]))
        .unwrap();
    idx.upsert(2, "fn read_page(id: PageId)", Some(&[0.6, 0.0, 0.4]))
        .unwrap();
    idx.upsert(3, "write-ahead log and fsync", Some(&[0.0, 1.0, 0.0]))
        .unwrap();
    idx.upsert(4, "keeping hot data in RAM", Some(&[0.95, 0.0, 0.05]))
        .unwrap();
    // "cache" appears in no document: keyword search alone finds nothing...
    assert!(idx.search_text("cache", 5).unwrap().is_empty());
    // ...but with a query embedding near the caching axis, hybrid finds 4 and 1
    // (doc 4 is the closer direction: cosine 0.999 vs 0.995).
    let hits = idx
        .search_hybrid("cache", Some(&[1.0, 0.0, 0.0]), 2)
        .unwrap();
    let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
    assert_eq!(ids, vec![4, 1]);
    assert!(hits[0].text_rank.is_none() && hits[0].vector_rank == Some(1));
    // An exact identifier with a vague vector: keyword side pulls doc 2 up.
    let hits = idx
        .search_hybrid("read_page", Some(&[1.0, 0.0, 0.0]), 3)
        .unwrap();
    assert_eq!(hits[0].id, 2, "{hits:?}");
    assert_eq!(hits[0].text_rank, Some(1));
}

#[test]
fn persists_and_rebuilds_hnsw_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let v = |i: u64| -> Vec<f32> { (0..300).map(|j| ((i * 31 + j) % 17) as f32 - 8.0).collect() };
    {
        let db = open(&dir);
        let idx = SearchIndex::open(&db).unwrap();
        for i in 0..50 {
            idx.upsert(i, &format!("note number {i}"), Some(&v(i)))
                .unwrap();
        }
        idx.remove(7).unwrap();
    }
    let db = open(&dir);
    let idx = SearchIndex::open(&db).unwrap();
    assert_eq!(idx.vector_count(), 49);
    assert_eq!(idx.search_vector(&v(12), 1, 32)[0].0, 12);
    assert!(idx.search_vector(&v(7), 3, 32).iter().all(|x| x.0 != 7));
    assert_eq!(idx.len().unwrap(), 49);
}

#[test]
fn rejects_wrong_dimension() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let idx = SearchIndex::open(&db).unwrap();
    idx.upsert(1, "a b", Some(&[1.0, 2.0, 3.0])).unwrap();
    assert!(idx.upsert(2, "c d", Some(&[1.0, 2.0])).is_err());
}
