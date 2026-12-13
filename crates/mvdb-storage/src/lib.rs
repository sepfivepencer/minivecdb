//! MiniVecDB storage engine.
//!
//! Layers, bottom to top:
//!
//! 1. [`pager`]: turns one file into an array of fixed-size pages.
//! 2. [`buffer_pool`]: keeps hot pages in memory, evicts with [`lru`].
//! 3. [`btree`]: a B+ tree whose nodes are pages.
//!
//! 4. [`wal`] + [`lock`] + [`db`]: write-ahead logging, crash recovery,
//!    strict 2PL transactions.
//!
//! [`meta`] owns page 0 (file header, free-page list, root slots).

pub mod btree;
pub mod buffer_pool;
pub mod db;
pub mod lock;
pub mod lru;
pub mod meta;
pub mod page;
pub mod pager;
pub mod wal;

pub use btree::{BTree, Range, MAX_KEY_LEN, MAX_VALUE_LEN};
pub use buffer_pool::{BufferPool, PoolStats};
pub use db::{Db, Error, Options, TreeId, Txn};
pub use page::{PageBuf, PageId, PAGE_SIZE};
pub use pager::{FilePager, MemPager, MmapPager, Pager};
pub use wal::{WalPager, WalStats};
