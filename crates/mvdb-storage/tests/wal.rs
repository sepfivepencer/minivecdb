//! WAL pager: commit, rollback, recovery from torn and uncommitted tails.

use std::fs::OpenOptions;
use std::io::Write;

use mvdb_storage::wal::wal_path;
use mvdb_storage::{Pager, WalPager, PAGE_SIZE};

fn page(b: u8) -> [u8; PAGE_SIZE] {
    [b; PAGE_SIZE]
}

fn read(p: &mut WalPager, id: u32) -> u8 {
    let mut buf = [0u8; PAGE_SIZE];
    p.read_page(id, &mut buf).unwrap();
    assert!(buf.iter().all(|&x| x == buf[0]), "page {id} is torn");
    buf[0]
}

#[test]
fn committed_writes_survive_reopen_without_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let mut p = WalPager::open(&path).unwrap();
        for i in 0..3u8 {
            let id = p.allocate_page().unwrap();
            p.write_page(id, &page(i + 1)).unwrap();
        }
        p.commit().unwrap();
        p.write_page(1, &page(9)).unwrap();
        p.commit().unwrap();
        // Simulate a crash: no checkpoint, the db file is still empty.
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }
    let mut p = WalPager::open(&path).unwrap();
    assert_eq!(p.stats().recovered_commits, 2);
    assert_eq!(p.num_pages(), 3);
    assert_eq!(
        (read(&mut p, 0), read(&mut p, 1), read(&mut p, 2)),
        (1, 9, 3)
    );
    // Recovery checkpointed: data is now in the db file, WAL is empty.
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        3 * PAGE_SIZE as u64
    );
    assert_eq!(p.wal_pages(), 0);
}

#[test]
fn uncommitted_writes_are_lost_on_crash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    {
        let mut p = WalPager::open(&path).unwrap();
        let id = p.allocate_page().unwrap();
        p.write_page(id, &page(1)).unwrap();
        p.commit().unwrap();
        p.write_page(id, &page(2)).unwrap();
        let id2 = p.allocate_page().unwrap();
        p.write_page(id2, &page(3)).unwrap();
        // crash before commit
    }
    let mut p = WalPager::open(&path).unwrap();
    assert_eq!(p.num_pages(), 1);
    assert_eq!(read(&mut p, 0), 1);
}

#[test]
fn rollback_restores_committed_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = WalPager::open(dir.path().join("a.mvdb")).unwrap();
    let id = p.allocate_page().unwrap();
    p.write_page(id, &page(1)).unwrap();
    p.commit().unwrap();
    p.write_page(id, &page(2)).unwrap();
    p.allocate_page().unwrap();
    assert_eq!(read(&mut p, 0), 2, "a transaction sees its own writes");
    p.rollback().unwrap();
    assert_eq!(p.num_pages(), 1);
    assert_eq!(read(&mut p, 0), 1);
    // The log keeps working after a rollback.
    p.write_page(id, &page(4)).unwrap();
    p.commit().unwrap();
    assert_eq!(read(&mut p, 0), 4);
}

#[test]
fn torn_tail_is_ignored_at_every_cut_point() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    let wal = wal_path(&path);
    // Build a WAL with two committed transactions, without checkpointing.
    {
        let mut p = WalPager::open(&path).unwrap();
        let id = p.allocate_page().unwrap();
        p.write_page(id, &page(1)).unwrap();
        p.commit().unwrap();
        p.write_page(id, &page(2)).unwrap();
        p.commit().unwrap();
    }
    let full = std::fs::read(&wal).unwrap();
    let frame = 32 + PAGE_SIZE;
    let first_commit_end = 32 + frame + 32;
    // Cut the log at many byte offsets. Before the first commit frame is
    // complete there is no data; after it, page 0 must be exactly 1 until
    // the second commit frame is complete, then exactly 2.
    for cut in (32..=full.len()).step_by(509).chain([
        first_commit_end - 1,
        first_commit_end,
        full.len() - 1,
    ]) {
        std::fs::write(&path, b"").unwrap();
        std::fs::write(&wal, &full[..cut]).unwrap();
        let mut p = WalPager::open(&path).unwrap();
        let want = if cut < first_commit_end {
            None
        } else if cut < full.len() {
            Some(1)
        } else {
            Some(2)
        };
        match want {
            None => assert_eq!(p.num_pages(), 0, "cut {cut}"),
            Some(v) => assert_eq!(read(&mut p, 0), v, "cut {cut}"),
        }
    }
}

#[test]
fn corrupt_byte_stops_replay_at_that_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    let wal = wal_path(&path);
    {
        let mut p = WalPager::open(&path).unwrap();
        let id = p.allocate_page().unwrap();
        p.write_page(id, &page(1)).unwrap();
        p.commit().unwrap();
        p.write_page(id, &page(2)).unwrap();
        p.commit().unwrap();
    }
    let mut bytes = std::fs::read(&wal).unwrap();
    let second_page_data = 32 + (32 + PAGE_SIZE) + 32 + 32 + 100;
    bytes[second_page_data] ^= 0xFF;
    std::fs::write(&wal, &bytes).unwrap();
    let mut p = WalPager::open(&path).unwrap();
    assert_eq!(read(&mut p, 0), 1);
}

#[test]
fn garbage_after_checkpoint_from_old_generation_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.mvdb");
    let wal = wal_path(&path);
    let old_wal;
    {
        let mut p = WalPager::open(&path).unwrap();
        let id = p.allocate_page().unwrap();
        p.write_page(id, &page(1)).unwrap();
        p.commit().unwrap();
        old_wal = std::fs::read(&wal).unwrap();
        p.checkpoint().unwrap();
        p.write_page(id, &page(2)).unwrap();
        p.commit().unwrap();
        p.checkpoint().unwrap();
    }
    // Simulate a crash after the new header was written but before the
    // truncate: new header followed by frames of the old generation.
    let new_header = std::fs::read(&wal).unwrap();
    let mut f = OpenOptions::new().write(true).open(&wal).unwrap();
    f.write_all(&new_header[..32]).unwrap();
    f.write_all(&old_wal[32..]).unwrap();
    drop(f);
    let mut p = WalPager::open(&path).unwrap();
    assert_eq!(read(&mut p, 0), 2, "old-salt frames must not be replayed");
}
