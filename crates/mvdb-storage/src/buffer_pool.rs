//! Buffer pool: a fixed number of in-memory frames that cache pages.
//!
//! Callers never touch the pager directly. They ask the pool for a page; on
//! a hit the pool returns the cached copy, on a miss it reads the page from
//! disk into a free frame, evicting the least recently used page if needed.
//! Modified ("dirty") pages are written back only when evicted or flushed.
//!
//! Access goes through closures (`read_page`, `write_page`). That keeps the
//! borrow short, so a page can never be evicted while someone holds it. This
//! is our single-threaded stand-in for pin counts; Stage 2 adds real pins
//! and latches for concurrency.

use std::collections::HashMap;
use std::io;

use crate::lru::{FrameId, Lru};
use crate::page::{zeroed_page, PageBuf, PageId};
use crate::pager::Pager;

/// Counters, useful for tests and for the benchmark write-up.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    /// Page was already in a frame.
    pub hits: u64,
    /// Page had to be read from the pager.
    pub misses: u64,
    /// A cached page was thrown out to make room.
    pub evictions: u64,
    /// An evicted page was dirty, so it was written back first.
    pub dirty_writebacks: u64,
}

impl PoolStats {
    /// hits / (hits + misses), or 0 when there were no accesses.
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

/// One slot in the pool.
#[derive(Debug)]
struct Frame {
    page_id: PageId,
    data: Box<PageBuf>,
    dirty: bool,
}

/// A page cache with LRU eviction on top of any [`Pager`].
#[derive(Debug)]
pub struct BufferPool<P: Pager> {
    pager: P,
    capacity: usize,
    /// Frames in use. Grows up to `capacity`, then frames get reused.
    frames: Vec<Frame>,
    /// Which frame holds which page.
    page_table: HashMap<PageId, FrameId>,
    lru: Lru,
    stats: PoolStats,
}

impl<P: Pager> BufferPool<P> {
    /// A pool that caches at most `capacity` pages. Panics if `capacity == 0`.
    pub fn new(pager: P, capacity: usize) -> Self {
        assert!(capacity > 0, "buffer pool needs at least one frame");
        Self {
            pager,
            capacity,
            frames: Vec::with_capacity(capacity),
            page_table: HashMap::with_capacity(capacity),
            lru: Lru::new(capacity),
            stats: PoolStats::default(),
        }
    }

    /// Run `f` on a read-only view of page `id`.
    pub fn read_page<R>(&mut self, id: PageId, f: impl FnOnce(&PageBuf) -> R) -> io::Result<R> {
        let fid = self.frame_for(id)?;
        Ok(f(&self.frames[fid].data))
    }

    /// Run `f` on a mutable view of page `id` and mark the page dirty.
    pub fn write_page<R>(
        &mut self,
        id: PageId,
        f: impl FnOnce(&mut PageBuf) -> R,
    ) -> io::Result<R> {
        let fid = self.frame_for(id)?;
        let frame = &mut self.frames[fid];
        frame.dirty = true;
        Ok(f(&mut frame.data))
    }

    /// Allocate a fresh zeroed page on disk and return its id.
    pub fn new_page(&mut self) -> io::Result<PageId> {
        self.pager.allocate_page()
    }

    /// Write every dirty page back and fsync.
    pub fn flush_all(&mut self) -> io::Result<()> {
        self.flush_dirty()?;
        self.pager.sync()
    }

    /// Write every dirty page to the pager, without asking for durability.
    /// Used by the transaction layer: dirty pages go to the WAL, and the
    /// commit record makes them durable.
    pub fn flush_dirty(&mut self) -> io::Result<()> {
        for frame in &mut self.frames {
            if frame.dirty {
                self.pager.write_page(frame.page_id, &frame.data)?;
                frame.dirty = false;
            }
        }
        Ok(())
    }

    /// Drop every cached page, dirty or not, without writing anything.
    /// Used after a rollback: cached copies may hold uncommitted changes.
    pub fn discard_all(&mut self) {
        while self.lru.pop_lru().is_some() {}
        self.frames.clear();
        self.page_table.clear();
    }

    /// Mutable access to the pager (for commit, rollback, checkpoint).
    pub fn pager_mut(&mut self) -> &mut P {
        &mut self.pager
    }

    /// Number of pages in the underlying file.
    pub fn num_pages(&self) -> u32 {
        self.pager.num_pages()
    }

    /// Maximum number of cached pages.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Hit/miss/eviction counters so far.
    pub fn stats(&self) -> PoolStats {
        self.stats
    }

    /// Borrow the pager (tests use this to count I/O).
    pub fn pager(&self) -> &P {
        &self.pager
    }

    /// Flush and hand back the pager.
    pub fn into_pager(mut self) -> io::Result<P> {
        self.flush_all()?;
        Ok(self.pager)
    }

    /// Return the frame that holds page `id`, loading it if needed.
    ///
    /// On a miss we read the page into a fresh buffer *before* evicting
    /// anything. If the read fails, the pool is untouched: no page lost its
    /// frame and no frame is left half-filled.
    fn frame_for(&mut self, id: PageId) -> io::Result<FrameId> {
        if let Some(&fid) = self.page_table.get(&id) {
            self.stats.hits += 1;
            self.lru.touch(fid);
            return Ok(fid);
        }

        let mut data = zeroed_page();
        self.pager.read_page(id, &mut data)?;
        self.stats.misses += 1;

        let fid = if self.frames.len() < self.capacity {
            self.frames.push(Frame {
                page_id: id,
                data,
                dirty: false,
            });
            self.frames.len() - 1
        } else {
            let fid = self
                .lru
                .pop_lru()
                .expect("pool is full, so every frame is in the LRU");
            let victim = &mut self.frames[fid];
            if victim.dirty {
                if let Err(e) = self.pager.write_page(victim.page_id, &victim.data) {
                    self.lru.touch(fid); // put it back, nothing changed
                    return Err(e);
                }
                self.stats.dirty_writebacks += 1;
            }
            self.stats.evictions += 1;
            self.page_table.remove(&victim.page_id);
            *victim = Frame {
                page_id: id,
                data,
                dirty: false,
            };
            fid
        };

        self.page_table.insert(id, fid);
        self.lru.touch(fid);
        Ok(fid)
    }
}
