//! MiniVecDB B+ tree vs SQLite, on the same key/value workload.
//!
//! Fairness notes (also in docs/design.md):
//! - SQLite uses a `WITHOUT ROWID` table, which is a B-tree keyed by `k`,
//!   the closest match to our tree.
//! - Durability is off on both sides: SQLite runs with `journal_mode=OFF`,
//!   `synchronous=OFF`, all inserts in one transaction; MiniVecDB has no WAL
//!   yet (Stage 2) and flushes once at the end.
//! - Both get roughly the same cache: 4096 pages of 4 KiB = 16 MiB.
//! - SQLite still parses nothing per call (prepared statements) but does run
//!   its bytecode VM per call, which we do not have. That is real overhead
//!   it pays for generality; we report it, not hide it.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use mvdb_storage::{meta, BTree, BufferPool, FilePager};
use rand::rngs::SmallRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rusqlite::{params, Connection};

const N: u64 = 100_000;
const CACHE_PAGES: usize = 4096;

fn keys() -> Vec<[u8; 8]> {
    let mut ks: Vec<[u8; 8]> = (0..N).map(|i| i.to_be_bytes()).collect();
    ks.shuffle(&mut SmallRng::seed_from_u64(1));
    ks
}

fn sqlite_open(path: &std::path::Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch(&format!(
        "PRAGMA page_size=4096; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         PRAGMA cache_size=-{};
         CREATE TABLE IF NOT EXISTS kv(k BLOB PRIMARY KEY, v BLOB) WITHOUT ROWID;",
        CACHE_PAGES * 4
    ))
    .unwrap();
    c
}

fn bench_insert(c: &mut Criterion) {
    let ks = keys();
    let val = [7u8; 32];
    let mut g = c.benchmark_group("insert_100k_random");
    g.sample_size(10);
    g.throughput(Throughput::Elements(N));

    g.bench_function("minivecdb", |b| {
        b.iter_batched(
            || tempfile::tempdir().unwrap(),
            |dir| {
                let mut pool = BufferPool::new(
                    FilePager::open(dir.path().join("a.mvdb")).unwrap(),
                    CACHE_PAGES,
                );
                meta::init(&mut pool).unwrap();
                let t = BTree::create(&mut pool).unwrap();
                for k in &ks {
                    t.insert(&mut pool, k, &val).unwrap();
                }
                pool.flush_all().unwrap();
                dir
            },
            BatchSize::PerIteration,
        )
    });

    g.bench_function("sqlite", |b| {
        b.iter_batched(
            || tempfile::tempdir().unwrap(),
            |dir| {
                let mut conn = sqlite_open(&dir.path().join("a.db"));
                let tx = conn.transaction().unwrap();
                {
                    let mut st = tx.prepare("INSERT INTO kv(k, v) VALUES (?1, ?2)").unwrap();
                    for k in &ks {
                        st.execute(params![&k[..], &val[..]]).unwrap();
                    }
                }
                tx.commit().unwrap();
                dir
            },
            BatchSize::PerIteration,
        )
    });
    g.finish();
}

fn bench_lookup(c: &mut Criterion) {
    let ks = keys();
    let val = [7u8; 32];
    let dir = tempfile::tempdir().unwrap();

    let mut pool = BufferPool::new(
        FilePager::open(dir.path().join("a.mvdb")).unwrap(),
        CACHE_PAGES,
    );
    meta::init(&mut pool).unwrap();
    let t = BTree::create(&mut pool).unwrap();
    for k in &ks {
        t.insert(&mut pool, k, &val).unwrap();
    }
    pool.flush_all().unwrap();

    let mut conn = sqlite_open(&dir.path().join("a.db"));
    {
        let tx = conn.transaction().unwrap();
        {
            let mut st = tx.prepare("INSERT INTO kv(k, v) VALUES (?1, ?2)").unwrap();
            for k in &ks {
                st.execute(params![&k[..], &val[..]]).unwrap();
            }
        }
        tx.commit().unwrap();
    }

    let mut g = c.benchmark_group("point_lookup_100k");
    let mut rng = SmallRng::seed_from_u64(9);
    g.bench_function("minivecdb", |b| {
        b.iter(|| {
            let k = rng.gen_range(0..N).to_be_bytes();
            black_box(t.get(&mut pool, &k).unwrap().unwrap())
        })
    });
    let mut st = conn
        .prepare_cached("SELECT v FROM kv WHERE k = ?1")
        .unwrap();
    g.bench_function("sqlite", |b| {
        b.iter(|| {
            let k = rng.gen_range(0..N).to_be_bytes();
            let v: Vec<u8> = st.query_row(params![&k[..]], |r| r.get(0)).unwrap();
            black_box(v)
        })
    });
    g.finish();
}

criterion_group!(benches, bench_insert, bench_lookup);
criterion_main!(benches);
