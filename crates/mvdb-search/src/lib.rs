//! MiniVecDB search: BM25 full-text search, HNSW vector search, and
//! Reciprocal Rank Fusion to merge them.
//!
//! Why both: keyword search finds exact names and code identifiers but
//! misses synonyms; vector search finds meaning but can miss an exact
//! `read_page`. Hybrid search runs both and fuses the rankings.
//!
//! Storage (all in the same database file, all transactional):
//!
//! | root slot | tree | key → value |
//! |---|---|---|
//! | 9  | postings | `term 0x00 doc_id(be)` → term frequency `u32`, doc length `u32` |
//! | 10 | documents | `d doc_id` → length; `t doc_id term` → (); `s` → stats |
//! | 11 | vectors | `doc_id(be) chunk` → up to 256 `f32`s |
//!
//! The HNSW graph itself lives in memory and is rebuilt from the vectors
//! tree on open, so it can never disagree with committed data.

pub mod fusion;
pub mod hnsw;
pub mod tokenize;

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::RwLock;

use mvdb_storage::{Db, Error, TreeId, Txn};

pub use fusion::{rrf, RRF_K};
pub use hnsw::{Hnsw, Params};
pub use tokenize::tokenize;

/// Result alias (storage errors).
pub type Result<T> = std::result::Result<T, Error>;

/// Root slots used by the search index.
pub const POSTINGS_SLOT: usize = 9;
/// Documents tree slot.
pub const DOCS_SLOT: usize = 10;
/// Vectors tree slot.
pub const VECTORS_SLOT: usize = 11;

/// BM25 `k1`: how fast term frequency saturates.
pub const K1: f64 = 1.2;
/// BM25 `b`: how much long documents are penalized.
pub const B: f64 = 0.75;
const MAX_TERM: usize = 200;
const FLOATS_PER_CHUNK: usize = 256;

/// One hybrid search hit.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Document id.
    pub id: u64,
    /// Fused RRF score.
    pub score: f64,
    /// Rank in the BM25 list (1-based), if present.
    pub text_rank: Option<usize>,
    /// Rank in the vector list (1-based), if present.
    pub vector_rank: Option<usize>,
}

/// Full-text + vector index over documents identified by `u64` ids.
pub struct SearchIndex<'db> {
    db: &'db Db,
    postings: TreeId,
    docs: TreeId,
    vectors: TreeId,
    hnsw: RwLock<Option<Hnsw>>,
    params: Params,
}

impl std::fmt::Debug for SearchIndex<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex").finish_non_exhaustive()
    }
}

fn posting_key(term: &str, id: u64) -> Vec<u8> {
    let mut k = term.as_bytes().to_vec();
    k.push(0);
    k.extend_from_slice(&id.to_be_bytes());
    k
}

fn doc_key(id: u64) -> Vec<u8> {
    let mut k = b"d".to_vec();
    k.extend_from_slice(&id.to_be_bytes());
    k
}

fn doc_term_prefix(id: u64) -> Vec<u8> {
    let mut k = b"t".to_vec();
    k.extend_from_slice(&id.to_be_bytes());
    k
}

/// Exclusive upper bound for all keys starting with `prefix`.
fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut e = prefix.to_vec();
    while let Some(last) = e.pop() {
        if last < 0xFF {
            e.push(last + 1);
            return e;
        }
    }
    vec![0xFF; prefix.len() + 1]
}

fn scan_prefix(txn: &mut Txn, tree: TreeId, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = prefix_end(prefix);
    txn.range(tree, Bound::Included(prefix), Bound::Excluded(&end))
}

fn u64_at(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}

impl<'db> SearchIndex<'db> {
    /// Open the index stored in `db`, rebuilding the in-memory HNSW graph.
    pub fn open(db: &'db Db) -> Result<Self> {
        Self::open_with(db, Params::default())
    }

    /// Open with custom HNSW parameters.
    pub fn open_with(db: &'db Db, params: Params) -> Result<Self> {
        let me = Self {
            db,
            postings: db.tree(POSTINGS_SLOT)?,
            docs: db.tree(DOCS_SLOT)?,
            vectors: db.tree(VECTORS_SLOT)?,
            hnsw: RwLock::new(None),
            params,
        };
        me.rebuild_hnsw()?;
        Ok(me)
    }

    fn rebuild_hnsw(&self) -> Result<()> {
        let mut txn = self.db.begin();
        let mut vecs: BTreeMap<u64, Vec<f32>> = BTreeMap::new();
        let mut lo: Option<Vec<u8>> = None;
        loop {
            let b = lo
                .as_ref()
                .map_or(Bound::Unbounded, |k| Bound::Excluded(k.as_slice()));
            let (rows, next) = txn.range_batch(self.vectors, b, Bound::Unbounded, 1024)?;
            for (k, v) in rows {
                let id = u64::from_be_bytes(k[..8].try_into().unwrap());
                let e = vecs.entry(id).or_default();
                e.extend(
                    v.chunks_exact(4)
                        .map(|c| f32::from_le_bytes(c.try_into().unwrap())),
                );
            }
            match next {
                Some(k) => lo = Some(k),
                None => break,
            }
        }
        txn.commit()?;
        let mut h: Option<Hnsw> = None;
        for (id, v) in vecs {
            h.get_or_insert_with(|| Hnsw::new(v.len(), self.params))
                .insert(id, &v);
        }
        *self.hnsw.write().unwrap() = h;
        Ok(())
    }

    /// Run `f` in a transaction with wait-die retries.
    fn txn<T>(&self, f: impl Fn(&mut Txn<'db>) -> Result<T>) -> Result<T> {
        let mut ts = None;
        loop {
            let mut txn = match ts {
                None => self.db.begin(),
                Some(t) => self.db.begin_retry(t),
            };
            ts = Some(txn.ts());
            match f(&mut txn) {
                Ok(v) => {
                    txn.commit()?;
                    return Ok(v);
                }
                Err(Error::Conflict) => std::thread::yield_now(),
                Err(e) => return Err(e),
            }
        }
    }

    /// Add or replace a document's text and (optionally) its embedding,
    /// atomically.
    pub fn upsert(&self, id: u64, text: &str, vector: Option<&[f32]>) -> Result<()> {
        if let (Some(v), Some(h)) = (vector, self.hnsw.read().unwrap().as_ref()) {
            if v.len() != h.dim() {
                return Err(Error::Invalid(format!(
                    "vector has {} dimensions, index has {}",
                    v.len(),
                    h.dim()
                )));
            }
        }
        self.txn(|txn| {
            self.remove_text(txn, id)?;
            self.add_text(txn, id, text)?;
            self.remove_vector(txn, id)?;
            if let Some(v) = vector {
                for (i, chunk) in v.chunks(FLOATS_PER_CHUNK).enumerate() {
                    let mut k = id.to_be_bytes().to_vec();
                    k.push(i as u8);
                    let bytes: Vec<u8> = chunk.iter().flat_map(|f| f.to_le_bytes()).collect();
                    txn.put(self.vectors, &k, &bytes)?;
                }
            }
            Ok(())
        })?;
        // Committed: now update the in-memory graph.
        let mut h = self.hnsw.write().unwrap();
        match vector {
            Some(v) => h
                .get_or_insert_with(|| Hnsw::new(v.len(), self.params))
                .insert(id, v),
            None => {
                if let Some(h) = h.as_mut() {
                    h.remove(id);
                }
            }
        }
        Ok(())
    }

    /// Remove a document from both indexes.
    pub fn remove(&self, id: u64) -> Result<()> {
        self.txn(|txn| {
            self.remove_text(txn, id)?;
            self.remove_vector(txn, id)
        })?;
        if let Some(h) = self.hnsw.write().unwrap().as_mut() {
            h.remove(id);
        }
        Ok(())
    }

    fn stats(&self, txn: &mut Txn) -> Result<(u64, u64)> {
        Ok(match txn.get(self.docs, b"s")? {
            Some(v) => (u64_at(&v), u64_at(&v[8..])),
            None => (0, 0),
        })
    }

    fn set_stats(&self, txn: &mut Txn, n: u64, total: u64) -> Result<()> {
        let mut v = n.to_le_bytes().to_vec();
        v.extend_from_slice(&total.to_le_bytes());
        txn.put(self.docs, b"s", &v)
    }

    fn add_text(&self, txn: &mut Txn, id: u64, text: &str) -> Result<()> {
        let mut tf: HashMap<String, u32> = HashMap::new();
        let toks = tokenize(text);
        for mut t in toks.iter().cloned() {
            if t.len() > MAX_TERM {
                let mut cut = MAX_TERM;
                while !t.is_char_boundary(cut) {
                    cut -= 1;
                }
                t.truncate(cut);
            }
            *tf.entry(t).or_default() += 1;
        }
        // The document length is copied into every posting so a query never
        // has to look documents up one by one (that was 80% of query time).
        let dl = toks.len().min(u32::MAX as usize) as u32;
        for (term, n) in &tf {
            let mut v = n.to_le_bytes().to_vec();
            v.extend_from_slice(&dl.to_le_bytes());
            txn.put(self.postings, &posting_key(term, id), &v)?;
            let mut k = doc_term_prefix(id);
            k.extend_from_slice(term.as_bytes());
            txn.put(self.docs, &k, b"")?;
        }
        txn.put(self.docs, &doc_key(id), &(toks.len() as u64).to_le_bytes())?;
        let (n, total) = self.stats(txn)?;
        self.set_stats(txn, n + 1, total + toks.len() as u64)
    }

    fn remove_text(&self, txn: &mut Txn, id: u64) -> Result<()> {
        let Some(len) = txn.get(self.docs, &doc_key(id))? else {
            return Ok(());
        };
        let prefix = doc_term_prefix(id);
        for (k, _) in scan_prefix(txn, self.docs, &prefix)? {
            let term = std::str::from_utf8(&k[prefix.len()..]).unwrap_or_default();
            txn.delete(self.postings, &posting_key(term, id))?;
            txn.delete(self.docs, &k)?;
        }
        txn.delete(self.docs, &doc_key(id))?;
        let (n, total) = self.stats(txn)?;
        self.set_stats(txn, n.saturating_sub(1), total.saturating_sub(u64_at(&len)))
    }

    fn remove_vector(&self, txn: &mut Txn, id: u64) -> Result<()> {
        for (k, _) in scan_prefix(txn, self.vectors, &id.to_be_bytes())? {
            txn.delete(self.vectors, &k)?;
        }
        Ok(())
    }

    /// BM25 keyword search: `(doc id, score)` best first.
    pub fn search_text(&self, query: &str, k: usize) -> Result<Vec<(u64, f64)>> {
        let mut terms = tokenize(query);
        terms.sort();
        terms.dedup();
        self.txn(|txn| {
            let (n, total) = self.stats(txn)?;
            if n == 0 {
                return Ok(Vec::new());
            }
            let avgdl = total as f64 / n as f64;
            let mut scores: HashMap<u64, f64> = HashMap::new();
            for term in &terms {
                let mut prefix = term.as_bytes().to_vec();
                prefix.push(0);
                let postings = scan_prefix(txn, self.postings, &prefix)?;
                let df = postings.len() as f64;
                if df == 0.0 {
                    continue;
                }
                let idf = (1.0 + (n as f64 - df + 0.5) / (df + 0.5)).ln();
                for (key, v) in postings {
                    let id = u64::from_be_bytes(key[prefix.len()..].try_into().unwrap());
                    let tf = u32::from_le_bytes(v[..4].try_into().unwrap()) as f64;
                    let dl = u32::from_le_bytes(v[4..8].try_into().unwrap()) as f64;
                    let norm = tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * dl / avgdl));
                    *scores.entry(id).or_default() += idf * norm;
                }
            }
            let mut out: Vec<(u64, f64)> = scores.into_iter().collect();
            out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            out.truncate(k);
            Ok(out)
        })
    }

    /// Vector search: `(doc id, cosine similarity)` best first.
    pub fn search_vector(&self, query: &[f32], k: usize, ef: usize) -> Vec<(u64, f32)> {
        match self.hnsw.read().unwrap().as_ref() {
            Some(h) if h.dim() == query.len() => h.search(query, k, ef),
            _ => Vec::new(),
        }
    }

    /// Hybrid search: BM25 and vector search, each taking `depth` results,
    /// fused with RRF.
    pub fn search_hybrid(&self, query: &str, vector: Option<&[f32]>, k: usize) -> Result<Vec<Hit>> {
        let depth = (k * 4).max(20);
        let text: Vec<u64> = self
            .search_text(query, depth)?
            .into_iter()
            .map(|x| x.0)
            .collect();
        let vec: Vec<u64> = vector
            .map(|v| self.search_vector(v, depth, depth.max(64)))
            .unwrap_or_default()
            .into_iter()
            .map(|x| x.0)
            .collect();
        let rank = |list: &[u64], id: u64| list.iter().position(|&x| x == id).map(|p| p + 1);
        Ok(rrf(&[text.clone(), vec.clone()], RRF_K, k)
            .into_iter()
            .map(|(id, score)| Hit {
                id,
                score,
                text_rank: rank(&text, id),
                vector_rank: rank(&vec, id),
            })
            .collect())
    }

    /// Number of indexed documents (text side).
    pub fn len(&self) -> Result<u64> {
        self.txn(|txn| Ok(self.stats(txn)?.0))
    }

    /// True if no documents are indexed.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Number of vectors in the HNSW graph.
    pub fn vector_count(&self) -> usize {
        self.hnsw.read().unwrap().as_ref().map_or(0, |h| h.len())
    }
}
