//! recall@k and latency of the HNSW index, against exact brute force.
//!
//! Writes the dataset, queries and ground truth as `.fvecs`/`.ivecs` files
//! so `bench/hnswlib_recall.py` can run hnswlib on exactly the same data.
//!
//! `cargo run --release -p mvdb-search --example recall -- [n] [dim] [out_dir] [noise]`

use std::io::Write;
use std::time::Instant;

use mvdb_search::{Hnsw, Params};

fn gen(n: usize, dim: usize, seed: u64, centers: &[Vec<f32>], noise: f32) -> Vec<Vec<f32>> {
    // Clustered Gaussian data: closer to real embeddings than uniform noise.
    let mut s = seed | 1;
    let mut u = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    };
    let mut gauss = move || {
        let (a, b) = (u(), u());
        ((-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()) as f32
    };
    (0..n)
        .map(|i| {
            let c = &centers[i % centers.len()];
            (0..dim).map(|d| c[d] + noise * gauss()).collect()
        })
        .collect()
}

fn write_fvecs(path: &std::path::Path, data: &[Vec<f32>]) {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    for v in data {
        f.write_all(&(v.len() as i32).to_le_bytes()).unwrap();
        for x in v {
            f.write_all(&x.to_le_bytes()).unwrap();
        }
    }
}

fn write_ivecs(path: &std::path::Path, data: &[Vec<u64>]) {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    for v in data {
        f.write_all(&(v.len() as i32).to_le_bytes()).unwrap();
        for x in v {
            f.write_all(&(*x as i32).to_le_bytes()).unwrap();
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let dim: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(128);
    let out = std::path::PathBuf::from(args.get(3).cloned().unwrap_or("target/recall".into()));
    std::fs::create_dir_all(&out).unwrap();
    let noise: f32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let k = 10;

    // Noise larger than the spread of the centers gives heavily overlapping
    // clusters: a hard case (well-separated blobs give recall 1.0 for all).
    let centers = gen(64, dim, 1, &[vec![0.0; dim]], 1.0);
    let data = gen(n, dim, 2, &centers, noise);
    let queries = gen(500, dim, 3, &centers, noise);

    let t = Instant::now();
    let mut h = Hnsw::new(dim, Params::default());
    for (i, v) in data.iter().enumerate() {
        h.insert(i as u64, v);
    }
    let build = t.elapsed().as_secs_f64();

    let truth: Vec<Vec<u64>> = queries
        .iter()
        .map(|q| h.brute_force(q, k).into_iter().map(|x| x.0).collect())
        .collect();
    let t = Instant::now();
    for q in &queries {
        std::hint::black_box(h.brute_force(q, k));
    }
    let brute_us = t.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;

    write_fvecs(&out.join("base.fvecs"), &data);
    write_fvecs(&out.join("query.fvecs"), &queries);
    write_ivecs(&out.join("truth.ivecs"), &truth);

    println!("MiniVecDB HNSW  n={n} dim={dim} noise={noise} M=16 ef_construction=200 (cosine)");
    println!("build: {build:.2} s  ({:.0} inserts/s)", n as f64 / build);
    println!("brute force: {brute_us:.0} us/query");
    println!("| ef | recall@{k} | latency (us/query) | QPS |");
    println!("|---|---|---|---|");
    for ef in [16, 32, 64, 128, 256] {
        let t = Instant::now();
        let mut hits = 0;
        for (q, tr) in queries.iter().zip(&truth) {
            let r = h.search(q, k, ef);
            hits += r.iter().filter(|x| tr.contains(&x.0)).count();
        }
        let us = t.elapsed().as_secs_f64() * 1e6 / queries.len() as f64;
        println!(
            "| {ef} | {:.4} | {us:.1} | {:.0} |",
            hits as f64 / (queries.len() * k) as f64,
            1e6 / us
        );
    }
}
