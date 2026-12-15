//! Query latency of BM25 and HNSW search on 10k synthetic documents.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use mvdb_search::SearchIndex;
use mvdb_storage::{Db, Options};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

const N: u64 = 10_000;
const DIM: usize = 64;
const WORDS: [&str; 24] = [
    "buffer",
    "pool",
    "page",
    "tree",
    "leaf",
    "split",
    "merge",
    "log",
    "commit",
    "fsync",
    "lock",
    "query",
    "join",
    "hash",
    "index",
    "vector",
    "cosine",
    "token",
    "rank",
    "fusion",
    "read_page",
    "BufferPool",
    "checkpoint",
    "recovery",
];

fn bench(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("b.mvdb"), Options::default()).unwrap();
    let idx = SearchIndex::open(&db).unwrap();
    let mut rng = SmallRng::seed_from_u64(5);
    for id in 0..N {
        let text: Vec<&str> = (0..30)
            .map(|_| WORDS[rng.gen_range(0..WORDS.len())])
            .collect();
        let v: Vec<f32> = (0..DIM).map(|_| rng.gen::<f32>() - 0.5).collect();
        idx.upsert(id, &text.join(" "), Some(&v)).unwrap();
    }
    let q: Vec<f32> = (0..DIM).map(|_| rng.gen::<f32>() - 0.5).collect();
    let mut g = c.benchmark_group("search_10k");
    g.bench_function("bm25_two_terms", |b| {
        b.iter(|| black_box(idx.search_text("checkpoint read_page", 10).unwrap()))
    });
    g.bench_function("hnsw_k10_ef64", |b| {
        b.iter(|| black_box(idx.search_vector(&q, 10, 64)))
    });
    g.bench_function("hybrid_k10", |b| {
        b.iter(|| {
            black_box(
                idx.search_hybrid("checkpoint read_page", Some(&q), 10)
                    .unwrap(),
            )
        })
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
