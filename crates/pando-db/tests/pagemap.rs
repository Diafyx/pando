//! Tests of the radix page map through its public API.

use std::sync::Mutex;
use std::thread;

use pando::pagemap::{BranchId, Error, PAGE_SIZE, Page, PageStore, RadixMap, SnapshotId};

/// A page filled with `byte`.
fn page(byte: u8) -> Page {
    [byte; PAGE_SIZE]
}

/// The first byte of `page` in `branch`, or `None` if it was never written.
fn read(map: &RadixMap, branch: BranchId, page: u32) -> Option<u8> {
    map.get(branch, page).unwrap().map(|p| p[0])
}

#[test]
fn new_branch_is_empty() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    assert_eq!(map.get(b, 1), Ok(None));
    assert_eq!(map.get(b, u32::MAX), Ok(None));
    assert_eq!(map.len(b), Ok(0));
    assert_ne!(map.create_branch(), b);
}

#[test]
fn put_then_get() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    for (no, byte) in [(1, 1), (256, 2), (257, 3), (70_000, 4), (u32::MAX, 5)] {
        map.put(b, no, &page(byte)).unwrap();
    }
    for (no, byte) in [(1, 1), (256, 2), (257, 3), (70_000, 4), (u32::MAX, 5)] {
        assert_eq!(read(&map, b, no), Some(byte), "page {no}");
    }
    assert_eq!(read(&map, b, 2), None);
    assert_eq!(read(&map, b, 69_999), None);
    map.put(b, 1, &page(9)).unwrap();
    assert_eq!(read(&map, b, 1), Some(9));
    assert_eq!(map.get(b, 1).unwrap(), Some(&page(9)));
}

#[test]
fn page_zero_is_an_error() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    assert_eq!(map.get(b, 0), Err(Error::PageZero));
    assert_eq!(map.put(b, 0, &page(1)), Err(Error::PageZero));
    assert_eq!(map.nodes_visited(b, 0), Err(Error::PageZero));
    assert_eq!(map.len(b), Ok(0));
}

#[test]
fn unknown_ids_are_errors() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    let s = map.snapshot(b).unwrap();
    let gone = BranchId(99);
    let no_snap = SnapshotId(99);
    let err = Err(Error::UnknownBranch(gone));
    assert_eq!(map.fork(gone), err);
    assert_eq!(map.get(gone, 1), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.put(gone, 1, &page(1)), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.len(gone), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.truncate(gone, 1), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.snapshot(gone), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.reset(gone, s), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.reset(b, no_snap), Err(Error::UnknownSnapshot(no_snap)));
    assert_eq!(map.drop_branch(gone), Err(Error::UnknownBranch(gone)));
    assert_eq!(
        map.drop_snapshot(no_snap),
        Err(Error::UnknownSnapshot(no_snap))
    );
    assert_eq!(map.diff(b, gone), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.diff(gone, b), Err(Error::UnknownBranch(gone)));
    assert_eq!(map.nodes_visited(gone, 1), Err(Error::UnknownBranch(gone)));

    // A dropped id stays unknown and is not reused.
    map.drop_branch(b).unwrap();
    assert_eq!(map.get(b, 1), Err(Error::UnknownBranch(b)));
    assert_eq!(map.drop_branch(b), Err(Error::UnknownBranch(b)));
    map.drop_snapshot(s).unwrap();
    assert_eq!(map.drop_snapshot(s), Err(Error::UnknownSnapshot(s)));
    assert_ne!(map.create_branch(), b);
}

#[test]
fn errors_print_plainly() {
    assert_eq!(
        Error::UnknownBranch(BranchId(3)).to_string(),
        "unknown branch 3"
    );
    assert_eq!(
        Error::UnknownSnapshot(SnapshotId(4)).to_string(),
        "unknown snapshot 4"
    );
    assert!(Error::PageZero.to_string().contains("page 0"));
}

#[test]
fn fork_shares_pages_and_writes_stay_apart() {
    let mut map = RadixMap::new();
    let parent = map.create_branch();
    map.put(parent, 1, &page(1)).unwrap();
    map.put(parent, 2, &page(2)).unwrap();
    let child = map.fork(parent).unwrap();
    assert_eq!(read(&map, child, 1), Some(1));

    map.put(child, 1, &page(10)).unwrap();
    map.put(parent, 2, &page(20)).unwrap();
    map.put(child, 300, &page(30)).unwrap();
    assert_eq!(read(&map, parent, 1), Some(1));
    assert_eq!(read(&map, child, 1), Some(10));
    assert_eq!(read(&map, parent, 2), Some(20));
    assert_eq!(read(&map, child, 2), Some(2));
    assert_eq!(read(&map, parent, 300), None);
    assert_eq!(read(&map, child, 300), Some(30));
}

#[test]
fn len_is_the_highest_page() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    map.put(b, 3, &page(1)).unwrap();
    assert_eq!(map.len(b), Ok(3));
    map.put(b, 1, &page(1)).unwrap();
    assert_eq!(map.len(b), Ok(3));
    map.put(b, 70_000, &page(1)).unwrap();
    assert_eq!(map.len(b), Ok(70_000));
    map.put(b, u32::MAX, &page(1)).unwrap();
    assert_eq!(map.len(b), Ok(u32::MAX));
}

#[test]
fn truncate_forgets_pages_above() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    for no in [1, 2, 256, 257, 600, 70_000] {
        map.put(b, no, &page(1)).unwrap();
    }
    let keep = map.fork(b).unwrap();

    map.truncate(b, 1_000_000).unwrap();
    assert_eq!(map.len(b), Ok(70_000));
    map.truncate(b, 600).unwrap();
    assert_eq!(map.len(b), Ok(600));
    assert_eq!(read(&map, b, 70_000), None);
    map.truncate(b, 599).unwrap();
    assert_eq!(map.len(b), Ok(257));
    map.truncate(b, 256).unwrap();
    assert_eq!(map.len(b), Ok(256));
    assert_eq!(read(&map, b, 257), None);
    assert_eq!(
        map.nodes_visited(b, 1),
        Ok(1),
        "the tree shrank to one level"
    );
    map.truncate(b, 1).unwrap();
    assert_eq!(map.len(b), Ok(1));
    assert_eq!(read(&map, b, 1), Some(1));
    assert_eq!(read(&map, b, 2), None);
    map.truncate(b, 0).unwrap();
    assert_eq!(map.len(b), Ok(0));
    assert_eq!(read(&map, b, 1), None);

    // The fork kept everything.
    assert_eq!(map.len(keep), Ok(70_000));
    assert_eq!(read(&map, keep, 257), Some(1));

    // Writing after a truncate grows the tree again.
    map.put(b, 70_001, &page(2)).unwrap();
    assert_eq!(map.len(b), Ok(70_001));
    assert_eq!(read(&map, b, 70_000), None);
}

#[test]
fn truncate_of_a_gap_leaves_lower_pages() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    map.put(b, 5, &page(1)).unwrap();
    map.put(b, 1000, &page(2)).unwrap();
    map.truncate(b, 512).unwrap();
    assert_eq!(map.len(b), Ok(5));
    assert_eq!(map.diff(b, b), Ok(vec![]));
}

#[test]
fn empty_subtrees_and_empty_branches() {
    let mut map = RadixMap::new();
    let empty = map.create_branch();
    let other = map.create_branch();
    assert_eq!(map.diff(empty, other), Ok(vec![]));
    assert_eq!(map.stats().live_nodes, 0, "empty branches own no nodes");

    // Page 300 is inside the tree, but its leaf was never made.
    let b = map.create_branch();
    map.put(b, 1, &page(1)).unwrap();
    map.put(b, 70_000, &page(2)).unwrap();
    assert_eq!(read(&map, b, 300), None);
    assert_eq!(map.nodes_visited(b, 300), Ok(2));

    // Only page 70,000: child 0 is empty at every level below the root.
    let high = map.create_branch();
    map.put(high, 70_000, &page(3)).unwrap();
    assert_eq!(map.diff(high, empty), Ok(vec![70_000]));
    map.truncate(high, 10).unwrap();
    assert_eq!(map.len(high), Ok(0));
    assert_eq!(map.nodes_visited(high, 1), Ok(0));
    assert_eq!(map.diff(high, empty), Ok(vec![]));
}

#[test]
fn snapshot_and_reset() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    map.put(b, 1, &page(1)).unwrap();
    let s = map.snapshot(b).unwrap();
    map.put(b, 1, &page(2)).unwrap();
    map.put(b, 500, &page(3)).unwrap();
    map.reset(b, s).unwrap();
    assert_eq!(read(&map, b, 1), Some(1));
    assert_eq!(read(&map, b, 500), None);
    assert_eq!(map.len(b), Ok(1));

    // The snapshot is still there and can go into another branch.
    let other = map.create_branch();
    map.reset(other, s).unwrap();
    assert_eq!(read(&map, other, 1), Some(1));

    // Dropping the snapshot leaves the branches as they are.
    map.drop_snapshot(s).unwrap();
    assert_eq!(read(&map, b, 1), Some(1));
    assert_eq!(map.reset(b, s), Err(Error::UnknownSnapshot(s)));
}

#[test]
fn diff_lists_changed_pages_in_order() {
    let mut map = RadixMap::new();
    let a = map.create_branch();
    for no in 1..=600 {
        map.put(a, no, &page(1)).unwrap();
    }
    let b = map.fork(a).unwrap();
    assert_eq!(map.diff(a, b), Ok(vec![]));

    map.put(b, 2, &page(2)).unwrap();
    map.put(b, 513, &page(2)).unwrap();
    map.put(a, 300, &page(3)).unwrap();
    // Same bytes written again: the content does not differ.
    map.put(b, 400, &page(1)).unwrap();
    map.put(b, 70_000, &page(4)).unwrap();
    map.put(a, 600_000, &page(5)).unwrap();
    let want = vec![2, 300, 513, 70_000, 600_000];
    assert_eq!(map.diff(a, b), Ok(want.clone()));
    assert_eq!(map.diff(b, a), Ok(want));

    // A page kept in one branch only differs, even if it is all zeros.
    let c = map.create_branch();
    let d = map.create_branch();
    map.put(d, 7, &page(0)).unwrap();
    assert_eq!(map.diff(c, d), Ok(vec![7]));
    assert_eq!(map.diff(d, c), Ok(vec![7]));
}

#[test]
fn diff_against_an_empty_branch_lists_every_page() {
    let mut map = RadixMap::new();
    let a = map.create_branch();
    let empty = map.create_branch();
    for no in [1, 256, 257, 70_000, u32::MAX] {
        map.put(a, no, &page(1)).unwrap();
    }
    assert_eq!(map.diff(a, empty), Ok(vec![1, 256, 257, 70_000, u32::MAX]));
    assert_eq!(map.diff(empty, a), Ok(vec![1, 256, 257, 70_000, u32::MAX]));
}

#[test]
fn diff_of_a_large_sparse_tree() {
    // The unit test in pagemap.rs counts the nodes diff opens. This one
    // checks the result on a tall, wide tree with changes in both branches.
    let mut map = RadixMap::new();
    let a = map.create_branch();
    for no in (1..=u32::MAX).step_by(1 << 20) {
        map.put(a, no, &page(1)).unwrap();
    }
    let b = map.fork(a).unwrap();
    map.put(b, 3, &page(2)).unwrap();
    map.put(a, 1 + (5 << 20), &page(3)).unwrap();
    assert_eq!(map.diff(a, b), Ok(vec![3, 1 + (5 << 20)]));
}

#[test]
fn fork_reset_and_snapshot_allocate_nothing() {
    // Fork cost does not grow with database size: count allocations, not
    // time, at three sizes.
    for pages in [1, 1_000, 5_000] {
        let mut map = RadixMap::new();
        let b = map.create_branch();
        for i in 0..pages {
            // Spread pages out so the tree is wide and 4 levels tall.
            map.put(b, 1 + i * 800_000, &page(1)).unwrap();
        }
        let s = map.snapshot(b).unwrap();
        let before = map.stats();
        let mut last = b;
        for _ in 0..100 {
            last = map.fork(last).unwrap();
            map.reset(last, s).unwrap();
            map.snapshot(last).unwrap();
        }
        let after = map.stats();
        assert_eq!(
            after.nodes_allocated, before.nodes_allocated,
            "{pages} pages"
        );
        assert_eq!(
            after.pages_allocated, before.pages_allocated,
            "{pages} pages"
        );
        assert_eq!(after.live_nodes, before.live_nodes);
        assert_eq!(after.live_pages, before.live_pages);
    }
}

#[test]
fn a_write_copies_one_path_then_edits_in_place() {
    let mut map = RadixMap::new();
    let parent = map.create_branch();
    for no in 1..=1_000 {
        map.put(parent, no, &page(1)).unwrap();
    }
    let child = map.fork(parent).unwrap();
    let height = map.nodes_visited(child, 5).unwrap();
    assert_eq!(height, 2);

    let before = map.stats();
    map.put(child, 5, &page(2)).unwrap();
    let after = map.stats();
    assert_eq!(
        after.nodes_allocated - before.nodes_allocated,
        2,
        "one copy per level"
    );
    assert_eq!(after.pages_allocated - before.pages_allocated, 1);

    // The path is now the child's own: more writes copy nothing.
    for byte in 3..20 {
        map.put(child, 5, &page(byte)).unwrap();
        map.put(child, 6, &page(byte)).unwrap();
    }
    let last = map.stats();
    assert_eq!(last.nodes_allocated, after.nodes_allocated);
    assert_eq!(
        last.pages_allocated,
        after.pages_allocated + 1,
        "only page 6 was new"
    );
    assert_eq!(read(&map, child, 5), Some(19));
    assert_eq!(read(&map, parent, 5), Some(1));
}

#[test]
fn read_path_depends_on_size_not_fork_depth() {
    let mut map = RadixMap::new();
    let base = map.create_branch();
    for no in 1..=2_000 {
        map.put(base, no, &page(0)).unwrap();
    }
    let flat = map.nodes_visited(base, 1_000).unwrap();
    let mut seen = Vec::new();
    let mut branch = base;
    for depth in 1..=10_000 {
        let next = map.fork(branch).unwrap();
        // Each level writes one page of its own, then the parent goes away,
        // so the test stays small. No chain is kept anywhere in the map.
        map.put(
            next,
            1 + depth % 2_000,
            &page(u8::try_from(depth % 251).unwrap()),
        )
        .unwrap();
        if branch != base {
            map.drop_branch(branch).unwrap();
        }
        branch = next;
        if [1, 25, 500, 10_000].contains(&depth) {
            seen.push(map.nodes_visited(branch, 1_000).unwrap());
            assert_eq!(
                read(&map, branch, 1 + depth % 2_000),
                Some(u8::try_from(depth % 251).unwrap())
            );
        }
    }
    assert_eq!(seen, vec![flat; 4]);
}

#[test]
fn read_path_grows_with_database_size() {
    let mut map = RadixMap::new();
    let b = map.create_branch();
    let mut seen = Vec::new();
    for top in [256, 65_536, 16_777_216, u32::MAX] {
        map.put(b, top, &page(1)).unwrap();
        seen.push(map.nodes_visited(b, top).unwrap());
    }
    assert_eq!(seen, vec![1, 2, 3, 4]);
    // A missing page above the tree visits nothing.
    let small = map.create_branch();
    map.put(small, 1, &page(1)).unwrap();
    assert_eq!(map.nodes_visited(small, 1_000), Ok(0));
}

#[test]
fn dropping_the_last_owner_frees_memory() {
    let mut map = RadixMap::new();
    let empty = map.stats();
    assert_eq!(empty.live_nodes, 0);

    let a = map.create_branch();
    for no in 1..=300 {
        map.put(a, no, &page(1)).unwrap();
    }
    let one = map.stats();
    assert_eq!(one.live_pages, 300);
    assert_eq!(one.live_nodes, 3, "a root and two leaves");

    let mut forks = Vec::new();
    for i in 0..1_000 {
        let f = map.fork(a).unwrap();
        map.put(f, 1 + i % 300, &page(2)).unwrap();
        forks.push(f);
    }
    let many = map.stats();
    assert_eq!(many.branches, 1_001);
    assert_eq!(many.live_pages, 1_300);
    assert!(many.approx_bytes > one.approx_bytes);

    let s = map.snapshot(forks[0]).unwrap();
    for f in forks {
        map.drop_branch(f).unwrap();
    }
    let kept = map.stats();
    assert_eq!(kept.live_pages, 301, "the snapshot keeps one page alive");
    map.drop_snapshot(s).unwrap();
    assert_eq!(map.stats().live_pages, 300);
    assert_eq!(map.stats().live_nodes, 3);

    map.drop_branch(a).unwrap();
    let last = map.stats();
    assert_eq!(last.live_nodes, 0);
    assert_eq!(last.live_pages, 0);
    assert_eq!(last.branches, 0);
}

#[test]
fn shared_between_threads_behind_a_mutex() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<RadixMap>();

    let map = Mutex::new(RadixMap::new());
    let base = {
        let mut map = map.lock().unwrap();
        let b = map.create_branch();
        map.put(b, 1, &page(7)).unwrap();
        b
    };
    thread::scope(|scope| {
        for t in 0..4u8 {
            let map = &map;
            scope.spawn(move || {
                let mut map = map.lock().unwrap();
                let f = map.fork(base).unwrap();
                map.put(f, 2, &page(t)).unwrap();
                assert_eq!(read(&map, f, 1), Some(7));
                assert_eq!(read(&map, f, 2), Some(t));
            });
        }
    });
    assert_eq!(map.lock().unwrap().stats().branches, 5);
}
