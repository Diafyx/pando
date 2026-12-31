//! Unit tests of the parts of `durable.rs` that the public API cannot
//! reach: the page cache, the error conversions, and the arms of the node
//! helpers that a well-formed tree never takes. The store itself is tested
//! through its public API in `crates/pando-db/tests/durable*.rs`.

use std::error::Error as _;

use super::*;

fn ptr(slot: u64, crc: u32) -> Ptr {
    Ptr {
        slot: Slot(slot),
        crc,
    }
}

fn page(fill: u8) -> Cached {
    Cached::Page(Arc::new([fill; PAGE_SIZE]))
}

fn fill_of(cached: Option<Cached>) -> Option<u8> {
    match cached? {
        Cached::Page(page) => Some(page[0]),
        Cached::Node(_) => None,
    }
}

#[test]
fn cache_checks_the_checksum_and_counts_hits() {
    let mut cache = Cache::new(4);
    cache.insert(ptr(2, 7), page(1));
    assert_eq!(fill_of(cache.get(ptr(2, 7))), Some(1));
    // Same slot, other checksum: a miss, never the cached bytes.
    assert_eq!(fill_of(cache.get(ptr(2, 8))), None);
    assert_eq!(fill_of(cache.get(ptr(3, 7))), None);
    // Inserting the same slot again replaces it.
    cache.insert(ptr(2, 8), page(2));
    assert_eq!(fill_of(cache.get(ptr(2, 8))), Some(2));
    let stats = cache.stats();
    assert_eq!((stats.entries, stats.capacity), (1, 4));
    assert_eq!((stats.hits, stats.misses), (2, 2));
}

#[test]
fn cache_evicts_with_a_second_chance() {
    let mut cache = Cache::new(3);
    for slot in 2..5 {
        cache.insert(ptr(slot, 0), page(u8::try_from(slot).unwrap()));
    }
    // Slots 2 and 3 are used, so the clock passes them and evicts 4.
    cache.get(ptr(2, 0));
    cache.get(ptr(3, 0));
    cache.insert(ptr(5, 0), page(5));
    assert!(cache.get(ptr(4, 0)).is_none());
    for slot in [2, 3, 5] {
        assert!(cache.get(ptr(slot, 0)).is_some(), "slot {slot}");
    }
    assert_eq!(cache.stats().entries, 3);
    // Every entry is used now: a full turn clears them, then the hand
    // evicts where it started.
    cache.insert(ptr(6, 0), page(6));
    assert_eq!(cache.stats().entries, 3);
    assert!(cache.get(ptr(6, 0)).is_some());
}

#[test]
fn cache_remove_keeps_the_index_right() {
    let mut cache = Cache::new(3);
    for slot in 2..5 {
        cache.insert(ptr(slot, 0), page(u8::try_from(slot).unwrap()));
    }
    cache.hand = 2;
    // Removing slot 2 moves the last entry (slot 4) into its place.
    cache.remove(2);
    cache.remove(9);
    assert_eq!(cache.hand, 0);
    assert!(cache.get(ptr(2, 0)).is_none());
    assert_eq!(fill_of(cache.get(ptr(4, 0))), Some(4));
    assert_eq!(fill_of(cache.get(ptr(3, 0))), Some(3));
    // Removing the last entry moves nothing.
    cache.remove(3);
    assert_eq!(fill_of(cache.get(ptr(4, 0))), Some(4));
    cache.remove(4);
    assert_eq!(cache.stats().entries, 0);
}

#[test]
fn cache_capacity_can_shrink_to_nothing() {
    let mut cache = Cache::new(3);
    for slot in 2..5 {
        cache.insert(ptr(slot, 0), page(1));
    }
    cache.set_capacity(1);
    assert_eq!(cache.stats().entries, 1);
    assert!(cache.get(ptr(2, 0)).is_some());
    assert!(cache.get(ptr(3, 0)).is_none());
    cache.set_capacity(0);
    cache.insert(ptr(7, 0), page(1));
    assert_eq!(cache.stats().entries, 0);
    assert!(cache.get(ptr(7, 0)).is_none());
}

#[test]
fn errors_display_and_chain() {
    let page = StoreError::from(pagemap::Error::PageZero);
    assert_eq!(page.to_string(), "page 0 does not exist, pages start at 1");
    assert!(page.source().is_some());
    let io = StoreError::from(io::Error::other("disk on fire"));
    assert_eq!(io.to_string(), "IO error: disk on fire");
    assert!(io.source().is_some());
    let corrupt = StoreError::Corrupt("slot 9".to_owned());
    assert_eq!(corrupt.to_string(), "corrupt store file: slot 9");
    assert!(corrupt.source().is_none());
    assert_eq!(
        StoreError::Poisoned.to_string(),
        "a commit failed, so the store must be reopened"
    );
    assert!(StoreError::Poisoned.source().is_none());
    let exhausted = StoreError::Exhausted("branch ids");
    assert_eq!(exhausted.to_string(), "the store has no branch ids left");
    assert!(exhausted.source().is_none());
}

#[test]
fn space_errors_become_io_or_corrupt() {
    match StoreError::from(SpaceError::FileFull) {
        StoreError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::StorageFull),
        other => panic!("{other:?}"),
    }
    match StoreError::from(SpaceError::NotLive(Slot(5))) {
        StoreError::Corrupt(what) => {
            assert_eq!(what, "slot accounting failed: slot 5 has no references");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn node_helpers_on_the_wrong_kind_find_nothing() {
    let leaf = Node::empty(1);
    let inner = Node::empty(2);
    assert!(leaf.node_child(0).is_none());
    assert!(inner.page_child(0).is_none());
    assert!(leaf.is_empty() && inner.is_empty());
    let leaf = Loaded::Mem(Arc::new(leaf));
    assert!(leaf.is_leaf());
    assert!(leaf.node_child(0).is_none());
}

#[test]
fn links_compare_by_identity() {
    let a = Arc::new([1; PAGE_SIZE]);
    let disk: Link<Page> = Link::Disk(ptr(2, 1));
    let mem = Link::Mem(Arc::clone(&a));
    assert!(disk.same(&Link::Disk(ptr(2, 1))));
    assert!(!disk.same(&Link::Disk(ptr(3, 1))));
    assert!(mem.same(&Link::Mem(a)));
    assert!(!mem.same(&Link::Mem(Arc::new([1; PAGE_SIZE]))));
    assert!(!mem.same(&disk));
}

#[test]
fn tree_shape_helpers() {
    assert_eq!(height_for(0), 1);
    assert_eq!(height_for(255), 1);
    assert_eq!(height_for(256), 2);
    assert_eq!(height_for(u32::MAX), 4);
    assert!(fits(255, 1) && !fits(256, 1) && fits(u32::MAX, 4) && !fits(0, 0));
    assert_eq!(index(0x0403_0201, 3), 3);
    assert_eq!(child_base(0x10, 2, 2), 0x210);
    assert_eq!(kind_name(3), "map node of height 3");
}

/// A file that is all zeros and never fails, for [`Disk`] tests.
struct Zeros;

impl File for Zeros {
    fn read_exact_at(&self, buf: &mut [u8], _: u64) -> io::Result<()> {
        buf.fill(0);
        Ok(())
    }
    fn write_all_at(&self, _: &[u8], _: u64) -> io::Result<()> {
        Ok(())
    }
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(0)
    }
    fn set_len(&self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_pointer_past_the_slot_count_is_corrupt_on_every_read() {
    // Open checks every pointer it walks, so this check in the read path
    // is a second line that only a bug could reach.
    let disk = Disk::new(Zeros, 4);
    let what = match disk.page(ptr(4, 0)) {
        Err(StoreError::Corrupt(what)) => what,
        other => panic!("{:?}", other.map(|_| ())),
    };
    assert_eq!(
        what,
        "a pointer to data page slot 4 is past the slot count 4"
    );
    // Slot 3 is in range; the zeros pass a checksum of zeros.
    let zeros = crc32c(&[0; PAGE_SIZE]);
    assert_eq!(disk.page(ptr(3, zeros)).unwrap()[0], 0);
    assert!(Zeros.write_all_at(&[], 0).is_ok() && Zeros.sync().is_ok());
    assert!(Zeros.len().is_ok() && Zeros.set_len(0).is_ok());
}
