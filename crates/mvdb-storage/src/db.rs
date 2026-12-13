//! Database handle and transactions.
//!
//! [`Db`] ties the layers together: a [`WalPager`] for durability, a
//! [`BufferPool`] for caching, B+ trees for data, and a [`LockManager`] for
//! isolation.
//!
//! How a transaction works:
//!
//! 1. Reads take shared locks (strict 2PL) and see only committed data plus
//!    the transaction's own writes.
//! 2. Writes take exclusive locks and are buffered in the transaction, not
//!    applied to any page.
//! 3. `commit` takes the database's internal mutex, applies the buffered
//!    writes to the B+ trees, writes the dirty pages to the WAL, and appends
//!    a commit frame plus an fsync. If anything fails, the WAL is rolled back
//!    and the buffer pool is emptied, so no partial transaction survives.
//! 4. Locks are released.
//!
//! Isolation level: **serializable**. Point reads lock keys; range scans lock
//! the whole tree in S mode, which blocks writers' IX intention locks and so
//! prevents phantoms. Deadlocks are impossible thanks to wait-die; a
//! transaction that "dies" gets [`Error::Conflict`] and should be retried
//! with [`Db::begin_retry`] to keep its age.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::btree::{BTree, MAX_KEY_LEN, MAX_VALUE_LEN};
use crate::buffer_pool::BufferPool;
use crate::lock::{LockError, LockManager, Mode, Target, TxnTs};
use crate::meta;
use crate::wal::{WalPager, WalStats};

/// Errors from transactional operations.
#[derive(Debug)]
pub enum Error {
    /// I/O or corruption.
    Io(io::Error),
    /// Lost a lock conflict (wait-die). Retry the transaction.
    Conflict,
    /// Bad argument (e.g. key too long).
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Conflict => write!(f, "transaction conflict, retry"),
            Error::Invalid(m) => write!(f, "invalid argument: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<LockError> for Error {
    fn from(_: LockError) -> Self {
        Error::Conflict
    }
}

/// Result alias for this module.
pub type Result<T> = std::result::Result<T, Error>;

/// A key/value pair.
pub type Entry = (Vec<u8>, Vec<u8>);

/// One batch of a range scan plus the key to resume after.
pub type Batch = (Vec<Entry>, Option<Vec<u8>>);

/// Identifies a tree: its (stable) root page id.
pub type TreeId = u32;

/// Tuning knobs.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Buffer pool size in pages.
    pub cache_pages: usize,
    /// Checkpoint when the WAL holds this many distinct pages.
    pub checkpoint_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cache_pages: 1024,
            checkpoint_pages: 1000,
        }
    }
}

struct Inner {
    pool: BufferPool<WalPager>,
    opts: Options,
}

/// An open database. Share it between threads with `Arc<Db>` or scoped
/// threads.
pub struct Db {
    inner: Mutex<Inner>,
    locks: LockManager,
    next_ts: AtomicU64,
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

impl Db {
    /// Open or create a database at `path` (WAL at `path-wal`), running
    /// crash recovery if needed.
    pub fn open(path: impl AsRef<Path>, opts: Options) -> Result<Self> {
        let pager = WalPager::open(path)?;
        let mut pool = BufferPool::new(pager, opts.cache_pages);
        if pool.num_pages() == 0 {
            meta::init(&mut pool)?;
            pool.flush_dirty()?;
            pool.pager_mut().commit()?;
        } else {
            meta::check(&mut pool)?;
        }
        Ok(Self {
            inner: Mutex::new(Inner { pool, opts }),
            locks: LockManager::new(),
            next_ts: AtomicU64::new(1),
        })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the mutex leaves the pool in an unknown
        // state; propagate rather than silently continue.
        self.inner.lock().expect("database mutex poisoned")
    }

    /// Get the tree stored in root slot `slot`, creating it (in its own
    /// committed system transaction) if the slot is empty.
    pub fn tree(&self, slot: usize) -> Result<TreeId> {
        let mut g = self.inner();
        let root = meta::root_slot(&mut g.pool, slot)?;
        if root != 0 {
            return Ok(root);
        }
        let res = (|| -> Result<TreeId> {
            let t = BTree::create(&mut g.pool)?;
            meta::set_root_slot(&mut g.pool, slot, t.root())?;
            g.pool.flush_dirty()?;
            g.pool.pager_mut().commit()?;
            Ok(t.root())
        })();
        if res.is_err() {
            abort_physical(&mut g);
        }
        res
    }

    /// Create a new, empty tree that is not tied to a root slot, in its own
    /// committed system transaction, and return its id. Callers record the
    /// id somewhere durable (for example a catalog tree). If the caller's
    /// own transaction later aborts, the empty tree is simply unused.
    pub fn create_tree(&self) -> Result<TreeId> {
        let mut g = self.inner();
        let res = (|| -> Result<TreeId> {
            let t = BTree::create(&mut g.pool)?;
            g.pool.flush_dirty()?;
            g.pool.pager_mut().commit()?;
            Ok(t.root())
        })();
        if res.is_err() {
            abort_physical(&mut g);
        }
        res
    }

    /// Start a transaction.
    pub fn begin(&self) -> Txn<'_> {
        let ts = self.next_ts.fetch_add(1, Ordering::Relaxed);
        self.begin_retry(ts)
    }

    /// Start a transaction with a given timestamp. Use the timestamp of a
    /// transaction that failed with [`Error::Conflict`] so the retry keeps
    /// its age and cannot starve.
    pub fn begin_retry(&self, ts: TxnTs) -> Txn<'_> {
        Txn {
            db: self,
            ts,
            writes: BTreeMap::new(),
            held: Vec::new(),
            done: false,
        }
    }

    /// Force a checkpoint now.
    pub fn checkpoint(&self) -> Result<()> {
        let mut g = self.inner();
        g.pool.pager_mut().checkpoint()?;
        Ok(())
    }

    /// WAL counters.
    pub fn wal_stats(&self) -> WalStats {
        self.inner().pool.pager().stats()
    }

    /// Verify the structure of a tree (slow; for tests).
    pub fn check_tree(&self, tree: TreeId) -> std::result::Result<(), String> {
        let mut g = self.inner();
        BTree::open(tree).check(&mut g.pool)
    }

    /// Number of lock targets currently held (for tests).
    pub fn locked_targets(&self) -> usize {
        self.locks.locked_targets()
    }
}

/// Undo a failed physical commit: drop uncommitted WAL frames and every
/// cached page (they may contain the half-applied changes).
fn abort_physical(g: &mut Inner) {
    let _ = g.pool.pager_mut().rollback();
    g.pool.discard_all();
}

/// A transaction. Dropping it without `commit` aborts it.
pub struct Txn<'db> {
    db: &'db Db,
    ts: TxnTs,
    /// Buffered writes: `None` = delete.
    writes: BTreeMap<(TreeId, Vec<u8>), Option<Vec<u8>>>,
    held: Vec<Target>,
    done: bool,
}

impl fmt::Debug for Txn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Txn")
            .field("ts", &self.ts)
            .finish_non_exhaustive()
    }
}

impl<'db> Txn<'db> {
    /// This transaction's timestamp (pass to [`Db::begin_retry`]).
    pub fn ts(&self) -> TxnTs {
        self.ts
    }

    fn lock(&mut self, target: Target, mode: Mode) -> Result<()> {
        if self.db.locks.lock(self.ts, &target, mode)? {
            self.held.push(target);
        }
        Ok(())
    }

    /// Read one key.
    pub fn get(&mut self, tree: TreeId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.lock(Target::Tree(tree), Mode::IS)?;
        self.lock(Target::Key(tree, key.to_vec()), Mode::S)?;
        if let Some(w) = self.writes.get(&(tree, key.to_vec())) {
            return Ok(w.clone());
        }
        let mut g = self.db.inner();
        Ok(BTree::open(tree).get(&mut g.pool, key)?)
    }

    /// Insert or overwrite one key.
    pub fn put(&mut self, tree: TreeId, key: &[u8], value: &[u8]) -> Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_LEN {
            return Err(Error::Invalid(format!(
                "key must be 1..={MAX_KEY_LEN} bytes, value at most {MAX_VALUE_LEN}"
            )));
        }
        self.lock(Target::Tree(tree), Mode::IX)?;
        self.lock(Target::Key(tree, key.to_vec()), Mode::X)?;
        self.writes
            .insert((tree, key.to_vec()), Some(value.to_vec()));
        Ok(())
    }

    /// Delete one key (no error if it is absent).
    pub fn delete(&mut self, tree: TreeId, key: &[u8]) -> Result<()> {
        self.lock(Target::Tree(tree), Mode::IX)?;
        self.lock(Target::Key(tree, key.to_vec()), Mode::X)?;
        self.writes.insert((tree, key.to_vec()), None);
        Ok(())
    }

    /// All entries with keys in `[lo, hi)` (either bound may be unbounded),
    /// in key order, including this transaction's own writes.
    pub fn range(
        &mut self,
        tree: TreeId,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.lock(Target::Tree(tree), Mode::S)?;
        let mut out: BTreeMap<Vec<u8>, Vec<u8>> = {
            let mut g = self.db.inner();
            BTree::open(tree)
                .range(&mut g.pool, lo, hi)?
                .collect::<io::Result<_>>()?
        };
        let in_range = |k: &[u8]| {
            (match lo {
                Bound::Unbounded => true,
                Bound::Included(l) => k >= l,
                Bound::Excluded(l) => k > l,
            }) && (match hi {
                Bound::Unbounded => true,
                Bound::Included(h) => k <= h,
                Bound::Excluded(h) => k < h,
            })
        };
        for ((t, k), w) in &self.writes {
            if *t == tree && in_range(k) {
                match w {
                    Some(v) => out.insert(k.clone(), v.clone()),
                    None => out.remove(k),
                };
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Like [`Txn::range`] but returns at most about `limit` entries, plus a
    /// key to resume from (pass it back as `Bound::Excluded`), or `None`
    /// when the range is exhausted. Lets a query executor stream a large
    /// table in batches instead of loading it all.
    pub fn range_batch(
        &mut self,
        tree: TreeId,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
        limit: usize,
    ) -> Result<Batch> {
        self.lock(Target::Tree(tree), Mode::S)?;
        let committed: Vec<(Vec<u8>, Vec<u8>)> = {
            let mut g = self.db.inner();
            BTree::open(tree)
                .range(&mut g.pool, lo, hi)?
                .take(limit.max(1))
                .collect::<io::Result<_>>()?
        };
        let resume = if committed.len() >= limit.max(1) {
            committed.last().map(|(k, _)| k.clone())
        } else {
            None
        };
        // Overlay own writes inside the part of the range this batch covers.
        let covered_hi: Bound<&[u8]> = match &resume {
            Some(k) => Bound::Included(k.as_slice()),
            None => hi,
        };
        let in_range = |k: &[u8]| {
            (match lo {
                Bound::Unbounded => true,
                Bound::Included(l) => k >= l,
                Bound::Excluded(l) => k > l,
            }) && (match covered_hi {
                Bound::Unbounded => true,
                Bound::Included(h) => k <= h,
                Bound::Excluded(h) => k < h,
            })
        };
        let mut out: BTreeMap<Vec<u8>, Vec<u8>> = committed.into_iter().collect();
        for ((t, k), w) in &self.writes {
            if *t == tree && in_range(k) {
                match w {
                    Some(v) => out.insert(k.clone(), v.clone()),
                    None => out.remove(k),
                };
            }
        }
        Ok((out.into_iter().collect(), resume))
    }

    /// Make all writes durable and visible, atomically.
    pub fn commit(mut self) -> Result<()> {
        let res = self.apply();
        self.finish();
        res
    }

    fn apply(&mut self) -> Result<()> {
        if self.writes.is_empty() {
            return Ok(());
        }
        let mut g = self.db.inner();
        let res = (|| -> Result<()> {
            for ((tree, key), w) in &self.writes {
                let t = BTree::open(*tree);
                match w {
                    Some(v) => {
                        t.insert(&mut g.pool, key, v)?;
                    }
                    None => {
                        t.delete(&mut g.pool, key)?;
                    }
                }
            }
            g.pool.flush_dirty()?;
            g.pool.pager_mut().commit()?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                if g.pool.pager().wal_pages() >= g.opts.checkpoint_pages {
                    // The commit is already durable; a failed checkpoint is
                    // retried at the next commit or on open.
                    let _ = g.pool.pager_mut().checkpoint();
                }
                Ok(())
            }
            Err(e) => {
                abort_physical(&mut g);
                Err(e)
            }
        }
    }

    /// Discard all writes.
    pub fn abort(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if !self.done {
            self.done = true;
            self.writes.clear();
            self.db.locks.release_all(self.ts, &self.held);
            self.held.clear();
        }
    }
}

impl Drop for Txn<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}
