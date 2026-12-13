//! Pager tests (file-backed).

use mvdb_storage::{FilePager, Pager, PAGE_SIZE};

#[test]
fn new_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let p = FilePager::open(dir.path().join("a.mvdb")).unwrap();
    assert_eq!(p.num_pages(), 0);
}

#[test]
fn allocate_write_read_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = FilePager::open(dir.path().join("a.mvdb")).unwrap();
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
    let mut p = FilePager::open(dir.path().join("a.mvdb")).unwrap();
    let mut buf = [0u8; PAGE_SIZE];
    assert!(p.read_page(0, &mut buf).is_err());
    assert!(p.write_page(0, &buf).is_err());
}

#[test]
fn reopen_keeps_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let mut p = FilePager::open(&path).unwrap();
        for i in 0..3u8 {
            let id = p.allocate_page().unwrap();
            p.write_page(id, &[i; PAGE_SIZE]).unwrap();
        }
        p.sync().unwrap();
    }
    let mut p = FilePager::open(&path).unwrap();
    assert_eq!(p.num_pages(), 3);
    let mut buf = [0u8; PAGE_SIZE];
    p.read_page(2, &mut buf).unwrap();
    assert!(buf.iter().all(|&x| x == 2));
}

#[test]
fn rejects_torn_file_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    std::fs::write(&path, [0u8; 100]).unwrap();
    assert!(FilePager::open(&path).is_err());
}
