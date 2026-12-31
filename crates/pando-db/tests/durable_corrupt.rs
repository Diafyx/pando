//! Corrupt files: a flipped byte in any slot, and hand-made files whose
//! blocks pass their checksums but break a rule that spans blocks. The
//! store must report `Corrupt`, never return wrong data.

mod memdisk;

use memdisk::{Call, Dump, Effect, MemDisk, data, dump};
use pando::pagemap::{BranchId, PAGE_SIZE, Page, PageNo};
use pando::store::crc::crc32c;
use pando::store::durable::{DurableStore, StoreError};
use pando::store::format::{
    Block, CatalogNode, FANOUT, MapNode, RootEntry, Superblock, encode_catalog_node,
    encode_map_node, encode_superblock,
};
use pando::store::{Generation, Ptr, Slot};

const FILE: &str = "store";
const SLOT: u64 = PAGE_SIZE as u64;

/// A store with trees of 1, 2 and 3 levels, shared subtrees, a snapshot,
/// an empty branch, and two commits of history.
fn build() -> (MemDisk, Dump) {
    let disk = MemDisk::new();
    let mut store = DurableStore::create(disk.clone(), FILE).unwrap();
    let a = store.create_branch().unwrap();
    for p in (1..=40).chain([300]) {
        store.write(a, p, &data(p, 1)).unwrap();
    }
    store.commit().unwrap();
    store.write(a, 70_000, &data(70_000, 1)).unwrap();
    store.snapshot(a).unwrap();
    let f = store.fork(a).unwrap();
    store.write(f, 2, &data(2, 2)).unwrap();
    let small = store.create_branch().unwrap();
    store.write(small, 1, &data(1, 3)).unwrap();
    store.create_branch().unwrap();
    store.commit().unwrap();
    drop(store);
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    let state = dump(&mut store).unwrap();
    (disk, state)
}

fn corrupt_message(r: Result<impl std::fmt::Debug, StoreError>) -> String {
    match r {
        Err(StoreError::Corrupt(what)) => what,
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

/// Reads everything the dump holds, page by page, with no cache. Every read
/// must give the right bytes or `Corrupt`. Returns how many gave `Corrupt`.
fn read_all(store: &mut DurableStore<MemDisk>, want: &Dump) -> usize {
    store.set_cache_capacity(0);
    let mut corrupt = 0;
    let mut check = |store: &DurableStore<MemDisk>, b: BranchId, pages: &[(PageNo, Box<Page>)]| {
        for (p, page) in pages {
            let mut buf = [0; PAGE_SIZE];
            match store.read(b, *p, &mut buf) {
                Ok(true) => assert_eq!(&buf, &**page, "page {p} came back wrong"),
                Ok(false) => panic!("page {p} came back missing"),
                Err(StoreError::Corrupt(_)) => corrupt += 1,
                Err(e) => panic!("{e}"),
            }
        }
    };
    for (id, _, pages) in &want.branches {
        check(store, BranchId(*id), pages);
    }
    let temp = store.create_branch().unwrap();
    for (s, (id, _, pages)) in store.snapshots().into_iter().zip(&want.snapshots) {
        assert_eq!(s.0, *id);
        store.reset(temp, s).unwrap();
        check(store, temp, pages);
    }
    corrupt
}

#[test]
fn a_flipped_byte_in_any_slot_is_caught_or_harmless() {
    let (disk, want) = build();
    let store = DurableStore::open(disk.clone(), FILE).unwrap();
    let live: Vec<bool> = (0..store.space().slot_count())
        .map(|s| store.space().refs(Slot(s)) > 0)
        .collect();
    drop(store);
    let (mut at_open, mut at_read, mut harmless) = (0, 0, 0);
    for slot in 2..live.len() as u64 {
        for offset in [0, 5, 2000, 4095] {
            let at = slot * SLOT + offset;
            disk.flip(FILE, at);
            match DurableStore::open(disk.clone(), FILE) {
                Err(StoreError::Corrupt(_)) => at_open += 1,
                Err(e) => panic!("slot {slot}: {e}"),
                Ok(mut store) => {
                    let found = read_all(&mut store, &want);
                    if found > 0 {
                        at_read += 1;
                    } else {
                        assert!(
                            !live[usize::try_from(slot).unwrap()],
                            "a flip in live slot {slot} at {offset} went unseen"
                        );
                        harmless += 1;
                    }
                }
            }
            disk.flip(FILE, at);
        }
    }
    println!("flips caught at open {at_open}, at read {at_read}, in free slots {harmless}");
    assert!(at_open > 0 && at_read > 0);
    // The file is whole again.
    let mut store = DurableStore::open(disk, FILE).unwrap();
    assert_eq!(read_all(&mut store, &want), 0);
}

#[test]
fn a_bad_newest_superblock_falls_back_and_two_bad_ones_are_corrupt() {
    let (disk, _) = build();
    // Generation 1 is the first commit of `build`; make it again to compare.
    let mut store = DurableStore::create(MemDisk::new(), FILE).unwrap();
    let a = store.create_branch().unwrap();
    for p in (1..=40).chain([300]) {
        store.write(a, p, &data(p, 1)).unwrap();
    }
    store.commit().unwrap();
    let at_1 = dump(&mut store).unwrap();
    // Generation 2 is in slot 0. No commit came after it, so the slots only
    // generation 1 reaches are still intact.
    disk.flip(FILE, 100);
    let mut older = DurableStore::open(disk.clone(), FILE).unwrap();
    assert_eq!(older.generation(), Generation(1));
    assert_eq!(dump(&mut older).unwrap(), at_1);
    disk.flip(FILE, SLOT + 100);
    let what = corrupt_message(DurableStore::open(disk, FILE).map(drop));
    assert!(what.starts_with("no valid superblock (slot 0: "), "{what}");
}

#[test]
fn bad_nodes_found_after_open_give_corrupt_and_change_nothing() {
    let disk = MemDisk::new();
    let mut store = DurableStore::create(disk.clone(), FILE).unwrap();
    let a = store.create_branch().unwrap();
    for p in [1, 2, 300] {
        store.write(a, p, &data(p, 1)).unwrap();
    }
    let s = store.snapshot(a).unwrap();
    store.commit().unwrap();
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    store.set_cache_capacity(0);
    // A commit writes children before parents: pages 1 and 2 in slots 2
    // and 3, their leaf in 4, page 300 in 5, its leaf in 6, the root in 7,
    // the catalog in 8. Break the first leaf.
    disk.flip(FILE, 4 * SLOT + 9);
    let mut buf = [0; PAGE_SIZE];
    assert!(corrupt_message(store.read(a, 1, &mut buf)).contains("map node at slot 4"));
    assert!(store.read(a, 300, &mut buf).unwrap());
    // A write through the bad leaf fails and leaves the branch as it was.
    corrupt_message(store.write(a, 1, &data(1, 2)));
    corrupt_message(store.truncate(a, 1));
    assert_eq!(store.len(a).unwrap(), 300);
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    corrupt_message(store.diff(a, b));
    // Fixing the byte makes it readable again: nothing was changed.
    disk.flip(FILE, 4 * SLOT + 9);
    assert!(store.read(a, 1, &mut buf).unwrap());
    assert_eq!(buf, data(1, 1));
    // A bad data page.
    disk.flip(FILE, 2 * SLOT);
    assert!(corrupt_message(store.read(a, 1, &mut buf)).contains("data page at slot 2"));
    corrupt_message(store.diff(a, b));
    disk.flip(FILE, 2 * SLOT);
    // Dropping the last two roots of the tree makes the next commit read
    // the root to free its children. If it is bad, the commit fails and
    // poisons the store.
    store.drop_snapshot(s).unwrap();
    store.drop_branch(a).unwrap();
    disk.flip(FILE, 7 * SLOT + 9);
    corrupt_message(store.commit());
    assert!(store.is_poisoned());
}

#[test]
fn a_file_cut_after_open_gives_corrupt() {
    let (disk, _) = build();
    let store = DurableStore::open(disk.clone(), FILE).unwrap();
    store.set_cache_capacity(0);
    disk.set_file_len(FILE, 2 * SLOT);
    let b = store.branches()[0];
    let mut buf = [0; PAGE_SIZE];
    let what = corrupt_message(store.read(b, 1, &mut buf));
    assert!(what.contains("past the end of the file"), "{what}");
    // A read error is IO, not corruption.
    disk.arm(Some(Call::Read), 0, Effect::Fail);
    assert!(matches!(store.read(b, 1, &mut buf), Err(StoreError::Io(_))));
}

/// Writes a file from blocks: superblock `sb` in its slot, an empty slot
/// for the other superblock, then `blocks` from slot 2.
fn craft(sb: &Superblock, blocks: &[Block]) -> MemDisk {
    let disk = MemDisk::new();
    DurableStore::create(disk.clone(), FILE).unwrap();
    let total = 2 + blocks.len() as u64;
    disk.set_file_len(FILE, total * SLOT);
    let slot = sb.generation.0 % 2;
    disk.poke(FILE, slot * SLOT, &encode_superblock(sb));
    disk.poke(FILE, (1 - slot) * SLOT, &[0; PAGE_SIZE]);
    for (i, block) in blocks.iter().enumerate() {
        disk.poke(FILE, (2 + i as u64) * SLOT, block);
    }
    disk
}

fn ptr_to(slot: u64, block: &Block) -> Ptr {
    Ptr {
        slot: Slot(slot),
        crc: crc32c(block),
    }
}

fn sb(catalog: Option<Ptr>, slot_count: u64) -> Superblock {
    Superblock {
        generation: Generation(1),
        catalog,
        slot_count,
        next_branch: 10,
        next_snapshot: 10,
    }
}

fn entry(id: u64, root: Option<Ptr>, height: u8, len: PageNo) -> RootEntry {
    RootEntry {
        id,
        root,
        height,
        len,
    }
}

fn catalog(branches: Vec<RootEntry>, snapshots: Vec<RootEntry>, next: Option<Ptr>) -> Block {
    encode_catalog_node(&CatalogNode {
        branches,
        snapshots,
        next,
    })
    .unwrap()
}

fn leaf(children: &[(usize, Ptr)]) -> Block {
    let mut kids = Box::new([None; FANOUT]);
    for &(i, p) in children {
        kids[i] = Some(p);
    }
    encode_map_node(&MapNode::Leaf { children: kids })
}

fn interior(height: u8, children: &[(usize, Ptr)]) -> Block {
    let mut kids = Box::new([None; FANOUT]);
    for &(i, p) in children {
        kids[i] = Some(p);
    }
    encode_map_node(&MapNode::Interior {
        height,
        children: kids,
    })
}

fn open_error(disk: MemDisk) -> String {
    corrupt_message(DurableStore::open(disk, FILE).map(drop))
}

#[test]
fn a_hand_made_file_opens() {
    // Slot 2: a page, 3: a leaf, 4: the catalog.
    let page = data(1, 1);
    let leaf = leaf(&[(0, ptr_to(2, &page))]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &leaf)), 1, 1)], vec![], None);
    let disk = craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, leaf, cat]);
    let store = DurableStore::open(disk, FILE).unwrap();
    let mut buf = [0; PAGE_SIZE];
    assert!(store.read(BranchId(1), 1, &mut buf).unwrap());
    assert_eq!(buf, data(1, 1));
}

#[test]
fn superblock_problems_are_corrupt() {
    // In the wrong slot for its generation.
    let disk = craft(&sb(None, 2), &[]);
    let mut wrong = encode_superblock(&sb(None, 2));
    disk.poke(FILE, 0, &wrong);
    let what = open_error(disk.clone());
    assert_eq!(
        what,
        "superblock 0 holds generation 1, which belongs in slot 1"
    );
    disk.poke(FILE, 0, &[0; PAGE_SIZE]);
    // Valid checksum but a version this code does not know.
    wrong[4] = 9;
    let crc = crc32c(&wrong[..PAGE_SIZE - 4]);
    wrong[PAGE_SIZE - 4..].copy_from_slice(&crc.to_le_bytes());
    disk.poke(FILE, SLOT, &wrong);
    let what = open_error(disk.clone());
    assert!(what.starts_with("superblock 1: "), "{what}");
    // More slots than the file holds.
    let disk = craft(&sb(None, 5), &[]);
    let what = open_error(disk);
    assert_eq!(
        what,
        "the superblock counts 5 slots, but the file holds 8192 bytes"
    );
    // A generation so high the reference counts cannot be rebuilt.
    let disk = craft(&sb(None, 2), &[]);
    let top = Superblock {
        generation: Generation(u64::MAX),
        ..sb(None, 2)
    };
    disk.poke(FILE, SLOT, &encode_superblock(&top));
    let what = open_error(disk);
    assert!(
        what.starts_with("cannot rebuild the reference counts: "),
        "{what}"
    );
}

#[test]
fn a_longer_file_is_fine() {
    let disk = craft(&sb(None, 2), &[[7; PAGE_SIZE], [8; PAGE_SIZE]]);
    let mut store = DurableStore::open(disk.clone(), FILE).unwrap();
    assert_eq!(store.space().slot_count(), 2);
    let b = store.create_branch().unwrap();
    store.write(b, 1, &data(1, 1)).unwrap();
    store.commit().unwrap();
    // The commit wrote over the extra slots.
    let store = DurableStore::open(disk, FILE).unwrap();
    let mut buf = [0; PAGE_SIZE];
    assert!(store.read(b, 1, &mut buf).unwrap());
}

#[test]
fn catalog_problems_are_corrupt() {
    // A catalog block that fails its checksum.
    let cat = catalog(vec![], vec![], None);
    let bad = Ptr {
        crc: crc32c(&cat) ^ 1,
        ..ptr_to(2, &cat)
    };
    let what = open_error(craft(&sb(Some(bad), 3), &[cat]));
    assert!(what.starts_with("catalog node at slot 2: "), "{what}");
    // A map node where the catalog belongs.
    let node = leaf(&[(0, ptr_to(2, &[0; PAGE_SIZE]))]);
    let what = open_error(craft(&sb(Some(ptr_to(2, &node)), 3), &[node]));
    assert!(what.starts_with("catalog node at slot 2: "), "{what}");
    // Ids at or past the counter, and ids twice in the chain.
    for (branches, snapshots, want) in [
        (
            vec![entry(10, None, 0, 0)],
            vec![],
            "branch id 10 is not below the next branch id 10",
        ),
        (
            vec![],
            vec![entry(12, None, 0, 0)],
            "snapshot id 12 is not below the next snapshot id 10",
        ),
    ] {
        let cat = catalog(branches, snapshots, None);
        let what = open_error(craft(&sb(Some(ptr_to(2, &cat)), 3), &[cat]));
        assert_eq!(what, want);
    }
    let second = catalog(vec![entry(4, None, 0, 0)], vec![entry(4, None, 0, 0)], None);
    let first = catalog(vec![entry(4, None, 0, 0)], vec![], Some(ptr_to(3, &second)));
    let what = open_error(craft(&sb(Some(ptr_to(2, &first)), 4), &[first, second]));
    assert_eq!(what, "branch id 4 appears twice in the catalog");
    let second = catalog(vec![], vec![entry(4, None, 0, 0)], None);
    let first = catalog(vec![], vec![entry(4, None, 0, 0)], Some(ptr_to(3, &second)));
    let what = open_error(craft(&sb(Some(ptr_to(2, &first)), 4), &[first, second]));
    assert_eq!(what, "snapshot id 4 appears twice in the catalog");
}

#[test]
fn a_catalog_chain_that_loops_is_corrupt() {
    // A pointer back into the chain would need the checksum of a block that
    // holds that very pointer, which cannot be made. So the walk checks for
    // a loop by slot, before the checksum: node 3 points back to node 2
    // with any checksum.
    let back = Ptr {
        slot: Slot(2),
        crc: 0,
    };
    let tail = catalog(vec![], vec![], Some(back));
    let head = catalog(vec![], vec![], Some(ptr_to(3, &tail)));
    let disk = craft(&sb(Some(ptr_to(2, &head)), 4), &[head, tail]);
    assert_eq!(open_error(disk), "the catalog chain loops back to slot 2");
}

#[test]
fn tree_problems_are_corrupt() {
    let page = data(1, 1);
    let p2 = ptr_to(2, &page);
    // The root is a leaf, but the entry says height 2.
    let lf = leaf(&[(0, p2)]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &lf)), 2, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert_eq!(what, "map node at slot 3 has height 1, expected 2");
    // A page pointer past the slot count.
    let lf = leaf(&[(0, ptr_to(9, &page))]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &lf)), 1, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert_eq!(
        what,
        "a pointer to data page slot 9 is past the slot count 5"
    );
    // A node pointer past the slot count.
    let cat = catalog(vec![entry(1, Some(ptr_to(7, &lf)), 1, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert_eq!(
        what,
        "a pointer to map node of height 1 slot 7 is past the slot count 5"
    );
    // A slot used as a page and as a node: the leaf names itself as a page.
    let self_ptr = Ptr {
        slot: Slot(3),
        crc: 0,
    };
    let lf = leaf(&[(0, self_ptr)]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &lf)), 1, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert_eq!(
        what,
        "slot 3 is reached as a map node of height 1 and as a data page"
    );
    // Two pointers to one page with different checksums.
    let other = Ptr { crc: 5, ..p2 };
    let lf = leaf(&[(0, p2), (1, other)]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &lf)), 1, 2)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert!(
        what.starts_with("two pointers to slot 2 hold different checksums"),
        "{what}"
    );
    // A len that is not the highest page.
    let lf = leaf(&[(0, p2)]);
    let cat = catalog(vec![entry(1, Some(ptr_to(3, &lf)), 1, 5)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(4, &cat)), 5), &[page, lf, cat]));
    assert_eq!(
        what,
        "the root at slot 3 says 5 pages, but its highest page is 1"
    );
    // A map node that does not decode: the root points at the data page.
    let cat = catalog(vec![entry(1, Some(p2), 1, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(3, &cat)), 4), &[page, cat]));
    assert!(what.starts_with("map node at slot 2: "), "{what}");
    // The catalog's slot reached again as a map root.
    let cat_slot = Ptr {
        slot: Slot(3),
        crc: 0,
    };
    let cat = catalog(vec![entry(1, Some(cat_slot), 1, 1)], vec![], None);
    let what = open_error(craft(&sb(Some(ptr_to(3, &cat)), 4), &[page, cat]));
    assert_eq!(
        what,
        "slot 3 is reached as a catalog node and as a map node of height 1"
    );
    // Shared subtrees are walked once and counted per pointer.
    let lf = leaf(&[(0, p2)]);
    let root = interior(2, &[(0, ptr_to(3, &lf))]);
    let cat = catalog(
        vec![
            entry(1, Some(ptr_to(4, &root)), 2, 1),
            entry(2, Some(ptr_to(4, &root)), 2, 1),
        ],
        vec![entry(3, Some(ptr_to(3, &lf)), 1, 1)],
        None,
    );
    let disk = craft(&sb(Some(ptr_to(5, &cat)), 6), &[page, lf, root, cat]);
    let store = DurableStore::open(disk, FILE).unwrap();
    let refs: Vec<u32> = (2..6).map(|s| store.space().refs(Slot(s))).collect();
    assert_eq!(refs, [1, 2, 2, 1]);
}
