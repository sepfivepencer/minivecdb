//! pread vs mmap, at the pager level and through the B+ tree.
//!
//! The data file is created once and is warm in the OS page cache, so this
//! measures the CPU cost of each access path (syscall + copy vs page-table
//! lookup + copy), not disk speed. See docs/design.md for how to run a
//! cold-cache variant.

use std::hint::black_box;
use std::path::Path;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use mvdb_storage::{meta, BTree, BufferPool, FilePager, MmapPager, Pager, PAGE_SIZE};
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

const FILE_PAGES: u32 = 16 * 1024; // 64 MiB

fn make_file(path: &Path) {
    let mut p = FilePager::open(path).unwrap();
    for i in 0..FILE_PAGES {
        let id = p.allocate_page().unwrap();
        p.write_page(id, &[i as u8; PAGE_SIZE]).unwrap();
    }
    p.sync().unwrap();
}

fn random_reads<P: Pager>(pager: &mut P, ids: &[u32], buf: &mut [u8; PAGE_SIZE]) {
    for &id in ids {
        pager.read_page(id, buf).unwrap();
        black_box(buf[0]);
    }
}

fn bench_pager(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bench.mvdb");
    make_file(&path);

    let mut rng = SmallRng::seed_from_u64(42);
    let ids: Vec<u32> = (0..1024).map(|_| rng.gen_range(0..FILE_PAGES)).collect();
    let seq: Vec<u32> = (0..1024).collect();
    let mut buf = [0u8; PAGE_SIZE];

    let mut g = c.benchmark_group("pager_read_4k");
    g.throughput(Throughput::Bytes((ids.len() * PAGE_SIZE) as u64));
    for (name, pattern) in [("random", &ids), ("sequential", &seq)] {
        let mut fp = FilePager::open(&path).unwrap();
        g.bench_with_input(BenchmarkId::new("pread", name), pattern, |b, ids| {
            b.iter(|| random_reads(&mut fp, ids, &mut buf))
        });
        let mut mp = MmapPager::open(&path).unwrap();
        g.bench_with_input(BenchmarkId::new("mmap", name), pattern, |b, ids| {
            b.iter(|| random_reads(&mut mp, ids, &mut buf))
        });
    }
    g.finish();

    let mut g = c.benchmark_group("pager_write_4k_random");
    g.throughput(Throughput::Bytes((ids.len() * PAGE_SIZE) as u64));
    let page = [9u8; PAGE_SIZE];
    let mut fp = FilePager::open(&path).unwrap();
    g.bench_function("pwrite", |b| {
        b.iter(|| {
            for &id in &ids {
                fp.write_page(id, &page).unwrap();
            }
        })
    });
    let mut mp = MmapPager::open(&path).unwrap();
    g.bench_function("mmap", |b| {
        b.iter(|| {
            for &id in &ids {
                mp.write_page(id, &page).unwrap();
            }
        })
    });
    g.finish();
}

/// Point lookups through a buffer pool that is much smaller than the tree,
/// so most lookups miss the pool and hit the pager.
fn bench_btree_lookup<P: Pager>(c: &mut Criterion, name: &str, open: impl Fn(&Path) -> P) {
    const N: u64 = 200_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tree.mvdb");
    let root = {
        let mut pool = BufferPool::new(open(&path), 4096);
        meta::init(&mut pool).unwrap();
        let t = BTree::create(&mut pool).unwrap();
        for i in 0..N {
            t.insert(&mut pool, &(i * 2654435761 % N).to_be_bytes(), &[1u8; 32])
                .unwrap();
        }
        pool.flush_all().unwrap();
        t.root()
    };
    let mut pool = BufferPool::new(open(&path), 64);
    let t = BTree::open(root);
    let mut rng = SmallRng::seed_from_u64(7);
    c.bench_function(&format!("btree_get_small_pool/{name}"), |b| {
        b.iter(|| {
            let k = rng.gen_range(0..N).to_be_bytes();
            black_box(t.get(&mut pool, &k).unwrap())
        })
    });
}

fn bench_btree(c: &mut Criterion) {
    bench_btree_lookup(c, "pread", |p| FilePager::open(p).unwrap());
    bench_btree_lookup(c, "mmap", |p| MmapPager::open(p).unwrap());
}

criterion_group!(benches, bench_pager, bench_btree);
criterion_main!(benches);
