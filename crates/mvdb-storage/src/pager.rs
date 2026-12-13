//! The pager: a file seen as an array of pages.
//!
//! The pager knows nothing about what is inside a page. It only reads and
//! writes whole pages by [`PageId`]. Caching is the buffer pool's job.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use crate::page::{page_offset, PageBuf, PageId, PAGE_SIZE};

/// Reads and writes whole pages.
pub trait Pager {
    /// Copy page `id` into `buf`. Fails if the page was never allocated.
    fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> io::Result<()>;
    /// Overwrite page `id` with `buf`. Fails if the page was never allocated.
    fn write_page(&mut self, id: PageId, buf: &PageBuf) -> io::Result<()>;
    /// Grow the file by one zeroed page and return its id.
    fn allocate_page(&mut self) -> io::Result<PageId>;
    /// Number of allocated pages.
    fn num_pages(&self) -> u32;
    /// Ask the OS to make all writes durable (fsync).
    fn sync(&mut self) -> io::Result<()>;
}

fn out_of_range(id: PageId, num_pages: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("page {id} out of range (file has {num_pages} pages)"),
    )
}

/// A pager backed by a real file, using positional I/O (`pread`/`pwrite`).
///
/// Positional I/O means "read N bytes at offset X" in one syscall, with no
/// shared file cursor. The kernel copies bytes from its page cache into our
/// buffer.
#[derive(Debug)]
pub struct FilePager {
    file: File,
    num_pages: u32,
}

impl FilePager {
    /// Open `path`, creating an empty file if it does not exist.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        if len % PAGE_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file length {len} is not a multiple of the page size {PAGE_SIZE}"),
            ));
        }
        let num_pages = u32::try_from(len / PAGE_SIZE as u64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file too large"))?;
        Ok(Self { file, num_pages })
    }
}

#[cfg(unix)]
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(unix)]
pub(crate) fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn read_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn write_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

impl Pager for FilePager {
    fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(out_of_range(id, self.num_pages));
        }
        read_at(&self.file, buf, page_offset(id))
    }

    fn write_page(&mut self, id: PageId, buf: &PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(out_of_range(id, self.num_pages));
        }
        write_at(&self.file, buf, page_offset(id))
    }

    fn allocate_page(&mut self) -> io::Result<PageId> {
        let id = self.num_pages;
        let new_len = page_offset(id) + PAGE_SIZE as u64;
        self.file.set_len(new_len)?; // new bytes read back as zeros
        self.num_pages += 1;
        Ok(id)
    }

    fn num_pages(&self) -> u32 {
        self.num_pages
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

/// A pager backed by a memory-mapped file.
///
/// The whole file is mapped into our address space. Reading a page is a
/// `memcpy` from the mapping: no syscall, but a page fault the first time a
/// page is touched, and the OS (not us) decides what stays in memory and
/// when dirty bytes reach disk. Writes land in the mapping and are made
/// durable by `sync` (`msync` + `fsync`).
///
/// To avoid remapping on every allocation, the mapping is grown by doubling
/// and may extend past the end of the file. Only bytes below
/// `num_pages * PAGE_SIZE` are ever touched, so we never fault past EOF.
#[derive(Debug)]
pub struct MmapPager {
    file: File,
    map: Option<memmap2::MmapMut>,
    num_pages: u32,
}

impl MmapPager {
    /// Open `path`, creating an empty file if it does not exist.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let fp = FilePager::open(path)?;
        let mut p = Self {
            file: fp.file,
            map: None,
            num_pages: fp.num_pages,
        };
        p.ensure_mapped(p.num_pages.max(16))?;
        Ok(p)
    }

    fn mapped_pages(&self) -> u32 {
        self.map
            .as_ref()
            .map_or(0, |m| (m.len() / PAGE_SIZE) as u32)
    }

    fn ensure_mapped(&mut self, pages: u32) -> io::Result<()> {
        if pages <= self.mapped_pages() {
            return Ok(());
        }
        let target = pages.max(self.mapped_pages().saturating_mul(2)).max(16);
        if let Some(m) = self.map.take() {
            m.flush_async()?;
        }
        // SAFETY: the file is opened read-write by us only; MiniVecDB is a
        // single-process embedded database and does not support another
        // process truncating the file underneath it.
        let map = unsafe {
            memmap2::MmapOptions::new()
                .len(target as usize * PAGE_SIZE)
                .map_mut(&self.file)?
        };
        self.map = Some(map);
        Ok(())
    }

    fn slice(&self, id: PageId) -> &[u8] {
        let off = page_offset(id) as usize;
        &self.map.as_ref().expect("mapped")[off..off + PAGE_SIZE]
    }

    fn slice_mut(&mut self, id: PageId) -> &mut [u8] {
        let off = page_offset(id) as usize;
        &mut self.map.as_mut().expect("mapped")[off..off + PAGE_SIZE]
    }
}

impl Pager for MmapPager {
    fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(out_of_range(id, self.num_pages));
        }
        buf.copy_from_slice(self.slice(id));
        Ok(())
    }

    fn write_page(&mut self, id: PageId, buf: &PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(out_of_range(id, self.num_pages));
        }
        self.slice_mut(id).copy_from_slice(buf);
        Ok(())
    }

    fn allocate_page(&mut self) -> io::Result<PageId> {
        let id = self.num_pages;
        self.file.set_len(page_offset(id) + PAGE_SIZE as u64)?;
        self.ensure_mapped(id + 1)?;
        self.num_pages += 1;
        Ok(id)
    }

    fn num_pages(&self) -> u32 {
        self.num_pages
    }

    fn sync(&mut self) -> io::Result<()> {
        if let Some(m) = &self.map {
            m.flush()?;
        }
        self.file.sync_all()
    }
}

/// An in-memory pager for tests. It counts reads and writes so tests can
/// check how much "disk" I/O the buffer pool really did.
#[derive(Debug, Default)]
pub struct MemPager {
    pages: Vec<Box<PageBuf>>,
    /// Number of `read_page` calls that succeeded.
    pub reads: u64,
    /// Number of `write_page` calls that succeeded.
    pub writes: u64,
}

impl MemPager {
    /// An empty pager.
    pub fn new() -> Self {
        Self::default()
    }

    /// A pager with `n` zeroed pages already allocated.
    pub fn with_pages(n: u32) -> Self {
        let mut p = Self::new();
        for _ in 0..n {
            p.allocate_page().expect("in-memory allocation cannot fail");
        }
        p
    }

    /// Look at a page's bytes directly, without counting a read.
    pub fn peek(&self, id: PageId) -> &PageBuf {
        &self.pages[id as usize]
    }
}

impl Pager for MemPager {
    fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> io::Result<()> {
        let page = self
            .pages
            .get(id as usize)
            .ok_or_else(|| out_of_range(id, self.num_pages()))?;
        buf.copy_from_slice(&page[..]);
        self.reads += 1;
        Ok(())
    }

    fn write_page(&mut self, id: PageId, buf: &PageBuf) -> io::Result<()> {
        let n = self.num_pages();
        let page = self
            .pages
            .get_mut(id as usize)
            .ok_or_else(|| out_of_range(id, n))?;
        page.copy_from_slice(buf);
        self.writes += 1;
        Ok(())
    }

    fn allocate_page(&mut self) -> io::Result<PageId> {
        self.pages.push(crate::page::zeroed_page());
        Ok(self.pages.len() as PageId - 1)
    }

    fn num_pages(&self) -> u32 {
        self.pages.len() as u32
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}
