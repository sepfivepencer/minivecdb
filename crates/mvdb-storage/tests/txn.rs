//! Transactions: atomicity, isolation, durability through the Db API.

use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};

use mvdb_storage::{Db, Error, Options};

fn opts() -> Options {
    Options {
        cache_pages: 16,
        checkpoint_pages: 64,
    }
}

#[test]
fn commit_is_visible_and_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let db = Db::open(&path, opts()).unwrap();
        let t = db.tree(0).unwrap();
        let mut tx = db.begin();
        tx.put(t, b"k", b"v").unwrap();
        assert_eq!(
            tx.get(t, b"k").unwrap(),
            Some(b"v".to_vec()),
            "read own write"
        );
        tx.commit().unwrap();
    }
    let db = Db::open(&path, opts()).unwrap();
    let t = db.tree(0).unwrap();
    assert_eq!(db.begin().get(t, b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn abort_and_drop_discard_writes_and_release_locks() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("a.mvdb"), opts()).unwrap();
    let t = db.tree(0).unwrap();
    let mut tx = db.begin();
    tx.put(t, b"a", b"1").unwrap();
    tx.abort();
    {
        let mut tx = db.begin();
        tx.put(t, b"b", b"2").unwrap();
        // dropped without commit
    }
    assert_eq!(db.locked_targets(), 0);
    let mut tx = db.begin();
    assert_eq!(tx.get(t, b"a").unwrap(), None);
    assert_eq!(tx.get(t, b"b").unwrap(), None);
}

#[test]
fn many_writes_in_one_txn_larger_than_cache() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let db = Db::open(&path, opts()).unwrap();
        let t = db.tree(0).unwrap();
        let mut tx = db.begin();
        for i in 0..5000u32 {
            tx.put(t, &i.to_be_bytes(), &[7u8; 100]).unwrap();
        }
        tx.commit().unwrap();
        db.check_tree(t).unwrap();
        assert!(db.wal_stats().checkpoints >= 1);
    }
    let db = Db::open(&path, opts()).unwrap();
    let t = db.tree(0).unwrap();
    let all = db
        .begin()
        .range(t, Bound::Unbounded, Bound::Unbounded)
        .unwrap();
    assert_eq!(all.len(), 5000);
    db.check_tree(t).unwrap();
}

#[test]
fn range_merges_own_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("a.mvdb"), opts()).unwrap();
    let t = db.tree(0).unwrap();
    let mut tx = db.begin();
    for k in [b"a", b"b", b"c", b"d"] {
        tx.put(t, k, b"old").unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin();
    tx.delete(t, b"b").unwrap();
    tx.put(t, b"c", b"new").unwrap();
    tx.put(t, b"bb", b"ins").unwrap();
    let got = tx
        .range(t, Bound::Included(b"b"), Bound::Excluded(b"d"))
        .unwrap();
    assert_eq!(
        got,
        vec![
            (b"bb".to_vec(), b"ins".to_vec()),
            (b"c".to_vec(), b"new".to_vec())
        ]
    );
}

#[test]
fn younger_writer_dies_older_reader_waits() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("a.mvdb"), opts()).unwrap();
    let t = db.tree(0).unwrap();
    let mut old = db.begin();
    let mut young = db.begin();
    old.get(t, b"x").unwrap(); // S lock
    assert!(matches!(young.put(t, b"x", b"1"), Err(Error::Conflict)));
    drop(young); // a dead transaction must abort to release its locks
                 // A range scan blocks phantom inserts anywhere in the tree.
    old.range(t, Bound::Unbounded, Bound::Unbounded).unwrap();
    let mut young2 = db.begin();
    assert!(matches!(young2.put(t, b"zzz", b"1"), Err(Error::Conflict)));
}

/// Concurrent bank transfers: the total must be conserved and every
/// committed transfer must be counted exactly once.
#[test]
fn concurrent_transfers_are_serializable() {
    const ACCOUNTS: u32 = 8;
    const START: u64 = 1000;
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("a.mvdb"), opts()).unwrap();
    let t = db.tree(0).unwrap();
    {
        let mut tx = db.begin();
        for a in 0..ACCOUNTS {
            tx.put(t, &a.to_be_bytes(), &START.to_le_bytes()).unwrap();
        }
        tx.commit().unwrap();
    }
    let committed = AtomicU64::new(0);
    let conflicts = AtomicU64::new(0);
    std::thread::scope(|s| {
        for worker in 0..4u32 {
            let (db, committed, conflicts) = (&db, &committed, &conflicts);
            s.spawn(move || {
                let mut seed = worker as u64 * 7919 + 1;
                let mut rnd = move || {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed
                };
                for _ in 0..200 {
                    let from = (rnd() % ACCOUNTS as u64) as u32;
                    let to = (rnd() % ACCOUNTS as u64) as u32;
                    let amount = rnd() % 50;
                    let mut ts = None;
                    loop {
                        let mut tx = match ts {
                            None => db.begin(),
                            Some(ts) => db.begin_retry(ts),
                        };
                        ts = Some(tx.ts());
                        let res = (|| -> Result<(), Error> {
                            let read = |tx: &mut mvdb_storage::Txn, a: u32| -> Result<u64, Error> {
                                let v = tx.get(t, &a.to_be_bytes())?.unwrap();
                                Ok(u64::from_le_bytes(v.try_into().unwrap()))
                            };
                            let fb = read(&mut tx, from)?;
                            if fb < amount || from == to {
                                return Ok(());
                            }
                            let tb = read(&mut tx, to)?;
                            tx.put(t, &from.to_be_bytes(), &(fb - amount).to_le_bytes())?;
                            tx.put(t, &to.to_be_bytes(), &(tb + amount).to_le_bytes())?;
                            Ok(())
                        })();
                        match res {
                            Ok(()) => {
                                tx.commit().unwrap();
                                committed.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            Err(Error::Conflict) => {
                                conflicts.fetch_add(1, Ordering::Relaxed);
                                drop(tx);
                                std::thread::yield_now();
                            }
                            Err(e) => panic!("{e}"),
                        }
                    }
                }
            });
        }
    });
    assert_eq!(committed.load(Ordering::Relaxed), 800);
    let mut tx = db.begin();
    let total: u64 = tx
        .range(t, Bound::Unbounded, Bound::Unbounded)
        .unwrap()
        .into_iter()
        .map(|(_, v)| u64::from_le_bytes(v.try_into().unwrap()))
        .sum();
    assert_eq!(total, START * ACCOUNTS as u64);
    drop(tx);
    assert_eq!(db.locked_targets(), 0);
    println!("conflicts (retried): {}", conflicts.load(Ordering::Relaxed));
}

#[test]
fn range_batch_streams_with_own_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("a.mvdb"), opts()).unwrap();
    let t = db.tree(0).unwrap();
    let mut tx = db.begin();
    for i in 0..100u32 {
        tx.put(t, &(i * 2).to_be_bytes(), b"c").unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin();
    tx.delete(t, &10u32.to_be_bytes()).unwrap();
    tx.put(t, &11u32.to_be_bytes(), b"own").unwrap();
    tx.put(t, &1000u32.to_be_bytes(), b"own").unwrap();
    let mut all = Vec::new();
    let mut lo: Option<Vec<u8>> = None;
    loop {
        let b = match &lo {
            None => Bound::Unbounded,
            Some(k) => Bound::Excluded(k.as_slice()),
        };
        let (rows, next) = tx.range_batch(t, b, Bound::Unbounded, 7).unwrap();
        all.extend(rows);
        match next {
            Some(k) => lo = Some(k),
            None => break,
        }
    }
    let want = tx.range(t, Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(all, want);
    assert_eq!(all.len(), 101);
}
