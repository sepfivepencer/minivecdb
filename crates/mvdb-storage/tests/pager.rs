//! Pager tests, run against both file-backed pagers.

use std::io;
use std::path::Path;

use mvdb_storage::{FilePager, MmapPager, Pager, PAGE_SIZE};

fn file(p: &Path) -> io::Result<FilePager> {
    FilePager::open(p)
}

fn mmap(p: &Path) -> io::Result<MmapPager> {
    MmapPager::open(p)
}

macro_rules! pager_tests {
    ($modname:ident, $open:expr) => {
        mod $modname {
            use super::*;

            #[test]
            fn new_file_is_empty() {
                let dir = tempfile::tempdir().unwrap();
                let p = $open(&dir.path().join("a.mvdb")).unwrap();
                assert_eq!(p.num_pages(), 0);
            }

            #[test]
            fn allocate_write_read_roundtrip() {
                let dir = tempfile::tempdir().unwrap();
                let mut p = $open(&dir.path().join("a.mvdb")).unwrap();
                let a = p.allocate_page().unwrap();
                let b = p.allocate_page().unwrap();
                assert_eq!((a, b), (0, 1));

                let mut page = [0u8; PAGE_SIZE];
                page[0] = 0xAB;
                page[PAGE_SIZE - 1] = 0xCD;
                p.write_page(b, &page).unwrap();

                let mut out = [0xFFu8; PAGE_SIZE];
                p.read_page(a, &mut out).unwrap();
                assert!(out.iter().all(|&x| x == 0), "fresh page must be zeroed");
                p.read_page(b, &mut out).unwrap();
                assert_eq!((out[0], out[PAGE_SIZE - 1]), (0xAB, 0xCD));
            }

            #[test]
            fn out_of_range_is_an_error() {
                let dir = tempfile::tempdir().unwrap();
                let mut p = $open(&dir.path().join("a.mvdb")).unwrap();
                let mut buf = [0u8; PAGE_SIZE];
                assert!(p.read_page(0, &mut buf).is_err());
                assert!(p.write_page(0, &buf).is_err());
            }

            #[test]
            fn reopen_keeps_pages() {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("a.mvdb");
                {
                    // Enough pages to force the mmap pager to remap a few times.
                    let mut p = $open(&path).unwrap();
                    for i in 0..100u8 {
                        let id = p.allocate_page().unwrap();
                        p.write_page(id, &[i; PAGE_SIZE]).unwrap();
                    }
                    p.sync().unwrap();
                }
                let mut p = $open(&path).unwrap();
                assert_eq!(p.num_pages(), 100);
                let mut buf = [0u8; PAGE_SIZE];
                for i in [0u8, 17, 99] {
                    p.read_page(i as u32, &mut buf).unwrap();
                    assert!(buf.iter().all(|&x| x == i));
                }
            }

            #[test]
            fn rejects_torn_file_length() {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("a.mvdb");
                std::fs::write(&path, [0u8; 100]).unwrap();
                assert!($open(&path).is_err());
            }
        }
    };
}

pager_tests!(pread, file);
pager_tests!(mmap, mmap);

#[test]
fn both_pagers_read_the_same_file_format() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let mut p = MmapPager::open(&path).unwrap();
        let id = p.allocate_page().unwrap();
        p.write_page(id, &[7; PAGE_SIZE]).unwrap();
        p.sync().unwrap();
    }
    let mut p = FilePager::open(&path).unwrap();
    let mut buf = [0u8; PAGE_SIZE];
    p.read_page(0, &mut buf).unwrap();
    assert_eq!(buf[4095], 7);
}
