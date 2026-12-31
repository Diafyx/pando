//! The durable store's public API: what each call does and how it fails,
//! on an in-memory disk. The model test (`durable_model.rs`) checks random
//! sequences; these name the cases.

mod memdisk;

use std::io;

use memdisk::{Call, Effect, MemDisk, data, dump};
use pando::io::{Dir, Storage};
use pando::pagemap::{BranchId, Error, PAGE_SIZE, Page, PageNo, SnapshotId};
use pando::store::Generation;
use pando::store::durable::{DEFAULT_CACHE_SLOTS, DurableStore, StoreError};

const FILE: &str = "store";

fn new_store() -> (MemDisk, DurableStore<MemDisk>) {
    let disk = MemDisk::new();
    let store = DurableStore::create(disk.clone(), FILE).unwrap();
    (disk, store)
}

fn read(store: &DurableStore<MemDisk>, b: BranchId, p: PageNo) -> Option<Page> {
    let mut buf = [0xAA; PAGE_SIZE];
    store.read(b, p, &mut buf).unwrap().then_some(buf)
}

fn is_page_error(r: Result<impl std::fmt::Debug, StoreError>, want: &Error) -> bool {
    matches!(r, Err(StoreError::Page(e)) if e == *want)
}

#[test]
fn a_new_store_is_empty_at_generation_0() {
    let (disk, store) = new_store();
    assert_eq!(store.generation(), Generation(0));
    assert_eq!(store.branches(), []);
    assert_eq!(store.snapshots(), []);
    assert_eq!(disk.bytes(FILE).len(), 2 * PAGE_SIZE);
    assert_eq!(disk.counts().syncs, 1);
    let store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.generation(), Generation(0));
    assert_eq!(store.space().stats().file_slots, 2);
}

#[test]
fn changes_are_visible_at_once_and_durable_after_commit() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    store.write(b, 3, &data(3, 1)).unwrap();
    assert_eq!(read(&store, b, 3), Some(data(3, 1)));
    assert_eq!(read(&store, b, 2), None);
    assert_eq!(store.len(b).unwrap(), 3);
    // Writing the same dirty page again changes it in place.
    store.write(b, 3, &data(3, 2)).unwrap();
    assert_eq!(store.commit().unwrap(), Generation(1));
    // Not committed: lost at reopen.
    store.write(b, 4, &data(4, 1)).unwrap();
    let c = store.create_branch().unwrap();
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.generation(), Generation(1));
    assert_eq!(store.branches(), vec![b]);
    assert_eq!(read(&store, b, 3), Some(data(3, 2)));
    assert_eq!(read(&store, b, 4), None);
    // The id lost in the crash may be handed out again.
    assert_eq!(store.create_branch().unwrap(), c);
}

#[test]
fn a_commit_writes_neighbouring_slots_in_runs_of_64() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    for p in 1..=100 {
        store.write(b, p, &data(p, 1)).unwrap();
    }
    let before = disk.counts();
    store.commit().unwrap();
    let after = disk.counts();
    // A new file has no free slot, so the 100 data pages, the leaf and the
    // catalog node take the 102 slots after the superblocks: two writes (64
    // slots, then 38), then the superblock.
    assert_eq!(after.writes - before.writes, 3);
    assert_eq!(after.syncs - before.syncs, 2);
}

#[test]
fn truncate_to_one_full_leaf_drops_the_level_above_it() {
    let (_, mut store) = new_store();
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.write(b, 300, &data(300, 1)).unwrap();
    store.commit().unwrap();
    // Pages 1 to 256 fit in one leaf, so the interior node above it goes.
    store.truncate(b, 256).unwrap();
    store.commit().unwrap();
    // Live: page 1, its leaf and the catalog node.
    assert_eq!(store.space().stats().live, 3);
}

#[test]
fn diff_skips_shared_subtrees_without_reading_them() {
    let (disk, mut store) = new_store();
    let a = store.create_branch().unwrap();
    for p in 1..=300 {
        store.write(a, p, &data(p, 1)).unwrap();
    }
    let b = store.fork(a).unwrap();
    store.commit().unwrap();
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    store.set_cache_capacity(0);
    store.write(b, 5, &data(5, 2)).unwrap();
    let before = disk.counts().reads;
    assert_eq!(store.diff(a, b).unwrap(), vec![5]);
    // Read: the root and the first leaf of `a` (those of `b` are in memory
    // now) and page 5 of `a`. The leaf of pages 257 to 300 is the same slot
    // in both, so it is never read.
    assert_eq!(disk.counts().reads - before, 3);
}

#[test]
fn read_zeroes_the_buffer_for_a_missing_page() {
    let (_, mut store) = new_store();
    let b = store.create_branch().unwrap();
    let mut buf = [0xAA; PAGE_SIZE];
    assert!(!store.read(b, 9, &mut buf).unwrap());
    assert_eq!(buf, [0; PAGE_SIZE]);
    store.write(b, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    buf.fill(0xAA);
    // A page above the tree, and a page in the tree's range but not kept.
    assert!(!store.read(b, 70_000, &mut buf).unwrap());
    assert_eq!(buf, [0; PAGE_SIZE]);
    buf.fill(0xAA);
    assert!(!store.read(b, 2, &mut buf).unwrap());
    assert_eq!(buf, [0; PAGE_SIZE]);
}

#[test]
fn errors_match_the_page_store() {
    let (_, mut store) = new_store();
    let bad = BranchId(99);
    let bad_snap = SnapshotId(99);
    let unknown = Error::UnknownBranch(bad);
    let mut buf = [0; PAGE_SIZE];
    assert!(is_page_error(store.fork(bad), &unknown));
    assert!(is_page_error(store.read(bad, 1, &mut buf), &unknown));
    assert!(is_page_error(store.write(bad, 1, &buf), &unknown));
    assert!(is_page_error(store.len(bad), &unknown));
    assert!(is_page_error(store.truncate(bad, 1), &unknown));
    assert!(is_page_error(store.snapshot(bad), &unknown));
    assert!(is_page_error(store.drop_branch(bad), &unknown));
    assert!(is_page_error(store.diff(bad, bad), &unknown));
    // A bad branch wins over a bad snapshot.
    assert!(is_page_error(store.reset(bad, bad_snap), &unknown));
    assert!(is_page_error(
        store.drop_snapshot(bad_snap),
        &Error::UnknownSnapshot(bad_snap)
    ));
    let b = store.create_branch().unwrap();
    assert!(is_page_error(store.diff(b, bad), &unknown));
    assert!(is_page_error(
        store.reset(b, bad_snap),
        &Error::UnknownSnapshot(bad_snap)
    ));
    assert!(is_page_error(store.read(b, 0, &mut buf), &Error::PageZero));
    assert!(is_page_error(store.write(b, 0, &buf), &Error::PageZero));
}

#[test]
fn ids_are_never_reused_within_durable_history() {
    let (disk, mut store) = new_store();
    let a = store.create_branch().unwrap();
    let s = store.snapshot(a).unwrap();
    store.drop_branch(a).unwrap();
    store.drop_snapshot(s).unwrap();
    store.commit().unwrap();
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.branches(), []);
    let b = store.create_branch().unwrap();
    assert!(b.0 > a.0);
    assert!(store.snapshot(b).unwrap().0 > s.0);
}

#[test]
fn fork_snapshot_and_reset_share_and_isolate() {
    let (disk, mut store) = new_store();
    let a = store.create_branch().unwrap();
    for p in 1..=300 {
        store.write(a, p, &data(p, 1)).unwrap();
    }
    let s = store.snapshot(a).unwrap();
    let f = store.fork(a).unwrap();
    store.write(f, 2, &data(2, 2)).unwrap();
    store.write(a, 300, &data(300, 3)).unwrap();
    assert_eq!(store.diff(a, f).unwrap(), vec![2, 300]);
    store.commit().unwrap();
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.diff(a, f).unwrap(), vec![2, 300]);
    store.reset(f, s).unwrap();
    assert_eq!(store.diff(a, f).unwrap(), vec![300]);
    assert_eq!(read(&store, f, 300), Some(data(300, 1)));
    // A branch reset to the snapshot shares its tree: nothing to compare.
    let g = store.create_branch().unwrap();
    store.reset(g, s).unwrap();
    assert_eq!(store.diff(f, g).unwrap(), []);
}

#[test]
fn diff_lines_up_trees_of_different_heights() {
    let (_, mut store) = new_store();
    let a = store.create_branch().unwrap();
    let b = store.create_branch().unwrap();
    store.write(a, 1, &data(1, 1)).unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.write(b, 70_000, &data(70_000, 1)).unwrap();
    store.write(b, PageNo::MAX, &data(PageNo::MAX, 1)).unwrap();
    // Same bytes in two pages that are not shared: not a difference.
    assert_eq!(store.diff(a, b).unwrap(), vec![70_000, PageNo::MAX]);
    assert_eq!(store.diff(b, a).unwrap(), vec![70_000, PageNo::MAX]);
    store.commit().unwrap();
    assert_eq!(store.diff(b, a).unwrap(), vec![70_000, PageNo::MAX]);
    let empty = store.create_branch().unwrap();
    assert_eq!(store.diff(empty, a).unwrap(), vec![1]);
    // A tall tree with no child 0 against a short one: every page of the
    // short one differs.
    let high = store.create_branch().unwrap();
    store.write(high, 70_000, &data(70_000, 1)).unwrap();
    assert_eq!(store.diff(high, a).unwrap(), vec![1, 70_000]);
    assert_eq!(store.diff(a, high).unwrap(), vec![1, 70_000]);
    // An all-zero page kept in one branch only differs.
    store.write(empty, 5, &[0; PAGE_SIZE]).unwrap();
    assert_eq!(store.diff(a, empty).unwrap(), vec![1, 5]);
}

#[test]
fn truncate_forgets_pages_and_lowers_the_tree() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    for p in [1, 2, 300, 70_000, PageNo::MAX] {
        store.write(b, p, &data(p, 1)).unwrap();
    }
    store.commit().unwrap();
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    // Nothing above: no change.
    store.truncate(b, PageNo::MAX).unwrap();
    assert_eq!(store.len(b).unwrap(), PageNo::MAX);
    store.truncate(b, 70_001).unwrap();
    assert_eq!(store.len(b).unwrap(), 70_000);
    store.truncate(b, 299).unwrap();
    assert_eq!(store.len(b).unwrap(), 2);
    assert_eq!(read(&store, b, 300), None);
    store.truncate(b, 1).unwrap();
    assert_eq!(store.len(b).unwrap(), 1);
    store.commit().unwrap();
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.len(b).unwrap(), 1);
    assert_eq!(read(&store, b, 1), Some(data(1, 1)));
    store.truncate(b, 0).unwrap();
    assert_eq!(store.len(b).unwrap(), 0);
    // A tree cut down to nothing below a tall page.
    let c = store.create_branch().unwrap();
    store.write(c, 70_000, &data(70_000, 1)).unwrap();
    store.truncate(c, 5).unwrap();
    assert_eq!(store.len(c).unwrap(), 0);
    store.write(c, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    assert_eq!(read(&store, c, 1), Some(data(1, 1)));
}

#[test]
fn a_tree_taller_than_its_pages_survives_a_reopen() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.write(b, 70_000, &data(70_000, 1)).unwrap();
    // Height 3 stays, with only page 1 left in it.
    store.truncate(b, 65_537).unwrap();
    assert_eq!(store.len(b).unwrap(), 1);
    store.commit().unwrap();
    let store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.len(b).unwrap(), 1);
    assert_eq!(read(&store, b, 1), Some(data(1, 1)));
}

#[test]
fn many_roots_span_several_catalog_nodes() {
    let (disk, mut store) = new_store();
    let main = store.create_branch().unwrap();
    store.write(main, 1, &data(1, 1)).unwrap();
    for _ in 0..200 {
        store.fork(main).unwrap();
        store.snapshot(main).unwrap();
    }
    store.commit().unwrap();
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.branches().len(), 201);
    assert_eq!(store.snapshots().len(), 200);
    // 401 entries of 145 per node, one page, one leaf.
    assert_eq!(store.space().stats().live, 3 + 2);
    let dumped = dump(&mut store).unwrap();
    assert!(dumped.branches.iter().all(|b| b.2.len() == 1));
}

#[test]
fn create_refuses_an_existing_file_and_bad_names() {
    let (disk, _store) = new_store();
    match DurableStore::create(disk.clone(), FILE) {
        Err(StoreError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        other => panic!("{:?}", other.err()),
    }
    match DurableStore::create(disk.clone(), "a/b") {
        Err(StoreError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput),
        other => panic!("{:?}", other.err()),
    }
    match DurableStore::open(disk, "missing") {
        Err(StoreError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn a_failed_create_removes_the_new_file() {
    // Calls of create: open (not found), open (create), write, write, sync.
    for (call, skip) in [(Call::Write, 0), (Call::Write, 1), (Call::Sync, 0)] {
        let disk = MemDisk::new();
        disk.arm(Some(call), skip, Effect::Fail);
        assert!(matches!(
            DurableStore::create(disk.clone(), FILE),
            Err(StoreError::Io(_))
        ));
        DurableStore::create(disk, FILE).unwrap();
    }
    let disk = MemDisk::new();
    disk.arm(Some(Call::Open), 0, Effect::Fail);
    assert!(matches!(
        DurableStore::create(disk, FILE),
        Err(StoreError::Io(_))
    ));
}

#[test]
fn a_failed_removal_after_a_failed_create_leaves_a_corrupt_file() {
    let disk = MemDisk::new();
    disk.arm(Some(Call::Write), 0, Effect::Fail);
    disk.arm(Some(Call::Remove), 0, Effect::Fail);
    assert!(DurableStore::create(disk.clone(), FILE).is_err());
    // Half the superblock landed.
    assert_eq!(disk.bytes(FILE).len(), PAGE_SIZE / 2);
    match DurableStore::open(disk.clone(), FILE) {
        Err(StoreError::Corrupt(what)) => assert_eq!(
            what,
            "no valid superblock (slot 0: the file ends before it; \
             slot 1: the file ends before it)"
        ),
        other => panic!("{:?}", other.err()),
    }
    assert!(DurableStore::create(disk, FILE).is_err());
}

#[test]
fn open_reports_io_errors() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    // open, len, read 0, read 1, write, sync, then walk reads.
    for (call, skip) in [
        (Call::Open, 0),
        (Call::Len, 0),
        (Call::Read, 0),
        (Call::Read, 1),
        (Call::Write, 0),
        (Call::Sync, 0),
        (Call::Read, 2),
    ] {
        disk.arm(Some(call), skip, Effect::Fail);
        match DurableStore::open(disk.clone(), FILE) {
            Err(StoreError::Io(_)) => {}
            other => panic!("{call:?} {skip}: {:?}", other.err()),
        }
        assert!(!disk.disarm(), "{call:?} {skip} did not fire");
    }
    let store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(read(&store, b, 1), Some(data(1, 1)));
}

#[test]
fn a_failed_commit_poisons_the_store() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    let s = store.snapshot(b).unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    assert!(!store.is_poisoned());
    disk.arm(Some(Call::Write), 0, Effect::Fail);
    assert!(matches!(store.commit(), Err(StoreError::Io(_))));
    assert!(store.is_poisoned());
    let mut buf = [0; PAGE_SIZE];
    let poisoned = |r: Result<(), StoreError>| matches!(r, Err(StoreError::Poisoned));
    assert!(poisoned(store.create_branch().map(drop)));
    assert!(poisoned(store.fork(b).map(drop)));
    assert!(poisoned(store.read(b, 1, &mut buf).map(drop)));
    assert!(poisoned(store.write(b, 1, &buf)));
    assert!(poisoned(store.len(b).map(drop)));
    assert!(poisoned(store.truncate(b, 0)));
    assert!(poisoned(store.snapshot(b).map(drop)));
    assert!(poisoned(store.reset(b, s)));
    assert!(poisoned(store.drop_branch(b)));
    assert!(poisoned(store.drop_snapshot(s)));
    assert!(poisoned(store.diff(b, b).map(drop)));
    assert!(poisoned(store.commit().map(drop)));
    // The in-memory lists stay readable.
    assert_eq!(store.branches(), vec![b]);
    assert_eq!(store.snapshots(), vec![s]);
    // Reopen: the commit did not happen.
    let store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(store.branches(), []);
    assert!(!store.is_poisoned(), "a reopened store is usable");
}

#[test]
fn reads_report_io_errors_and_cache_hits() {
    let (disk, mut store) = new_store();
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    let store = DurableStore::open(disk.clone(), FILE).unwrap();
    assert_eq!(store.cache_stats().capacity, DEFAULT_CACHE_SLOTS);
    let mut buf = [0; PAGE_SIZE];
    disk.arm(Some(Call::Read), 0, Effect::Fail);
    assert!(matches!(store.read(b, 1, &mut buf), Err(StoreError::Io(_))));
    let before = store.cache_stats();
    assert!(store.read(b, 1, &mut buf).unwrap());
    let cold = store.cache_stats();
    assert_eq!(
        cold.misses,
        before.misses + 1,
        "the page came from the file"
    );
    assert!(store.read(b, 1, &mut buf).unwrap());
    let warm = store.cache_stats();
    assert_eq!(warm.misses, cold.misses);
    assert_eq!(warm.hits, cold.hits + 2, "the leaf and the page");
    store.set_cache_capacity(0);
    assert_eq!(store.cache_stats().entries, 0);
    assert!(store.read(b, 1, &mut buf).unwrap());
    assert_eq!(store.cache_stats().entries, 0);
}

#[test]
fn branch_and_snapshot_ids_can_run_out() {
    use pando::store::format::{Superblock, encode_superblock};
    let disk = MemDisk::new();
    DurableStore::create(disk.clone(), FILE).unwrap();
    let sb = Superblock {
        generation: Generation(0),
        catalog: None,
        slot_count: 2,
        next_branch: u64::MAX,
        next_snapshot: u64::MAX,
    };
    disk.poke(FILE, 0, &encode_superblock(&sb));
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    assert!(matches!(
        store.create_branch(),
        Err(StoreError::Exhausted("branch ids"))
    ));
    let sb = Superblock {
        next_branch: u64::MAX - 1,
        ..sb
    };
    disk.poke(FILE, 0, &encode_superblock(&sb));
    let mut store = DurableStore::open(disk, FILE).unwrap();
    let b = store.create_branch().unwrap();
    assert_eq!(b, BranchId(u64::MAX - 1));
    assert!(matches!(
        store.fork(b),
        Err(StoreError::Exhausted("branch ids"))
    ));
    assert!(matches!(
        store.snapshot(b),
        Err(StoreError::Exhausted("snapshot ids"))
    ));
}

#[test]
fn generation_numbers_can_run_out() {
    use pando::store::format::{Superblock, encode_superblock};
    let disk = MemDisk::new();
    DurableStore::create(disk.clone(), FILE).unwrap();
    let sb = Superblock {
        generation: Generation(u64::MAX - 1),
        catalog: None,
        slot_count: 2,
        next_branch: 0,
        next_snapshot: 0,
    };
    disk.poke(FILE, 0, &encode_superblock(&sb));
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert!(matches!(
        store.commit(),
        Err(StoreError::Exhausted("generation numbers"))
    ));
    assert!(store.is_poisoned());
}

#[test]
fn the_store_works_on_real_files() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("pando-durable-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let storage = Dir::new(&dir);
    let mut store = DurableStore::create(storage.clone(), FILE).unwrap();
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    drop(store);
    let store = DurableStore::open(storage, FILE).unwrap();
    let mut buf = [0; PAGE_SIZE];
    assert!(store.read(b, 1, &mut buf).unwrap());
    assert_eq!(buf, data(1, 1));
    assert!(store.storage().open(FILE, false).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_store_is_send_and_sync_on_real_files() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<DurableStore<Dir>>();
}
