//! Reciprocal Rank Fusion (Cormack, Clarke, Büttcher, SIGIR 2009).
//!
//! Each input is a ranked list of document ids (best first). A document's
//! fused score is `Σ 1 / (k + rank)` over the lists it appears in, with
//! ranks starting at 1. Only ranks are used, never raw scores, so BM25
//! scores (unbounded) and cosine similarities (−1..1) can be merged without
//! any calibration. `k = 60` is the value from the paper.

use std::collections::HashMap;

/// Default `k`.
pub const RRF_K: f64 = 60.0;

/// Fuse ranked lists; returns `(doc id, fused score)` best first. Ties are
/// broken by smaller id so results are deterministic.
pub fn rrf(lists: &[Vec<u64>], k: f64, limit: usize) -> Vec<(u64, f64)> {
    let mut score: HashMap<u64, f64> = HashMap::new();
    for list in lists {
        for (i, &doc) in list.iter().enumerate() {
            *score.entry(doc).or_default() += 1.0 / (k + (i + 1) as f64);
        }
    }
    let mut out: Vec<(u64, f64)> = score.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agreement_beats_single_first_place() {
        // Doc 2 is 2nd in both lists; doc 1 and doc 3 are each 1st in one
        // list only and missing from the other.
        let fused = rrf(&[vec![1, 2], vec![3, 2]], RRF_K, 10);
        assert_eq!(fused[0].0, 2);
        assert!((fused[0].1 - 2.0 / 62.0).abs() < 1e-12);
        assert_eq!(fused[1].0, 1, "ties broken by id");
        assert_eq!(fused[2].0, 3);
    }

    #[test]
    fn single_list_keeps_order_and_limit() {
        let fused = rrf(&[vec![9, 4, 7]], RRF_K, 2);
        assert_eq!(fused.iter().map(|x| x.0).collect::<Vec<_>>(), vec![9, 4]);
        assert!(rrf(&[], RRF_K, 5).is_empty());
    }
}
