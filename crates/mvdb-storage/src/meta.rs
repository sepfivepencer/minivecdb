//! Page 0: the file header, plus the free-page list.
//!
//! Layout of page 0:
//!
//! | offset | size | field                                   |
//! |--------|------|-----------------------------------------|
//! | 0      | 8    | magic `b"MVDB\0\0\0\x01"`               |
//! | 8      | 4    | format version (`u32`, little endian)   |
//! | 12     | 4    | head of the free-page list (0 = empty)  |
//! | 16     | 4×N  | root slots: page ids other layers store |
//!
//! Freed pages form a singly linked list: each free page starts with
//! [`FREE_TAG`] and then the `u32` id of the next free page.

use std::io;

use crate::buffer_pool::BufferPool;
use crate::page::PageId;
use crate::pager::Pager;

/// Magic bytes at the start of every MiniVecDB file.
pub const MAGIC: [u8; 8] = *b"MVDB\0\0\0\x01";
/// Current on-disk format version.
pub const VERSION: u32 = 1;
/// Page id of the header page.
pub const META_PAGE: PageId = 0;
/// Number of root slots in the header.
pub const ROOT_SLOTS: usize = 64;
/// First byte of a page that sits on the free list.
pub const FREE_TAG: u8 = 0xFE;

const FREE_HEAD: usize = 12;
const ROOTS: usize = 16;

fn rd(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn wr(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn corrupt(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Write a fresh header into an empty file (allocates page 0).
pub fn init<P: Pager>(pool: &mut BufferPool<P>) -> io::Result<()> {
    if pool.num_pages() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "file is not empty",
        ));
    }
    let id = pool.new_page()?;
    debug_assert_eq!(id, META_PAGE);
    pool.write_page(META_PAGE, |p| {
        p[..8].copy_from_slice(&MAGIC);
        wr(p, 8, VERSION);
    })
}

/// Validate the header of an existing file.
pub fn check<P: Pager>(pool: &mut BufferPool<P>) -> io::Result<()> {
    if pool.num_pages() == 0 {
        return Err(corrupt("empty file has no header"));
    }
    let (magic, version) = pool.read_page(META_PAGE, |p| (p[..8] == MAGIC, rd(p, 8)))?;
    if !magic {
        return Err(corrupt("not a MiniVecDB file (bad magic)"));
    }
    if version != VERSION {
        return Err(corrupt(format!("unsupported format version {version}")));
    }
    Ok(())
}

/// Open-or-create helper: initialise an empty file, validate otherwise.
pub fn init_or_check<P: Pager>(pool: &mut BufferPool<P>) -> io::Result<()> {
    if pool.num_pages() == 0 {
        init(pool)
    } else {
        check(pool)
    }
}

/// Get a page for new data: reuse a freed page if there is one, otherwise
/// grow the file. The returned page is zeroed.
pub fn alloc_page<P: Pager>(pool: &mut BufferPool<P>) -> io::Result<PageId> {
    let head = pool.read_page(META_PAGE, |p| rd(p, FREE_HEAD))?;
    if head == 0 {
        return pool.new_page();
    }
    let next = pool.read_page(head, |p| {
        if p[0] == FREE_TAG {
            Ok(rd(p, 1))
        } else {
            Err(corrupt(format!("page {head} on free list is not free")))
        }
    })??;
    pool.write_page(META_PAGE, |p| wr(p, FREE_HEAD, next))?;
    pool.write_page(head, |p| p.fill(0))?;
    Ok(head)
}

/// Give a page back. It will be reused by a later [`alloc_page`].
pub fn free_page<P: Pager>(pool: &mut BufferPool<P>, id: PageId) -> io::Result<()> {
    assert_ne!(id, META_PAGE, "cannot free the header page");
    let head = pool.read_page(META_PAGE, |p| rd(p, FREE_HEAD))?;
    pool.write_page(id, |p| {
        p.fill(0);
        p[0] = FREE_TAG;
        wr(p, 1, head);
    })?;
    pool.write_page(META_PAGE, |p| wr(p, FREE_HEAD, id))
}

/// Read root slot `i` (0 if never set).
pub fn root_slot<P: Pager>(pool: &mut BufferPool<P>, i: usize) -> io::Result<PageId> {
    assert!(i < ROOT_SLOTS);
    pool.read_page(META_PAGE, |p| rd(p, ROOTS + 4 * i))
}

/// Set root slot `i`.
pub fn set_root_slot<P: Pager>(pool: &mut BufferPool<P>, i: usize, id: PageId) -> io::Result<()> {
    assert!(i < ROOT_SLOTS);
    pool.write_page(META_PAGE, |p| wr(p, ROOTS + 4 * i, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::MemPager;

    #[test]
    fn free_list_is_lifo_and_reused() {
        let mut pool = BufferPool::new(MemPager::new(), 4);
        init(&mut pool).unwrap();
        let a = alloc_page(&mut pool).unwrap();
        let b = alloc_page(&mut pool).unwrap();
        assert_eq!((a, b), (1, 2));
        pool.write_page(a, |p| p[100] = 9).unwrap();
        free_page(&mut pool, a).unwrap();
        free_page(&mut pool, b).unwrap();
        assert_eq!(alloc_page(&mut pool).unwrap(), b);
        let again = alloc_page(&mut pool).unwrap();
        assert_eq!(again, a);
        assert_eq!(
            pool.read_page(a, |p| p[100]).unwrap(),
            0,
            "reused page is zeroed"
        );
        assert_eq!(alloc_page(&mut pool).unwrap(), 3);
    }

    #[test]
    fn bad_magic_rejected() {
        let mut pool = BufferPool::new(MemPager::with_pages(1), 4);
        assert!(check(&mut pool).is_err());
        let mut pool = BufferPool::new(MemPager::new(), 4);
        init(&mut pool).unwrap();
        check(&mut pool).unwrap();
        assert!(init(&mut pool).is_err());
    }
}
