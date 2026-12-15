"""Run hnswlib on the dataset written by `examples/recall.rs`.

    cargo run --release -p mvdb-search --example recall -- 20000 128 target/recall
    python3 bench/hnswlib_recall.py target/recall

Same parameters as MiniVecDB: cosine space, M=16, ef_construction=200,
single thread for both build and search.
"""
import sys
import time

import hnswlib
import numpy as np


def read_vecs(path, dtype):
    raw = np.fromfile(path, dtype=np.int32)
    dim = raw[0]
    rows = raw.reshape(-1, dim + 1)[:, 1:]
    return rows.view(dtype) if dtype == np.float32 else rows


def main():
    d = sys.argv[1] if len(sys.argv) > 1 else "target/recall"
    base = read_vecs(f"{d}/base.fvecs", np.float32)
    query = read_vecs(f"{d}/query.fvecs", np.float32)
    truth = read_vecs(f"{d}/truth.ivecs", np.int32)
    n, dim = base.shape
    k = truth.shape[1]

    index = hnswlib.Index(space="cosine", dim=dim)
    index.init_index(max_elements=n, M=16, ef_construction=200, random_seed=1)
    index.set_num_threads(1)
    t = time.perf_counter()
    index.add_items(base, np.arange(n))
    build = time.perf_counter() - t

    print(f"hnswlib {getattr(hnswlib, '__version__', '')}  n={n} dim={dim} M=16 ef_construction=200 (cosine)")
    print(f"build: {build:.2f} s  ({n / build:.0f} inserts/s)")
    print(f"| ef | recall@{k} | latency (us/query) | QPS |")
    print("|---|---|---|---|")
    for ef in [16, 32, 64, 128, 256]:
        index.set_ef(max(ef, k))
        t = time.perf_counter()
        hits = 0
        for q, tr in zip(query, truth):
            labels, _ = index.knn_query(q, k=k)
            hits += len(set(labels[0].tolist()) & set(tr.tolist()))
        us = (time.perf_counter() - t) * 1e6 / len(query)
        print(f"| {ef} | {hits / (len(query) * k):.4f} | {us:.1f} | {1e6 / us:.0f} |")


if __name__ == "__main__":
    main()
