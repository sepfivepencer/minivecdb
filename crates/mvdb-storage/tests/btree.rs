//! B+ tree tests. Written before the implementation.

use std::collections::BTreeMap;
use std::ops::Bound;

use mvdb_storage::{meta, BTree, BufferPool, FilePager, MemPager, MAX_KEY_LEN, MAX_VALUE_LEN};
use proptest::prelude::*;

fn setup(capacity: usize) -> (BufferPool<MemPager>, BTree) {
    let mut pool = BufferPool::new(MemPager::new(), capacity);
    meta::init(&mut pool).unwrap();
    let tree = BTree::create(&mut pool).unwrap();
    (pool, tree)
}

fn k(i: u32) -> Vec<u8> {
    // Big-endian so byte order == numeric order.
    i.to_be_bytes().to_vec()
}

fn collect(
    tree: &BTree,
    pool: &mut BufferPool<MemPager>,
    lo: Bound<&[u8]>,
    hi: Bound<&[u8]>,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    tree.range(pool, lo, hi)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn empty_tree() {
    let (mut pool, t) = setup(8);
    assert_eq!(t.get(&mut pool, b"x").unwrap(), None);
    assert!(collect(&t, &mut pool, Bound::Unbounded, Bound::Unbounded).is_empty());
    t.check(&mut pool).unwrap();
}

#[test]
fn insert_get_overwrite() {
    let (mut pool, t) = setup(8);
    assert_eq!(t.insert(&mut pool, b"a", b"1").unwrap(), None);
    assert_eq!(t.insert(&mut pool, b"b", b"2").unwrap(), None);
    assert_eq!(
        t.insert(&mut pool, b"a", b"3").unwrap(),
        Some(b"1".to_vec())
    );
    assert_eq!(t.get(&mut pool, b"a").unwrap(), Some(b"3".to_vec()));
    assert_eq!(t.get(&mut pool, b"b").unwrap(), Some(b"2".to_vec()));
    assert_eq!(t.get(&mut pool, b"c").unwrap(), None);
}

#[test]
fn many_inserts_split_and_stay_sorted() {
    let (mut pool, t) = setup(16);
    // Insert in a scrambled order.
    let n = 5000u32;
    for i in 0..n {
        let j = (i * 7919) % n;
        t.insert(&mut pool, &k(j), &[j as u8; 20]).unwrap();
    }
    t.check(&mut pool).unwrap();
    assert!(t.height(&mut pool).unwrap() >= 2, "5000 entries must split");
    for i in 0..n {
        assert_eq!(t.get(&mut pool, &k(i)).unwrap(), Some(vec![i as u8; 20]));
    }
    let all = collect(&t, &mut pool, Bound::Unbounded, Bound::Unbounded);
    assert_eq!(all.len(), n as usize);
    assert!(all.windows(2).all(|w| w[0].0 < w[1].0));
}

#[test]
fn root_page_id_never_changes() {
    let (mut pool, t) = setup(16);
    let root = t.root();
    for i in 0..3000 {
        t.insert(&mut pool, &k(i), b"v").unwrap();
    }
    for i in 0..3000 {
        t.delete(&mut pool, &k(i)).unwrap();
    }
    assert_eq!(t.root(), root);
    let reopened = BTree::open(root);
    assert_eq!(reopened.get(&mut pool, &k(1)).unwrap(), None);
}

#[test]
fn range_bounds() {
    let (mut pool, t) = setup(16);
    for i in 0..1000 {
        t.insert(&mut pool, &k(i * 2), &k(i)).unwrap(); // even keys only
    }
    let r = collect(
        &t,
        &mut pool,
        Bound::Included(&k(10)),
        Bound::Excluded(&k(20)),
    );
    let keys: Vec<_> = r.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(keys, vec![k(10), k(12), k(14), k(16), k(18)]);

    let r = collect(
        &t,
        &mut pool,
        Bound::Excluded(&k(10)),
        Bound::Included(&k(15)),
    );
    let keys: Vec<_> = r.iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(keys, vec![k(12), k(14)]);

    // Start between keys, and a range past the end.
    let r = collect(&t, &mut pool, Bound::Included(&k(1997)), Bound::Unbounded);
    assert_eq!(r.len(), 1);
    assert!(collect(&t, &mut pool, Bound::Included(&k(5000)), Bound::Unbounded).is_empty());
}

#[test]
fn delete_everything_shrinks_and_frees_pages() {
    let (mut pool, t) = setup(32);
    for i in 0..4000 {
        t.insert(&mut pool, &k(i), &[1u8; 50]).unwrap();
    }
    let pages_full = pool.num_pages();
    for i in 0..4000 {
        assert_eq!(t.delete(&mut pool, &k(i)).unwrap(), Some(vec![1u8; 50]));
        if i % 500 == 0 {
            t.check(&mut pool).unwrap();
        }
    }
    assert_eq!(t.delete(&mut pool, &k(0)).unwrap(), None);
    assert_eq!(
        t.height(&mut pool).unwrap(),
        1,
        "tree collapses back to a single leaf"
    );
    t.check(&mut pool).unwrap();
    // Re-inserting must reuse freed pages instead of growing the file.
    for i in 0..4000 {
        t.insert(&mut pool, &k(i), &[1u8; 50]).unwrap();
    }
    assert!(pool.num_pages() <= pages_full + 1);
}

#[test]
fn max_size_entries() {
    let (mut pool, t) = setup(16);
    for i in 0..200u32 {
        let mut key = vec![b'k'; MAX_KEY_LEN];
        key[..4].copy_from_slice(&i.to_be_bytes());
        t.insert(&mut pool, &key, &vec![i as u8; MAX_VALUE_LEN])
            .unwrap();
    }
    t.check(&mut pool).unwrap();
    for i in (0..200u32).step_by(2) {
        let mut key = vec![b'k'; MAX_KEY_LEN];
        key[..4].copy_from_slice(&i.to_be_bytes());
        t.delete(&mut pool, &key).unwrap();
    }
    t.check(&mut pool).unwrap();
}

#[test]
fn oversized_entries_are_rejected() {
    let (mut pool, t) = setup(8);
    assert!(t
        .insert(&mut pool, &vec![0; MAX_KEY_LEN + 1], b"v")
        .is_err());
    assert!(t
        .insert(&mut pool, b"k", &vec![0; MAX_VALUE_LEN + 1])
        .is_err());
    assert!(
        t.insert(&mut pool, b"", b"v").is_err(),
        "empty keys are not allowed"
    );
}

#[test]
fn two_trees_share_one_file() {
    let (mut pool, a) = setup(16);
    let b = BTree::create(&mut pool).unwrap();
    for i in 0..2000 {
        a.insert(&mut pool, &k(i), b"a").unwrap();
        b.insert(&mut pool, &k(i), b"b").unwrap();
    }
    assert_eq!(a.get(&mut pool, &k(7)).unwrap(), Some(b"a".to_vec()));
    assert_eq!(b.get(&mut pool, &k(7)).unwrap(), Some(b"b".to_vec()));
    a.check(&mut pool).unwrap();
    b.check(&mut pool).unwrap();
}

#[test]
fn persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mvdb");
    let root;
    {
        let mut pool = BufferPool::new(FilePager::open(&path).unwrap(), 8);
        meta::init(&mut pool).unwrap();
        let t = BTree::create(&mut pool).unwrap();
        meta::set_root_slot(&mut pool, 0, t.root()).unwrap();
        for i in 0..3000 {
            t.insert(&mut pool, &k(i), &k(i * 3)).unwrap();
        }
        root = t.root();
        pool.flush_all().unwrap();
    }
    let mut pool = BufferPool::new(FilePager::open(&path).unwrap(), 8);
    meta::check(&mut pool).unwrap();
    assert_eq!(meta::root_slot(&mut pool, 0).unwrap(), root);
    let t = BTree::open(root);
    t.check(&mut pool).unwrap();
    assert_eq!(t.get(&mut pool, &k(2999)).unwrap(), Some(k(2999 * 3)));
}

#[derive(Debug, Clone)]
enum Op {
    Insert(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Get(Vec<u8>),
    Range(Vec<u8>, Vec<u8>),
}

fn key() -> impl Strategy<Value = Vec<u8>> {
    // Small alphabet so keys collide often (overwrites and real deletes),
    // varied lengths so splits happen at awkward byte boundaries.
    prop::collection::vec(0u8..4, 1..40)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (key(), prop::collection::vec(any::<u8>(), 0..300)).prop_map(|(k, v)| Op::Insert(k, v)),
        3 => key().prop_map(Op::Delete),
        1 => key().prop_map(Op::Get),
        1 => (key(), key()).prop_map(|(a, b)| Op::Range(a, b)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        // Override with PROPTEST_CASES=N for a longer fuzz run.
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(64),
        ..ProptestConfig::default()
    })]

    /// Fuzz: the B+ tree must behave exactly like std's BTreeMap, and its
    /// structural invariants must hold at the end.
    #[test]
    fn matches_btreemap(ops in prop::collection::vec(op(), 1..1500), cap in 3usize..12) {
        let (mut pool, t) = setup(cap);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for op in ops {
            match op {
                Op::Insert(k, v) => {
                    prop_assert_eq!(t.insert(&mut pool, &k, &v).unwrap(), model.insert(k, v));
                }
                Op::Delete(k) => {
                    prop_assert_eq!(t.delete(&mut pool, &k).unwrap(), model.remove(&k));
                }
                Op::Get(k) => {
                    prop_assert_eq!(t.get(&mut pool, &k).unwrap(), model.get(&k).cloned());
                }
                Op::Range(a, b) => {
                    let got = collect(&t, &mut pool, Bound::Included(&a), Bound::Excluded(&b));
                    let want: Vec<_> = if a < b {
                        model.range(a.clone()..b.clone()).map(|(k, v)| (k.clone(), v.clone())).collect()
                    } else {
                        Vec::new()
                    };
                    prop_assert_eq!(got, want);
                }
            }
        }
        t.check(&mut pool).map_err(TestCaseError::fail)?;
        let all = collect(&t, &mut pool, Bound::Unbounded, Bound::Unbounded);
        let want: Vec<_> = model.into_iter().collect();
        prop_assert_eq!(all, want);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(32),
        ..ProptestConfig::default()
    })]

    /// Fuzz with large keys and values, so internal nodes split, merge and
    /// rebalance often, and separators of very different lengths swap places.
    #[test]
    fn big_entries_match_btreemap(
        ops in prop::collection::vec(
            (prop::collection::vec(0u8..3, 1..=MAX_KEY_LEN), 0..=MAX_VALUE_LEN, any::<bool>()),
            1..600,
        ),
    ) {
        let (mut pool, t) = setup(6);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        for (i, (k, vlen, is_insert)) in ops.into_iter().enumerate() {
            if is_insert {
                let v = vec![i as u8; vlen];
                prop_assert_eq!(t.insert(&mut pool, &k, &v).unwrap(), model.insert(k, v));
            } else {
                // Delete the nearest existing key so deletes actually hit.
                let target = model.range(k.clone()..).next().map(|(k, _)| k.clone()).unwrap_or(k);
                prop_assert_eq!(t.delete(&mut pool, &target).unwrap(), model.remove(&target));
            }
        }
        t.check(&mut pool).map_err(TestCaseError::fail)?;
        let all = collect(&t, &mut pool, Bound::Unbounded, Bound::Unbounded);
        prop_assert_eq!(all, model.into_iter().collect::<Vec<_>>());
    }
}
