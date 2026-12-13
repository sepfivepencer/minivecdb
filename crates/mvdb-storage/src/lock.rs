//! Lock manager: strict two-phase locking with multiple granularity and
//! wait-die deadlock prevention.
//!
//! - **Two-phase locking (2PL):** a transaction acquires locks as it goes and
//!   releases nothing until it ends. *Strict* 2PL releases everything at
//!   commit or abort, so no one ever reads uncommitted data.
//! - **Multiple granularity:** a lock target is either a whole tree or one
//!   key in a tree. Before locking a key, a transaction takes an *intention*
//!   lock on the tree (IS before S, IX before X). A range scan takes S on the
//!   whole tree, which conflicts with any writer's IX: that is how we stop
//!   phantoms (rows appearing inside a range someone already scanned).
//! - **Wait-die:** every transaction has a timestamp (smaller = older). If a
//!   request conflicts, an older requester waits; a younger requester "dies"
//!   (gets [`LockError::Die`]) and should retry with the *same* timestamp, so
//!   it eventually becomes the oldest and cannot starve. Waits only ever go
//!   from older to younger, so a cycle (deadlock) is impossible.

use std::collections::HashMap;
use std::sync::{Condvar, Mutex};

/// Transaction timestamp. Smaller is older.
pub type TxnTs = u64;

/// Lock modes, from weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Intention shared: "I will lock some keys inside in S".
    IS,
    /// Intention exclusive: "I will lock some keys inside in X".
    IX,
    /// Shared (read).
    S,
    /// Exclusive (write).
    X,
}

impl Mode {
    fn bit(self) -> u8 {
        match self {
            Mode::IS => 1,
            Mode::IX => 2,
            Mode::S => 4,
            Mode::X => 8,
        }
    }

    /// Holding `self` already gives every right that `other` gives.
    pub fn covers(self, other: Mode) -> bool {
        use Mode::*;
        self == other || matches!((self, other), (X, _) | (S, IS) | (IX, IS))
    }

    /// The standard compatibility matrix.
    pub fn compatible(self, other: Mode) -> bool {
        use Mode::*;
        matches!(
            (self, other),
            (IS, IS) | (IS, IX) | (IS, S) | (IX, IS) | (IX, IX) | (S, IS) | (S, S)
        )
    }
}

fn modes(bits: u8) -> impl Iterator<Item = Mode> {
    [Mode::IS, Mode::IX, Mode::S, Mode::X]
        .into_iter()
        .filter(move |m| bits & m.bit() != 0)
}

/// What can be locked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    /// A whole tree, by root page id.
    Tree(u32),
    /// One key of a tree.
    Key(u32, Vec<u8>),
}

/// Why a lock was not granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    /// Wait-die: the requester is younger than a conflicting holder and must
    /// abort.
    Die,
}

#[derive(Default)]
struct Table {
    /// target -> (txn -> bitmask of held modes)
    held: HashMap<Target, HashMap<TxnTs, u8>>,
}

/// Grants and releases locks. Shared by all transactions of a database.
#[derive(Default)]
pub struct LockManager {
    table: Mutex<Table>,
    released: Condvar,
}

impl std::fmt::Debug for LockManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockManager").finish_non_exhaustive()
    }
}

impl LockManager {
    /// An empty lock table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquire `mode` on `target` for `txn`, waiting if wait-die allows.
    /// Returns `Ok(true)` if this is a new lock the caller must remember to
    /// release, `Ok(false)` if `txn` already held it.
    pub fn lock(&self, txn: TxnTs, target: &Target, mode: Mode) -> Result<bool, LockError> {
        let mut t = self.table.lock().unwrap();
        loop {
            let holders = t.held.entry(target.clone()).or_default();
            let mine = holders.get(&txn).copied().unwrap_or(0);
            if modes(mine).any(|held| held.covers(mode)) {
                return Ok(false); // already covered
            }
            let conflicts: Vec<TxnTs> = holders
                .iter()
                .filter(|(&other, &bits)| other != txn && modes(bits).any(|m| !mode.compatible(m)))
                .map(|(&other, _)| other)
                .collect();
            if conflicts.is_empty() {
                let was_new = mine == 0;
                *holders.entry(txn).or_insert(0) |= mode.bit();
                return Ok(was_new);
            }
            if conflicts.iter().any(|&holder| holder < txn) {
                if holders.is_empty() {
                    t.held.remove(target);
                }
                return Err(LockError::Die);
            }
            t = self.released.wait(t).unwrap();
        }
    }

    /// Release every lock `txn` holds on `targets`.
    pub fn release_all<'a>(&self, txn: TxnTs, targets: impl IntoIterator<Item = &'a Target>) {
        let mut t = self.table.lock().unwrap();
        for target in targets {
            if let Some(holders) = t.held.get_mut(target) {
                holders.remove(&txn);
                if holders.is_empty() {
                    t.held.remove(target);
                }
            }
        }
        drop(t);
        self.released.notify_all();
    }

    /// Number of targets with at least one holder (for tests).
    pub fn locked_targets(&self) -> usize {
        self.table.lock().unwrap().held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    fn key(k: &str) -> Target {
        Target::Key(1, k.as_bytes().to_vec())
    }

    #[test]
    fn compatibility_matrix() {
        use Mode::*;
        let all = [IS, IX, S, X];
        let expected = [
            // IS    IX     S      X
            [true, true, true, false],    // IS
            [true, true, false, false],   // IX
            [true, false, true, false],   // S
            [false, false, false, false], // X
        ];
        for (i, a) in all.iter().enumerate() {
            for (j, b) in all.iter().enumerate() {
                assert_eq!(a.compatible(*b), expected[i][j], "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn shared_locks_coexist() {
        let lm = LockManager::new();
        assert_eq!(lm.lock(1, &key("a"), Mode::S), Ok(true));
        assert_eq!(lm.lock(2, &key("a"), Mode::S), Ok(true));
        assert_eq!(lm.lock(2, &key("a"), Mode::S), Ok(false));
    }

    #[test]
    fn younger_dies_on_conflict() {
        let lm = LockManager::new();
        lm.lock(1, &key("a"), Mode::X).unwrap();
        assert_eq!(lm.lock(2, &key("a"), Mode::S), Err(LockError::Die));
        assert_eq!(lm.lock(2, &key("a"), Mode::X), Err(LockError::Die));
    }

    #[test]
    fn upgrade_when_sole_holder() {
        let lm = LockManager::new();
        lm.lock(1, &key("a"), Mode::S).unwrap();
        assert_eq!(lm.lock(1, &key("a"), Mode::X), Ok(false));
        assert_eq!(lm.lock(2, &key("a"), Mode::S), Err(LockError::Die));
    }

    #[test]
    fn tree_scan_blocks_writer_intention() {
        let lm = LockManager::new();
        lm.lock(1, &Target::Tree(1), Mode::S).unwrap();
        assert_eq!(lm.lock(2, &Target::Tree(1), Mode::IS), Ok(true));
        assert_eq!(lm.lock(2, &Target::Tree(1), Mode::IX), Err(LockError::Die));
    }

    #[test]
    fn older_waits_for_younger_then_proceeds() {
        let lm = Arc::new(LockManager::new());
        lm.lock(5, &key("a"), Mode::X).unwrap();
        let lm2 = Arc::clone(&lm);
        let waiter = std::thread::spawn(move || lm2.lock(1, &key("a"), Mode::X));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished(), "older txn must wait, not die");
        lm.release_all(5, [&key("a")]);
        assert_eq!(waiter.join().unwrap(), Ok(true));
        lm.release_all(1, [&key("a")]);
        assert_eq!(lm.locked_targets(), 0);
    }
}
