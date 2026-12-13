//! MiniVecDB storage engine.
//!
//! Layers, bottom to top:
//!
//! 1. [`pager`]: turns one file into an array of fixed-size pages.
//! 2. [`buffer_pool`]: keeps hot pages in memory, evicts with [`lru`].
//! 3. `btree` (coming next): a B+ tree whose nodes are pages.

pub mod buffer_pool;
pub mod lru;
pub mod page;
pub mod pager;

pub use buffer_pool::{BufferPool, PoolStats};
pub use page::{PageBuf, PageId, PAGE_SIZE};
pub use pager::{FilePager, MemPager, Pager};
