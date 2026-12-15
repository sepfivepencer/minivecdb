//! HNSW: Hierarchical Navigable Small World graphs (Malkov & Yashunin,
//! TPAMI 2018), for approximate nearest-neighbour search.
//!
//! Idea in short: every vector is a node in a graph whose edges connect
//! close vectors. A search starts somewhere and greedily walks to whichever
//! neighbour is closer to the query. To make the walk short, nodes also live
//! on sparser upper layers (like a skip list): the search starts at the top,
//! where long edges cross the space quickly, then drops a layer at a time,
//! finishing with a wider beam search (`ef` candidates) on layer 0.
//!
//! Similarity is cosine: vectors are normalized on insert, so cosine
//! similarity is a dot product and distance is `1 - dot`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

/// Tuning parameters.
#[derive(Debug, Clone, Copy)]
pub struct Params {
    /// Max neighbours per node on layers above 0.
    pub m: usize,
    /// Max neighbours on layer 0 (usually `2 * m`).
    pub m0: usize,
    /// Beam width while building.
    pub ef_construction: usize,
    /// RNG seed (level assignment), for reproducible graphs.
    pub seed: u64,
    /// Below this many vectors, skip the graph and scan all vectors
    /// exactly ("flat" search). The graph is built once the collection
    /// reaches this size. Scanning a few thousand vectors takes about a
    /// millisecond, while building the graph on every open of a small
    /// collection costs seconds. `0` = always use the graph.
    pub flat_below: usize,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            m: 16,
            m0: 32,
            ef_construction: 200,
            seed: 0x9E37_79B9,
            flat_below: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct Node {
    id: u64,
    /// `links[l]` = neighbours on layer `l`.
    links: Vec<Vec<u32>>,
    deleted: bool,
}

/// An HNSW index held in memory.
#[derive(Debug, Clone)]
pub struct Hnsw {
    dim: usize,
    p: Params,
    ml: f64,
    nodes: Vec<Node>,
    /// All vectors back to back (`dim` floats per node): one contiguous
    /// block is much friendlier to the CPU cache than a `Vec` per node.
    data: Vec<f32>,
    by_id: HashMap<u64, u32>,
    entry: Option<u32>,
    rng: u64,
    live: usize,
    /// Nodes `0..linked` are in the graph; the rest are only in `data`
    /// (flat mode).
    linked: usize,
}

/// (distance, node) ordered by distance.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cand(f32, u32);

impl Eq for Cand {}

impl Ord for Cand {
    fn cmp(&self, o: &Self) -> Ordering {
        self.0.total_cmp(&o.0).then(self.1.cmp(&o.1))
    }
}

impl PartialOrd for Cand {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Normalize to unit length (zero vectors stay zero).
pub fn normalize(v: &[f32]) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n == 0.0 {
        v.to_vec()
    } else {
        v.iter().map(|x| x / n).collect()
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Eight independent accumulators over fixed-size chunks: no bounds
    // checks in the loop, and the compiler turns it into SIMD.
    let mut s = [0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let (ra, rb) = (ca.remainder(), cb.remainder());
    for (x, y) in ca.zip(cb) {
        for i in 0..8 {
            s[i] += x[i] * y[i];
        }
    }
    let mut t: f32 = s.iter().sum();
    for (x, y) in ra.iter().zip(rb) {
        t += x * y;
    }
    t
}

impl Hnsw {
    /// Empty index for `dim`-dimensional vectors.
    pub fn new(dim: usize, p: Params) -> Self {
        Self {
            dim,
            p,
            ml: 1.0 / (p.m as f64).ln(),
            nodes: Vec::new(),
            data: Vec::new(),
            by_id: HashMap::new(),
            entry: None,
            rng: p.seed | 1,
            live: 0,
            linked: 0,
        }
    }

    /// Vector dimension.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Number of live (not deleted) vectors.
    pub fn len(&self) -> usize {
        self.live
    }

    /// True if there are no live vectors.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    fn vec(&self, n: u32) -> &[f32] {
        let i = n as usize * self.dim;
        &self.data[i..i + self.dim]
    }

    fn dist(&self, q: &[f32], n: u32) -> f32 {
        1.0 - dot(q, self.vec(n))
    }

    fn random_level(&mut self) -> usize {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let u = ((self.rng >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
        (-u.ln() * self.ml).floor() as usize
    }

    /// Beam search on one layer. Returns up to `ef` nearest, closest first.
    fn search_layer(&self, q: &[f32], entry: &[u32], ef: usize, layer: usize) -> Vec<Cand> {
        // A bitset is far cheaper than a HashSet here: no hashing, one
        // small allocation per search.
        let mut visited = vec![0u64; self.nodes.len().div_ceil(64)];
        let mut visit = |n: u32| {
            let (w, b) = ((n / 64) as usize, n % 64);
            let fresh = visited[w] & (1 << b) == 0;
            visited[w] |= 1 << b;
            fresh
        };
        for &e in entry {
            visit(e);
        }
        // `todo`: min-heap of candidates to expand; `best`: max-heap of results.
        let mut todo: BinaryHeap<std::cmp::Reverse<Cand>> = BinaryHeap::new();
        let mut best: BinaryHeap<Cand> = BinaryHeap::new();
        for &e in entry {
            let c = Cand(self.dist(q, e), e);
            todo.push(std::cmp::Reverse(c));
            best.push(c);
        }
        while let Some(std::cmp::Reverse(c)) = todo.pop() {
            if best.len() >= ef && c.0 > best.peek().unwrap().0 {
                break; // nothing left can improve the result set
            }
            for &n in &self.nodes[c.1 as usize].links[layer] {
                if !visit(n) {
                    continue;
                }
                let d = self.dist(q, n);
                if best.len() < ef || d < best.peek().unwrap().0 {
                    todo.push(std::cmp::Reverse(Cand(d, n)));
                    best.push(Cand(d, n));
                    if best.len() > ef {
                        best.pop();
                    }
                }
            }
        }
        let mut v = best.into_vec();
        v.sort();
        v
    }

    /// The neighbour-selection heuristic (paper, Algorithm 4): keep a
    /// candidate only if it is closer to the new node than to every
    /// neighbour already kept. This spreads edges in different directions,
    /// which keeps clustered data navigable.
    fn select(&self, cands: &[Cand], m: usize) -> Vec<u32> {
        let mut kept: Vec<Cand> = Vec::with_capacity(m);
        let mut skipped = Vec::new();
        for &c in cands {
            if kept.len() >= m {
                break;
            }
            let v = self.vec(c.1);
            if kept.iter().all(|k| 1.0 - dot(v, self.vec(k.1)) > c.0) {
                kept.push(c);
            } else {
                skipped.push(c);
            }
        }
        // Fill up with the closest skipped ones ("keepPrunedConnections").
        for c in skipped {
            if kept.len() >= m {
                break;
            }
            kept.push(c);
        }
        kept.into_iter().map(|c| c.1).collect()
    }

    /// Insert (or replace) vector `id`.
    pub fn insert(&mut self, id: u64, v: &[f32]) {
        assert_eq!(v.len(), self.dim, "vector dimension mismatch");
        if let Some(&old) = self.by_id.get(&id) {
            if !self.nodes[old as usize].deleted {
                self.nodes[old as usize].deleted = true;
                self.live -= 1;
            }
        }
        let q = normalize(v);
        let level = self.random_level();
        let me = self.nodes.len() as u32;
        self.data.extend_from_slice(&q);
        self.nodes.push(Node {
            id,
            links: vec![Vec::new(); level + 1],
            deleted: false,
        });
        self.by_id.insert(id, me);
        self.live += 1;
        if self.uses_graph() || self.nodes.len() >= self.p.flat_below {
            // Link this node, plus any left unlinked while in flat mode.
            while self.linked < self.nodes.len() {
                self.link(self.linked as u32);
                self.linked += 1;
            }
        }
    }

    /// True once the graph is built (always, with `flat_below == 0`).
    pub fn uses_graph(&self) -> bool {
        self.linked > 0
    }

    /// Connect node `me` (already in `nodes` and `data`) into the graph.
    fn link(&mut self, me: u32) {
        let level = self.nodes[me as usize].links.len() - 1;
        let q = self.vec(me).to_vec();
        let Some(entry) = self.entry else {
            self.entry = Some(me);
            return;
        };
        let top = self.nodes[entry as usize].links.len() - 1;
        let mut ep = vec![entry];
        // Greedy descent through layers above the new node's level.
        for l in (level + 1..=top).rev() {
            ep = vec![self.search_layer(&q, &ep, 1, l)[0].1];
        }
        for l in (0..=level.min(top)).rev() {
            let cands = self.search_layer(&q, &ep, self.p.ef_construction, l);
            let m = if l == 0 { self.p.m0 } else { self.p.m };
            let neigh = self.select(&cands, m);
            self.nodes[me as usize].links[l] = neigh.clone();
            // Add reverse edges, pruning neighbours that got too many.
            for &n in &neigh {
                let links = &mut self.nodes[n as usize].links[l];
                links.push(me);
                if links.len() > m {
                    let nv = self.vec(n);
                    let mut cs: Vec<Cand> = self.nodes[n as usize].links[l]
                        .iter()
                        .map(|&x| Cand(1.0 - dot(nv, self.vec(x)), x))
                        .collect();
                    cs.sort();
                    let pruned = self.select(&cs, m);
                    self.nodes[n as usize].links[l] = pruned;
                }
            }
            ep = cands.into_iter().map(|c| c.1).collect();
        }
        if level > top {
            self.entry = Some(me);
        }
    }

    /// Mark `id` as deleted. It stays in the graph as a stepping stone but
    /// is never returned.
    pub fn remove(&mut self, id: u64) -> bool {
        match self.by_id.remove(&id) {
            Some(n) if !self.nodes[n as usize].deleted => {
                self.nodes[n as usize].deleted = true;
                self.live -= 1;
                true
            }
            _ => false,
        }
    }

    /// The `k` most similar live vectors to `q`, as `(id, cosine similarity)`
    /// best first. `ef` (≥ k) trades speed for recall.
    pub fn search(&self, q: &[f32], k: usize, ef: usize) -> Vec<(u64, f32)> {
        assert_eq!(q.len(), self.dim, "query dimension mismatch");
        if !self.uses_graph() {
            return self.brute_force(q, k);
        }
        let Some(entry) = self.entry else {
            return Vec::new();
        };
        let q = normalize(q);
        let top = self.nodes[entry as usize].links.len() - 1;
        let mut ep = vec![entry];
        for l in (1..=top).rev() {
            ep = vec![self.search_layer(&q, &ep, 1, l)[0].1];
        }
        // Widen the beam a little to make room for deleted nodes.
        let ef = ef.max(k) + (self.nodes.len() - self.live).min(ef);
        self.search_layer(&q, &ep, ef, 0)
            .into_iter()
            .filter(|c| !self.nodes[c.1 as usize].deleted)
            .take(k)
            .map(|c| (self.nodes[c.1 as usize].id, 1.0 - c.0))
            .collect()
    }

    /// Exact top-`k` by scanning everything (flat search, and the ground
    /// truth for recall measurement).
    pub fn brute_force(&self, q: &[f32], k: usize) -> Vec<(u64, f32)> {
        let q = normalize(q);
        let mut all: Vec<(u64, f32)> = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !n.deleted)
            .map(|(i, n)| (n.id, dot(&q, self.vec(i as u32))))
            .collect();
        all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        all.truncate(k);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn rand_vecs(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut s = seed | 1;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        (0..n).map(|_| (0..dim).map(|_| next()).collect()).collect()
    }

    fn recall(h: &Hnsw, queries: &[Vec<f32>], k: usize, ef: usize) -> f64 {
        let mut hit = 0;
        for q in queries {
            let truth: HashSet<u64> = h.brute_force(q, k).into_iter().map(|x| x.0).collect();
            hit += h
                .search(q, k, ef)
                .iter()
                .filter(|x| truth.contains(&x.0))
                .count();
        }
        hit as f64 / (queries.len() * k) as f64
    }

    #[test]
    fn finds_exact_match_and_high_recall() {
        let data = rand_vecs(3000, 32, 7);
        let mut h = Hnsw::new(32, Params::default());
        for (i, v) in data.iter().enumerate() {
            h.insert(i as u64, v);
        }
        assert_eq!(h.len(), 3000);
        // A stored vector is its own nearest neighbour.
        let r = h.search(&data[1234], 1, 50);
        assert_eq!(r[0].0, 1234);
        assert!((r[0].1 - 1.0).abs() < 1e-4);
        let queries = rand_vecs(100, 32, 99);
        let rc = recall(&h, &queries, 10, 100);
        assert!(rc > 0.95, "recall@10 = {rc}");
    }

    #[test]
    fn delete_and_replace() {
        let data = rand_vecs(500, 8, 3);
        let mut h = Hnsw::new(8, Params::default());
        for (i, v) in data.iter().enumerate() {
            h.insert(i as u64, v);
        }
        assert!(h.remove(10));
        assert!(!h.remove(10));
        assert!(h.search(&data[10], 5, 50).iter().all(|x| x.0 != 10));
        // Replace id 20 with id 30's vector: searching 30's vector finds both.
        h.insert(20, &data[30]);
        let ids: Vec<u64> = h.search(&data[30], 2, 50).iter().map(|x| x.0).collect();
        assert!(ids.contains(&20) && ids.contains(&30), "{ids:?}");
        assert_eq!(h.len(), 499);
    }

    #[test]
    fn flat_mode_is_exact_then_builds_the_graph() {
        let data = rand_vecs(600, 16, 5);
        let p = Params {
            flat_below: 500,
            ..Params::default()
        };
        let mut h = Hnsw::new(16, p);
        for (i, v) in data.iter().take(499).enumerate() {
            h.insert(i as u64, v);
        }
        assert!(!h.uses_graph());
        h.remove(3);
        for q in data.iter().take(20) {
            assert_eq!(h.search(q, 10, 10), h.brute_force(q, 10));
        }
        for (i, v) in data.iter().enumerate().skip(499) {
            h.insert(i as u64, v);
        }
        assert!(h.uses_graph());
        assert!(recall(&h, &data[..50], 10, 64) > 0.95);
        assert!(h.search(&data[3], 5, 32).iter().all(|(id, _)| *id != 3));
    }

    #[test]
    fn empty_and_tiny() {
        let mut h = Hnsw::new(3, Params::default());
        assert!(h.search(&[1.0, 0.0, 0.0], 3, 10).is_empty());
        h.insert(1, &[1.0, 0.0, 0.0]);
        h.insert(2, &[0.0, 1.0, 0.0]);
        let r = h.search(&[0.9, 0.1, 0.0], 5, 10);
        assert_eq!(r.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2]);
    }
}
