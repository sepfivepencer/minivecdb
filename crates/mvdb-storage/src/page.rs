//! Pages: the unit of disk I/O.

/// Size of one page in bytes. 4 KiB matches the OS page size and most SSD
/// sectors, so one page read is one cheap disk operation.
pub const PAGE_SIZE: usize = 4096;

/// Index of a page in the file. Page `n` lives at byte offset `n * PAGE_SIZE`.
pub type PageId = u32;

/// The raw bytes of one page.
pub type PageBuf = [u8; PAGE_SIZE];

/// A zeroed page on the heap (4 KiB is too big to pass around on the stack).
pub fn zeroed_page() -> Box<PageBuf> {
    Box::new([0u8; PAGE_SIZE])
}

/// Byte offset of a page in the file.
pub fn page_offset(id: PageId) -> u64 {
    id as u64 * PAGE_SIZE as u64
}
