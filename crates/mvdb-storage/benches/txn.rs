//! Durable commit latency: one small write per transaction, WAL fsync on
//! every commit. Dominated by the device's fsync latency.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use mvdb_storage::{Db, Options};

fn bench_commit(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("b.mvdb"), Options::default()).unwrap();
    let t = db.tree(0).unwrap();
    let mut i = 0u64;
    let mut g = c.benchmark_group("txn");
    g.bench_function("commit_one_put_durable", |b| {
        b.iter(|| {
            i += 1;
            let mut tx = db.begin();
            tx.put(t, &(i % 10_000).to_be_bytes(), &[1u8; 32]).unwrap();
            tx.commit().unwrap();
        })
    });
    g.bench_function("read_only_get", |b| {
        b.iter(|| {
            i += 1;
            let mut tx = db.begin();
            black_box(tx.get(t, &(i % 10_000).to_be_bytes()).unwrap())
        })
    });
    g.finish();
}

criterion_group!(benches, bench_commit);
criterion_main!(benches);
