//! Buffer pool behaviour tests. Written before the implementation.

use mvdb_storage::{BufferPool, FilePager, MemPager, Pager, PoolStats, PAGE_SIZE};
use proptest::prelude::*;
use std::collections::HashMap;

fn pool(pages: u32, capacity: usize) -> BufferPool<MemPager> {
    BufferPool::new(MemPager::with_pages(pages), capacity)
}

#[test]
fn second_read_is_a_hit_and_does_no_io() {
    let mut bp = pool(4, 2);
    bp.read_page(1, |_| ()).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    assert_eq!(bp.pager().reads, 1);
    let s = bp.stats();
    assert_eq!((s.hits, s.misses, s.evictions), (1, 1, 0));
}

#[test]
fn evicts_least_recently_used() {
    let mut bp = pool(4, 2);
    bp.read_page(0, |_| ()).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    bp.read_page(0, |_| ()).unwrap(); // 0 is now more recent than 1
    bp.read_page(2, |_| ()).unwrap(); // must evict 1, not 0
    assert_eq!(bp.stats().evictions, 1);

    let reads = bp.pager().reads;
    bp.read_page(0, |_| ()).unwrap();
    assert_eq!(bp.pager().reads, reads, "page 0 should still be cached");
    bp.read_page(1, |_| ()).unwrap();
    assert_eq!(
        bp.pager().reads,
        reads + 1,
        "page 1 should have been evicted"
    );
}

#[test]
fn never_holds_more_than_capacity() {
    let mut bp = pool(10, 3);
    for id in 0..10 {
        bp.read_page(id, |_| ()).unwrap();
    }
    assert_eq!(bp.stats().evictions, 7);
}

#[test]
fn dirty_page_written_back_on_eviction() {
    let mut bp = pool(3, 1);
    bp.write_page(0, |p| p[0] = 42).unwrap();
    assert_eq!(bp.pager().writes, 0, "writes are lazy");
    bp.read_page(1, |_| ()).unwrap(); // evicts dirty page 0
    assert_eq!(bp.pager().writes, 1);
    assert_eq!(bp.pager().peek(0)[0], 42);
    assert_eq!(bp.stats().dirty_writebacks, 1);
}

#[test]
fn clean_page_not_written_on_eviction() {
    let mut bp = pool(3, 1);
    bp.read_page(0, |_| ()).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    bp.read_page(2, |_| ()).unwrap();
    assert_eq!(bp.pager().writes, 0);
    assert_eq!(bp.stats().dirty_writebacks, 0);
}

#[test]
fn written_data_reads_back_after_eviction() {
    let mut bp = pool(3, 1);
    bp.write_page(0, |p| p[PAGE_SIZE - 1] = 7).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    let v = bp.read_page(0, |p| p[PAGE_SIZE - 1]).unwrap();
    assert_eq!(v, 7);
}

#[test]
fn flush_all_writes_each_dirty_page_once() {
    let mut bp = pool(3, 3);
    bp.write_page(0, |p| p[0] = 1).unwrap();
    bp.write_page(2, |p| p[0] = 2).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    bp.flush_all().unwrap();
    assert_eq!(bp.pager().writes, 2);
    bp.flush_all().unwrap();
    assert_eq!(bp.pager().writes, 2, "pages are clean after a flush");
}

#[test]
fn failed_read_leaves_pool_usable() {
    let mut bp = pool(2, 2);
    bp.read_page(0, |_| ()).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    assert!(bp.read_page(99, |_| ()).is_err());
    // Both cached pages must still be there, and the pool must not have
    // lost a frame.
    let before = bp.stats();
    bp.read_page(0, |_| ()).unwrap();
    bp.read_page(1, |_| ()).unwrap();
    assert_eq!(bp.stats().hits, before.hits + 2);
}

#[test]
fn new_page_is_zeroed_and_usable() {
    let mut bp = pool(0, 2);
    let id = bp.new_page().unwrap();
    assert_eq!(id, 0);
    assert!(bp.read_page(id, |p| p.iter().all(|&b| b == 0)).unwrap());
    bp.write_page(id, |p| p[10] = 5).unwrap();
    assert_eq!(bp.read_page(id, |p| p[10]).unwrap(), 5);
}

#[test]
fn data_survives_reopen_with_file_pager() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mvdb");
    {
        let mut bp = BufferPool::new(FilePager::open(&path).unwrap(), 2);
        for i in 0..5u8 {
            let id = bp.new_page().unwrap();
            bp.write_page(id, |p| p[..4].copy_from_slice(&[i; 4]))
                .unwrap();
        }
        bp.into_pager().unwrap();
    }
    let mut bp = BufferPool::new(FilePager::open(&path).unwrap(), 2);
    assert_eq!(bp.num_pages(), 5);
    for i in 0..5u8 {
        assert_eq!(bp.read_page(i as u32, |p| p[3]).unwrap(), i);
    }
}

#[test]
fn hit_rate() {
    let s = PoolStats {
        hits: 3,
        misses: 1,
        ..Default::default()
    };
    assert!((s.hit_rate() - 0.75).abs() < 1e-9);
    assert_eq!(PoolStats::default().hit_rate(), 0.0);
}

proptest! {
    /// Fuzz: random reads and writes through a tiny pool must behave exactly
    /// like a HashMap<page, byte>, and after a flush the "disk" must match.
    #[test]
    fn pool_matches_model(
        capacity in 1usize..5,
        ops in prop::collection::vec((0u32..8, prop::option::of(any::<u8>())), 0..300),
    ) {
        let mut bp = pool(8, capacity);
        let mut model: HashMap<u32, u8> = HashMap::new();
        for (id, write) in ops {
            match write {
                Some(v) => {
                    bp.write_page(id, |p| p[(id as usize) * 7] = v).unwrap();
                    model.insert(id, v);
                }
                None => {
                    let got = bp.read_page(id, |p| p[(id as usize) * 7]).unwrap();
                    prop_assert_eq!(got, *model.get(&id).unwrap_or(&0));
                }
            }
        }
        let pager = bp.into_pager().unwrap();
        for id in 0..8u32 {
            prop_assert_eq!(pager.peek(id)[(id as usize) * 7], *model.get(&id).unwrap_or(&0));
        }
        prop_assert!(pager.num_pages() == 8);
    }
}
