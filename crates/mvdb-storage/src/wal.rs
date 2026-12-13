//! Write-ahead log pager.
//!
//! [`WalPager`] implements [`Pager`] on top of two files:
//!
//! - the **database file** (`x.mvdb`), which only ever holds committed data;
//! - the **WAL** (`x.mvdb-wal`), an append-only log of page images.
//!
//! Writes never touch the database file directly. `write_page` appends a
//! *page frame* (page id + full page image) to the WAL. `commit` appends a
//! *commit frame* and fsyncs the WAL: that fsync is the moment the
//! transaction becomes durable. `read_page` returns the newest copy of a page:
//! from the WAL if it has one, otherwise from the database file.
//!
//! A **checkpoint** copies the newest committed image of every page in the
//! WAL into the database file, fsyncs it, and then empties the WAL.
//!
//! **Recovery** (on open) scans the WAL from the start. Each frame carries a
//! checksum chained from the previous frame and the WAL's random *salt*, so a
//! torn or stale frame breaks the chain and the scan stops there. Page frames
//! after the last commit frame belong to a transaction that never committed
//! and are thrown away. Then a checkpoint runs.
//!
//! Relation to ARIES: the WAL rule ("log before data") holds because the
//! database file is written only during a checkpoint, from already-durable
//! log records. Because uncommitted data never reaches the database file
//! (a "no-steal" policy towards that file), recovery needs only a redo pass
//! and no undo pass. The price is that the WAL must hold every page a
//! transaction dirties until the next checkpoint. Frame offsets play the role
//! of LSNs.
//!
//! WAL layout (little endian):
//!
//! ```text
//! header (32 B): magic "MVDBWAL1" | salt u64 | page_size u32 | 12 B zero
//! frame  (32 B header [+ PAGE_SIZE data for page frames]):
//!   kind u32 (1 = page, 2 = commit) | page_id u32 | db_pages u32 | 0 u32
//!   | salt u64 | checksum u64
//! ```

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::page::{page_offset, PageBuf, PageId, PAGE_SIZE};
use crate::pager::{read_at, write_at, Pager};

const WAL_MAGIC: [u8; 8] = *b"MVDBWAL1";
const WAL_HEADER: u64 = 32;
const FRAME_HEADER: usize = 32;
const KIND_PAGE: u32 = 1;
const KIND_COMMIT: u32 = 2;

/// Counters exposed for tests and benchmarks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WalStats {
    /// Page frames appended.
    pub frames: u64,
    /// Commits made durable.
    pub commits: u64,
    /// Checkpoints completed.
    pub checkpoints: u64,
    /// Committed transactions replayed by recovery on open.
    pub recovered_commits: u64,
}

/// A [`Pager`] that logs every write to a WAL before it reaches the
/// database file.
#[derive(Debug)]
pub struct WalPager {
    db: File,
    wal: File,
    wal_path: PathBuf,
    salt: u64,
    /// Pages physically present in the database file.
    db_file_pages: u32,
    /// Committed state: newest WAL offset of each page's image, page count.
    committed: HashMap<PageId, u64>,
    committed_pages: u32,
    committed_end: u64,
    committed_checksum: u64,
    /// Uncommitted state of the running transaction.
    pending: HashMap<PageId, u64>,
    num_pages: u32,
    end: u64,
    checksum: u64,
    stats: WalStats,
}

/// Chained checksum: mixes the previous value, the salt and every 8-byte
/// word of `parts`. Not cryptographic; it only has to catch torn writes and
/// leftovers from an older WAL generation.
fn checksum(prev: u64, parts: &[&[u8]]) -> u64 {
    let mut h = prev ^ 0x9E37_79B9_7F4A_7C15;
    for part in parts {
        for chunk in part.chunks(8) {
            let mut w = [0u8; 8];
            w[..chunk.len()].copy_from_slice(chunk);
            h = (h ^ u64::from_le_bytes(w))
                .wrapping_mul(0x100_0000_01B3)
                .rotate_left(29);
        }
    }
    h
}

fn new_salt() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // Mix in the address of a stack variable for a bit more entropy.
    let x = 0u8;
    checksum(t, &[&(std::ptr::addr_of!(x) as u64).to_le_bytes()]) | 1
}

fn frame_header(kind: u32, page_id: PageId, db_pages: u32, salt: u64) -> [u8; FRAME_HEADER] {
    let mut h = [0u8; FRAME_HEADER];
    h[0..4].copy_from_slice(&kind.to_le_bytes());
    h[4..8].copy_from_slice(&page_id.to_le_bytes());
    h[8..12].copy_from_slice(&db_pages.to_le_bytes());
    h[16..24].copy_from_slice(&salt.to_le_bytes());
    h
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Path of the WAL that belongs to database file `db`.
pub fn wal_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push("-wal");
    PathBuf::from(s)
}

impl WalPager {
    /// Open (or create) a database file and its WAL, running crash recovery
    /// if the WAL holds committed transactions.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let open = |p: &Path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(p)
        };
        let db = open(path)?;
        let len = db.metadata()?.len();
        if len % PAGE_SIZE as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("database length {len} is not a multiple of the page size"),
            ));
        }
        let db_file_pages = (len / PAGE_SIZE as u64) as u32;
        let wal_path = wal_path(path);
        let wal = open(&wal_path)?;
        let mut p = Self {
            db,
            wal,
            wal_path,
            salt: 0,
            db_file_pages,
            committed: HashMap::new(),
            committed_pages: db_file_pages,
            committed_end: WAL_HEADER,
            committed_checksum: 0,
            pending: HashMap::new(),
            num_pages: db_file_pages,
            end: WAL_HEADER,
            checksum: 0,
            stats: WalStats::default(),
        };
        p.recover()?;
        Ok(p)
    }

    /// Scan the WAL, rebuild the committed page index, drop any torn or
    /// uncommitted tail, then checkpoint.
    fn recover(&mut self) -> io::Result<()> {
        let wal_len = self.wal.metadata()?.len();
        let mut hdr = [0u8; WAL_HEADER as usize];
        let valid_header = wal_len >= WAL_HEADER
            && read_at(&self.wal, &mut hdr, 0).is_ok()
            && hdr[..8] == WAL_MAGIC
            && u32_at(&hdr, 16) as usize == PAGE_SIZE;
        if !valid_header {
            return self.reset_wal();
        }
        self.salt = u64_at(&hdr, 8);
        self.checksum = self.salt;
        self.committed_checksum = self.salt;

        let mut off = WAL_HEADER;
        let mut fh = [0u8; FRAME_HEADER];
        let mut data = [0u8; PAGE_SIZE];
        let mut pending = HashMap::new();
        loop {
            if off + FRAME_HEADER as u64 > wal_len || read_at(&self.wal, &mut fh, off).is_err() {
                break;
            }
            let kind = u32_at(&fh, 0);
            if u64_at(&fh, 16) != self.salt {
                break; // frame from an older WAL generation
            }
            let body: &[u8] = match kind {
                KIND_PAGE => {
                    if off + (FRAME_HEADER + PAGE_SIZE) as u64 > wal_len
                        || read_at(&self.wal, &mut data, off + FRAME_HEADER as u64).is_err()
                    {
                        break;
                    }
                    &data
                }
                KIND_COMMIT => &[],
                _ => break,
            };
            let sum = checksum(self.checksum, &[&fh[..24], body]);
            if sum != u64_at(&fh, 24) {
                break; // torn write
            }
            self.checksum = sum;
            let page_id = u32_at(&fh, 4);
            if kind == KIND_PAGE {
                pending.insert(page_id, off);
                off += (FRAME_HEADER + PAGE_SIZE) as u64;
            } else {
                off += FRAME_HEADER as u64;
                self.committed.extend(pending.drain());
                self.committed_pages = u32_at(&fh, 8);
                self.committed_end = off;
                self.committed_checksum = self.checksum;
                self.stats.recovered_commits += 1;
            }
        }
        // Forget the uncommitted tail.
        self.num_pages = self.committed_pages;
        self.end = self.committed_end;
        self.checksum = self.committed_checksum;
        if self.committed.is_empty() && self.stats.recovered_commits == 0 {
            if wal_len > WAL_HEADER {
                self.wal.set_len(WAL_HEADER)?;
                self.wal.sync_all()?;
            }
            return Ok(());
        }
        self.checkpoint()
    }

    /// Start a fresh, empty WAL with a new salt.
    fn reset_wal(&mut self) -> io::Result<()> {
        self.salt = new_salt();
        let mut hdr = [0u8; WAL_HEADER as usize];
        hdr[..8].copy_from_slice(&WAL_MAGIC);
        hdr[8..16].copy_from_slice(&self.salt.to_le_bytes());
        hdr[16..20].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        // Header first: from now on old frames carry the wrong salt and are
        // ignored even if the truncate below never happens.
        write_at(&self.wal, &hdr, 0)?;
        self.wal.sync_all()?;
        self.wal.set_len(WAL_HEADER)?;
        self.wal.sync_all()?;
        self.committed.clear();
        self.pending.clear();
        self.end = WAL_HEADER;
        self.committed_end = WAL_HEADER;
        self.checksum = self.salt;
        self.committed_checksum = self.salt;
        Ok(())
    }

    fn append(
        &mut self,
        kind: u32,
        page_id: PageId,
        db_pages: u32,
        body: &[u8],
    ) -> io::Result<u64> {
        let mut h = frame_header(kind, page_id, db_pages, self.salt);
        let sum = checksum(self.checksum, &[&h[..24], body]);
        h[24..32].copy_from_slice(&sum.to_le_bytes());
        let off = self.end;
        write_at(&self.wal, &h, off)?;
        if !body.is_empty() {
            write_at(&self.wal, body, off + FRAME_HEADER as u64)?;
        }
        self.end = off + (FRAME_HEADER + body.len()) as u64;
        self.checksum = sum;
        Ok(off)
    }

    /// Make everything written since the last commit durable.
    pub fn commit(&mut self) -> io::Result<()> {
        if self.pending.is_empty() && self.num_pages == self.committed_pages {
            return Ok(()); // read-only transaction
        }
        self.append(KIND_COMMIT, 0, self.num_pages, &[])?;
        self.wal.sync_data()?;
        self.committed.extend(self.pending.drain());
        self.committed_pages = self.num_pages;
        self.committed_end = self.end;
        self.committed_checksum = self.checksum;
        self.stats.commits += 1;
        Ok(())
    }

    /// Throw away everything written since the last commit.
    pub fn rollback(&mut self) -> io::Result<()> {
        self.pending.clear();
        self.num_pages = self.committed_pages;
        self.end = self.committed_end;
        self.checksum = self.committed_checksum;
        // Not required for correctness (the next frame overwrites it, and
        // recovery ignores frames after the last commit), but keeps the file
        // small.
        self.wal.set_len(self.end)
    }

    /// Copy committed pages from the WAL into the database file, then empty
    /// the WAL. Must be called with no uncommitted writes.
    pub fn checkpoint(&mut self) -> io::Result<()> {
        assert!(
            self.pending.is_empty(),
            "checkpoint with an open transaction"
        );
        let mut buf = [0u8; PAGE_SIZE];
        let mut pages: Vec<_> = self.committed.iter().map(|(&p, &o)| (p, o)).collect();
        pages.sort_unstable(); // sequential writes into the db file
        for (page, off) in pages {
            if page < self.committed_pages {
                read_at(&self.wal, &mut buf, off + FRAME_HEADER as u64)?;
                write_at(&self.db, &buf, page_offset(page))?;
            }
        }
        self.db.set_len(page_offset(self.committed_pages))?;
        self.db.sync_all()?;
        self.db_file_pages = self.committed_pages;
        self.reset_wal()?;
        self.stats.checkpoints += 1;
        Ok(())
    }

    /// Bytes currently in the WAL (including uncommitted frames).
    pub fn wal_len(&self) -> u64 {
        self.end
    }

    /// Number of distinct pages held in the WAL (committed).
    pub fn wal_pages(&self) -> usize {
        self.committed.len()
    }

    /// True if there are writes since the last commit.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.num_pages != self.committed_pages
    }

    /// Counters.
    pub fn stats(&self) -> WalStats {
        self.stats
    }

    /// Path of the WAL file.
    pub fn wal_file(&self) -> &Path {
        &self.wal_path
    }
}

impl Pager for WalPager {
    fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("page {id} out of range (file has {} pages)", self.num_pages),
            ));
        }
        if let Some(&off) = self.pending.get(&id).or_else(|| self.committed.get(&id)) {
            read_at(&self.wal, buf, off + FRAME_HEADER as u64)
        } else if id < self.db_file_pages {
            read_at(&self.db, buf, page_offset(id))
        } else {
            buf.fill(0); // allocated but never written
            Ok(())
        }
    }

    fn write_page(&mut self, id: PageId, buf: &PageBuf) -> io::Result<()> {
        if id >= self.num_pages {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("page {id} out of range (file has {} pages)", self.num_pages),
            ));
        }
        let off = self.append(KIND_PAGE, id, 0, buf)?;
        self.pending.insert(id, off);
        self.stats.frames += 1;
        Ok(())
    }

    fn allocate_page(&mut self) -> io::Result<PageId> {
        let id = self.num_pages;
        self.num_pages += 1;
        Ok(id)
    }

    fn num_pages(&self) -> u32 {
        self.num_pages
    }

    /// For a WAL pager, "make durable" means commit.
    fn sync(&mut self) -> io::Result<()> {
        self.commit()
    }
}
