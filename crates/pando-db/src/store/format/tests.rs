//! Tests of the block format: round trips, the byte layout, and every
//! rejection path.

use super::*;
use proptest::prelude::*;

fn ptr(slot: u64) -> Ptr {
    Ptr {
        slot: Slot(slot),
        // Any checksum: the format only stores it.
        crc: u32::try_from(slot % 0xFFFF).unwrap() ^ 0xA5A5_0000,
    }
}

fn superblock() -> Superblock {
    Superblock {
        generation: Generation(7),
        catalog: Some(ptr(9)),
        slot_count: 10,
        next_branch: 3,
        next_snapshot: 4,
    }
}

fn children(slots: &[(usize, u64)]) -> Box<[Option<Ptr>; FANOUT]> {
    let mut children = Box::new([None; FANOUT]);
    for &(i, slot) in slots {
        children[i] = Some(ptr(slot));
    }
    children
}

fn leaf() -> MapNode {
    MapNode::Leaf {
        children: children(&[(0, 2), (17, 3), (255, MAX_SLOT_COUNT - 1)]),
    }
}

fn interior(height: u8) -> MapNode {
    MapNode::Interior {
        height,
        children: children(&[(1, 5), (200, 6)]),
    }
}

fn entry(id: u64, root: Option<u64>, height: u8, len: PageNo) -> RootEntry {
    RootEntry {
        id,
        root: root.map(ptr),
        height,
        len,
    }
}

fn catalog() -> CatalogNode {
    CatalogNode {
        branches: vec![
            entry(0, None, 0, 0),
            entry(1, Some(20), 1, 256),
            entry(5, Some(21), 2, 257),
        ],
        snapshots: vec![entry(2, Some(22), 4, PageNo::MAX), entry(3, Some(23), 3, 1)],
        next: Some(ptr(30)),
    }
}

/// Recomputes a superblock's own checksum after a test edits its bytes.
fn reseal(mut b: Block) -> Block {
    let crc = crc32c(&b[..sb::CRC]);
    b[sb::CRC..].copy_from_slice(&crc.to_le_bytes());
    b
}

fn set_u64(b: &mut Block, at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn set_u32(b: &mut Block, at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn set_u16(b: &mut Block, at: usize, value: u16) {
    b[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn superblock_with(edit: impl FnOnce(&mut Block)) -> Result<Superblock, FormatError> {
    let mut b = encode_superblock(&superblock());
    edit(&mut b);
    decode_superblock(&reseal(b))
}

fn map_with(edit: impl FnOnce(&mut Block)) -> Result<MapNode, FormatError> {
    let mut b = encode_map_node(&leaf());
    edit(&mut b);
    decode_map_node(&b)
}

fn catalog_with(edit: impl FnOnce(&mut Block)) -> Result<CatalogNode, FormatError> {
    let mut b = encode_catalog_node(&catalog()).unwrap();
    edit(&mut b);
    decode_catalog_node(&b)
}

/// The offset of catalog entry `i` (branches first, then snapshots).
fn entry_at(i: usize) -> usize {
    cat::ENTRIES + cat::ENTRY * i
}

/// Encodes a node with one branch entry and returns what both directions
/// say about it: encode and decode must agree.
fn check_one_entry(e: RootEntry) -> Result<(), FormatError> {
    let node = CatalogNode {
        branches: vec![e],
        ..CatalogNode::default()
    };
    let encoded = encode_catalog_node(&node);
    // Write the entry by hand too, so decode sees it even when encode
    // refuses it.
    let mut b = new_block(BlockKind::CatalogNode);
    set_u16(&mut b, cat::BRANCHES, 1);
    let at = entry_at(0);
    set_u64(&mut b, at + cat::ID, e.id);
    put_ptr(&mut b, at + cat::ROOT, e.root);
    set_u32(&mut b, at + cat::LEN, e.len);
    b[at + cat::HEIGHT] = e.height;
    let decoded = decode_catalog_node(&b);
    match (encoded, decoded) {
        (Ok(encoded), Ok(decoded)) => {
            assert_eq!(encoded, b);
            assert_eq!(decoded, node);
            Ok(())
        }
        (Err(a), Err(b)) => {
            assert_eq!(a, b);
            Err(a)
        }
        (a, b) => panic!("encode and decode disagree: {a:?} {b:?}"),
    }
}

#[test]
fn constants_match_the_layout() {
    assert_eq!(PAGE_SIZE, 4096);
    assert_eq!(MAX_SLOT_COUNT, (1 << 52) - 1);
    assert_eq!(CATALOG_NODE_ENTRIES, 145);
    assert_eq!(map::END, 3080);
    assert!(entry_at(CATALOG_NODE_ENTRIES) <= PAGE_SIZE);
    assert!(entry_at(CATALOG_NODE_ENTRIES + 1) > PAGE_SIZE);
    let magics = [
        BlockKind::Superblock.magic(),
        BlockKind::MapNode.magic(),
        BlockKind::CatalogNode.magic(),
    ];
    assert_ne!(magics[0], magics[1]);
    assert_ne!(magics[0], magics[2]);
    assert_ne!(magics[1], magics[2]);
}

#[test]
fn superblock_round_trips() {
    for sb in [
        superblock(),
        Superblock {
            generation: Generation(0),
            catalog: None,
            slot_count: 2,
            next_branch: 0,
            next_snapshot: 0,
        },
        Superblock {
            generation: Generation(u64::MAX),
            catalog: Some(ptr(MAX_SLOT_COUNT - 1)),
            slot_count: MAX_SLOT_COUNT,
            next_branch: u64::MAX,
            next_snapshot: u64::MAX,
        },
    ] {
        let b = encode_superblock(&sb);
        assert_eq!(decode_superblock(&b), Ok(sb));
    }
}

#[test]
fn superblock_layout() {
    let b = encode_superblock(&superblock());
    assert_eq!(&b[0..4], b"PNDS");
    assert_eq!(b[4..6], [1, 0]);
    assert_eq!(b[8], 7);
    assert_eq!(b[16], 10);
    assert_eq!(b[24], 3);
    assert_eq!(b[32], 4);
    assert_eq!(b[40], 9);
    assert_eq!(u32_at(&b, 48), ptr(9).crc);
    assert_eq!(u32_at(&b, 4092), crc32c(&b[..4092]));
    assert!(b[52..4092].iter().all(|&x| x == 0));
}

#[test]
fn superblock_rejects_bad_headers() {
    let mut b = encode_superblock(&superblock());
    b[0] = b'X';
    assert_eq!(
        decode_superblock(&b),
        Err(FormatError::BadMagic {
            kind: BlockKind::Superblock,
            found: *b"XNDS"
        })
    );
    let mut b = encode_superblock(&superblock());
    b[100] = 1;
    let computed = crc32c(&b[..4092]);
    assert_eq!(
        decode_superblock(&b),
        Err(FormatError::BadChecksum {
            expected: u32_at(&b, 4092),
            computed
        })
    );
    let mut b = encode_superblock(&superblock());
    b[4095] ^= 1;
    assert!(matches!(
        decode_superblock(&b),
        Err(FormatError::BadChecksum { .. })
    ));
    assert_eq!(
        superblock_with(|b| set_u16(b, 4, 2)),
        Err(FormatError::BadVersion {
            kind: BlockKind::Superblock,
            found: 2
        })
    );
    for offset in [6, 7, 52, 1000, 4091] {
        assert_eq!(
            superblock_with(|b| b[offset] = 0x80),
            Err(FormatError::NonzeroReserved {
                kind: BlockKind::Superblock,
                offset
            })
        );
    }
}

#[test]
fn superblock_rejects_bad_values() {
    assert_eq!(
        superblock_with(|b| set_u64(b, 40, 0)),
        Err(FormatError::AbsentWithChecksum {
            place: Place::Catalog,
            crc: ptr(9).crc
        })
    );
    for slot in [1, MAX_SLOT_COUNT, u64::MAX] {
        assert_eq!(
            superblock_with(|b| {
                set_u64(b, 40, slot);
                set_u64(b, 16, MAX_SLOT_COUNT);
            }),
            Err(FormatError::SlotOutOfRange {
                place: Place::Catalog,
                slot
            })
        );
    }
    for count in [0, 1, MAX_SLOT_COUNT + 1, u64::MAX] {
        assert_eq!(
            superblock_with(|b| set_u64(b, 16, count)),
            Err(FormatError::BadSlotCount(count))
        );
    }
    // The catalog is at slot 9, so the file needs at least 10 slots.
    assert_eq!(
        superblock_with(|b| set_u64(b, 16, 9)),
        Err(FormatError::PastSlotCount {
            slot: 9,
            slot_count: 9
        })
    );
    // With no catalog, 2 slots is enough.
    let empty = superblock_with(|b| {
        b[40..52].fill(0);
        set_u64(b, 16, 2);
    })
    .unwrap();
    assert_eq!(empty.catalog, None);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "invalid superblock")]
fn encoding_a_bad_superblock_panics_in_debug_builds() {
    let _ = encode_superblock(&Superblock {
        slot_count: 1,
        ..superblock()
    });
}

#[test]
fn map_node_round_trips() {
    let nodes = [
        leaf(),
        interior(2),
        interior(3),
        interior(MAX_HEIGHT),
        MapNode::Leaf {
            children: Box::new([Some(ptr(2)); FANOUT]),
        },
    ];
    for node in nodes {
        let b = encode_map_node(&node);
        assert_eq!(decode_map_node(&b), Ok(node));
    }
}

#[test]
fn map_node_layout() {
    let node = leaf();
    assert_eq!(node.height(), 1);
    assert_eq!(node.children()[17], Some(ptr(3)));
    assert_eq!(interior(3).height(), 3);
    assert_eq!(interior(3).children()[200], Some(ptr(6)));
    let b = encode_map_node(&node);
    assert_eq!(&b[0..4], b"PNDM");
    assert_eq!(b[4..6], [1, 0]);
    assert_eq!(b[6], 1);
    assert_eq!(u64_at(&b, 8), 2);
    assert_eq!(u64_at(&b, 8 + 12 * 17), 3);
    assert_eq!(u32_at(&b, 8 + 12 * 17 + 8), ptr(3).crc);
    assert_eq!(u64_at(&b, 8 + 12 * 255), MAX_SLOT_COUNT - 1);
    assert!(b[8 + 12..8 + 12 * 17].iter().all(|&x| x == 0));
    assert!(b[3080..].iter().all(|&x| x == 0));
    assert_eq!(encode_map_node(&interior(4))[6], 4);
}

#[test]
fn map_node_rejects_bad_headers() {
    assert_eq!(
        map_with(|b| b[3] = 0),
        Err(FormatError::BadMagic {
            kind: BlockKind::MapNode,
            found: *b"PND\0"
        })
    );
    assert_eq!(
        map_with(|b| set_u16(b, 4, 0)),
        Err(FormatError::BadVersion {
            kind: BlockKind::MapNode,
            found: 0
        })
    );
    for offset in [7, 3080, 4095] {
        assert_eq!(
            map_with(|b| b[offset] = 1),
            Err(FormatError::NonzeroReserved {
                kind: BlockKind::MapNode,
                offset
            })
        );
    }
}

#[test]
fn map_node_rejects_bad_values() {
    for height in [0, 5, 255] {
        assert_eq!(
            map_with(|b| b[6] = height),
            Err(FormatError::BadMapHeight(height))
        );
    }
    assert_eq!(
        map_with(|b| b[8..3080].fill(0)),
        Err(FormatError::EmptyMapNode)
    );
    assert_eq!(
        map_with(|b| set_u64(b, 8 + 12 * 17, 0)),
        Err(FormatError::AbsentWithChecksum {
            place: Place::Child(17),
            crc: ptr(3).crc
        })
    );
    for slot in [1, MAX_SLOT_COUNT] {
        assert_eq!(
            map_with(|b| set_u64(b, 8 + 12 * 17, slot)),
            Err(FormatError::SlotOutOfRange {
                place: Place::Child(17),
                slot
            })
        );
    }
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "invalid map node")]
fn encoding_a_bad_map_node_panics_in_debug_builds() {
    // A level-1 node is a leaf: Interior with height 1 has no encoding.
    let _ = encode_map_node(&interior(1));
}

#[test]
fn catalog_node_round_trips() {
    let full = CatalogNode {
        branches: (0..100).map(|i| entry(i * 2, Some(i + 2), 1, 1)).collect(),
        snapshots: (0..45).map(|i| entry(i, None, 0, 0)).collect(),
        next: None,
    };
    assert_eq!(full.branches.len() + full.snapshots.len(), 145);
    let only_snapshots = CatalogNode {
        snapshots: vec![entry(u64::MAX, Some(2), 2, 65_536)],
        ..CatalogNode::default()
    };
    for node in [catalog(), CatalogNode::default(), full, only_snapshots] {
        let b = encode_catalog_node(&node).unwrap();
        assert_eq!(decode_catalog_node(&b), Ok(node));
    }
}

#[test]
fn catalog_node_layout() {
    let b = encode_catalog_node(&catalog()).unwrap();
    assert_eq!(&b[0..4], b"PNDC");
    assert_eq!(b[4..6], [1, 0]);
    assert_eq!(u16_at(&b, 8), 3);
    assert_eq!(u16_at(&b, 10), 2);
    assert_eq!(u64_at(&b, 12), 30);
    assert_eq!(u32_at(&b, 20), ptr(30).crc);
    // Branch 2: id 5, root slot 21, len 257, height 2.
    let at = 24 + 28 * 2;
    assert_eq!(u64_at(&b, at), 5);
    assert_eq!(u64_at(&b, at + 8), 21);
    assert_eq!(u32_at(&b, at + 16), ptr(21).crc);
    assert_eq!(u32_at(&b, at + 20), 257);
    assert_eq!(b[at + 24], 2);
    // Snapshot 0 follows the branches.
    assert_eq!(u64_at(&b, 24 + 28 * 3), 2);
    assert!(b[24 + 28 * 5..].iter().all(|&x| x == 0));
}

#[test]
fn catalog_node_rejects_bad_headers() {
    assert_eq!(
        decode_catalog_node(&encode_map_node(&leaf())),
        Err(FormatError::BadMagic {
            kind: BlockKind::CatalogNode,
            found: *b"PNDM"
        })
    );
    assert_eq!(
        catalog_with(|b| set_u16(b, 4, 0x0100)),
        Err(FormatError::BadVersion {
            kind: BlockKind::CatalogNode,
            found: 256
        })
    );
    // The header, an entry's reserved bytes, and the bytes after the last
    // entry, inside and past the space of unused entries.
    for offset in [6, 7, entry_at(1) + 25, entry_at(4) + 27, entry_at(5), 4095] {
        assert_eq!(
            catalog_with(|b| b[offset] = 1),
            Err(FormatError::NonzeroReserved {
                kind: BlockKind::CatalogNode,
                offset
            })
        );
    }
}

#[test]
fn catalog_node_rejects_too_many_entries() {
    for (branches, snapshots) in [(146, 0), (0, 146), (100, 46), (u16::MAX, u16::MAX)] {
        assert_eq!(
            catalog_with(|b| {
                set_u16(b, 8, branches);
                set_u16(b, 10, snapshots);
            }),
            Err(FormatError::TooManyEntries {
                entries: usize::from(branches) + usize::from(snapshots),
                max: 145
            })
        );
    }
    let node = CatalogNode {
        branches: (0..146).map(|i| entry(i, None, 0, 0)).collect(),
        ..CatalogNode::default()
    };
    assert_eq!(
        encode_catalog_node(&node),
        Err(FormatError::TooManyEntries {
            entries: 146,
            max: 145
        })
    );
    // A count that is too low leaves an entry in the reserved tail.
    assert_eq!(
        catalog_with(|b| set_u16(b, 10, 1)),
        Err(FormatError::NonzeroReserved {
            kind: BlockKind::CatalogNode,
            offset: entry_at(4)
        })
    );
}

#[test]
fn catalog_node_rejects_bad_pointers() {
    assert_eq!(
        catalog_with(|b| set_u64(b, 12, 0)),
        Err(FormatError::AbsentWithChecksum {
            place: Place::Next,
            crc: ptr(30).crc
        })
    );
    assert_eq!(
        catalog_with(|b| set_u64(b, 12, 1)),
        Err(FormatError::SlotOutOfRange {
            place: Place::Next,
            slot: 1
        })
    );
    assert_eq!(
        catalog_with(|b| set_u64(b, entry_at(3) + 8, 0)),
        Err(FormatError::AbsentWithChecksum {
            place: Place::Snapshot(0),
            crc: ptr(22).crc
        })
    );
    assert_eq!(
        catalog_with(|b| set_u64(b, entry_at(1) + 8, MAX_SLOT_COUNT)),
        Err(FormatError::SlotOutOfRange {
            place: Place::Branch(1),
            slot: MAX_SLOT_COUNT
        })
    );
    let node = CatalogNode {
        next: Some(ptr(0)),
        ..CatalogNode::default()
    };
    assert_eq!(
        encode_catalog_node(&node),
        Err(FormatError::SlotOutOfRange {
            place: Place::Next,
            slot: 0
        })
    );
}

#[test]
fn entries_need_root_height_and_len_to_agree() {
    let place = Place::Branch(0);
    assert_eq!(check_one_entry(entry(1, None, 0, 0)), Ok(()));
    assert_eq!(
        check_one_entry(entry(1, None, 5, 0)),
        Err(FormatError::BadEntryHeight { place, height: 5 })
    );
    assert_eq!(
        check_one_entry(entry(1, Some(2), 255, 1)),
        Err(FormatError::BadEntryHeight { place, height: 255 })
    );
    assert_eq!(
        check_one_entry(entry(1, None, 1, 0)),
        Err(FormatError::RootHeightMismatch {
            place,
            has_root: false,
            height: 1
        })
    );
    assert_eq!(
        check_one_entry(entry(1, Some(2), 0, 1)),
        Err(FormatError::RootHeightMismatch {
            place,
            has_root: true,
            height: 0
        })
    );
    assert_eq!(
        check_one_entry(entry(1, None, 0, 1)),
        Err(FormatError::BadLen {
            place,
            len: 1,
            height: 0
        })
    );
    assert_eq!(
        check_one_entry(entry(1, Some(1), 1, 1)),
        Err(FormatError::SlotOutOfRange { place, slot: 1 })
    );
    // The most pages each height holds, and one more. The height may be
    // more than len needs.
    for (height, max) in [(1, 256), (2, 65_536), (3, 16_777_216)] {
        assert_eq!(check_one_entry(entry(1, Some(2), height, 1)), Ok(()));
        assert_eq!(check_one_entry(entry(1, Some(2), height, max)), Ok(()));
        for len in [0, max + 1] {
            assert_eq!(
                check_one_entry(entry(1, Some(2), height, len)),
                Err(FormatError::BadLen { place, len, height })
            );
        }
    }
    assert_eq!(check_one_entry(entry(1, Some(2), 4, PageNo::MAX)), Ok(()));
    assert_eq!(
        check_one_entry(entry(1, Some(2), 4, 0)),
        Err(FormatError::BadLen {
            place,
            len: 0,
            height: 4
        })
    );
}

#[test]
fn ids_strictly_increase() {
    let e = |id| entry(id, None, 0, 0);
    let both = |branches: Vec<RootEntry>, snapshots: Vec<RootEntry>| {
        let node = CatalogNode {
            branches,
            snapshots,
            next: None,
        };
        let result = encode_catalog_node(&node);
        // Decode sees the same bytes, written past the check.
        let b = write_catalog(&node);
        assert_eq!(result.clone().err(), decode_catalog_node(&b).err());
        result.map(|_| ())
    };
    assert_eq!(both(vec![e(1), e(2)], vec![e(1), e(2)]), Ok(()));
    assert_eq!(
        both(vec![e(1), e(1)], vec![]),
        Err(FormatError::DuplicateId {
            place: Place::Branch(1),
            id: 1
        })
    );
    assert_eq!(
        both(vec![e(4)], vec![e(0), e(9), e(3)]),
        Err(FormatError::IdsOutOfOrder {
            place: Place::Snapshot(2),
            id: 3,
            previous: 9
        })
    );
}

#[test]
fn each_decoder_rejects_the_other_kinds() {
    let sb = encode_superblock(&superblock());
    let map = encode_map_node(&leaf());
    let cat = encode_catalog_node(&catalog()).unwrap();
    let data = [0x5A; PAGE_SIZE];
    for b in [&map, &cat, &data] {
        assert!(matches!(
            decode_superblock(b),
            Err(FormatError::BadMagic { .. })
        ));
    }
    for b in [&sb, &cat, &data] {
        assert!(matches!(
            decode_map_node(b),
            Err(FormatError::BadMagic { .. })
        ));
    }
    for b in [&sb, &map, &data] {
        assert!(matches!(
            decode_catalog_node(b),
            Err(FormatError::BadMagic { .. })
        ));
    }
}

#[test]
fn verify_block_checks_the_pointer_checksum() {
    let b = encode_map_node(&leaf());
    let good = Ptr {
        slot: Slot(2),
        crc: crc32c(&b),
    };
    assert_eq!(verify_block(good, &b), Ok(()));
    let bad = Ptr {
        crc: good.crc ^ 1,
        ..good
    };
    assert_eq!(
        verify_block(bad, &b),
        Err(FormatError::BadChecksum {
            expected: bad.crc,
            computed: good.crc
        })
    );
}

#[test]
fn block_errors_say_what_is_wrong() {
    let cases = [
        (
            FormatError::BadMagic {
                kind: BlockKind::Superblock,
                found: *b"ABCD",
            },
            "not a superblock: magic is [41, 42, 43, 44], expected [50, 4e, 44, 53]",
        ),
        (
            FormatError::BadVersion {
                kind: BlockKind::MapNode,
                found: 9,
            },
            "map node has format version 9, expected 1",
        ),
        (
            FormatError::BadChecksum {
                expected: 1,
                computed: 0xABCD,
            },
            "checksum mismatch: expected 0x00000001, bytes give 0x0000abcd",
        ),
        (
            FormatError::NonzeroReserved {
                kind: BlockKind::CatalogNode,
                offset: 6,
            },
            "catalog node has a nonzero reserved byte at offset 6",
        ),
        (
            FormatError::AbsentWithChecksum {
                place: Place::Catalog,
                crc: 2,
            },
            "catalog pointer has slot 0 but checksum 0x00000002",
        ),
        (
            FormatError::SlotOutOfRange {
                place: Place::Child(3),
                slot: 1,
            },
            "child 3 names slot 1, outside 2 to 4503599627370494",
        ),
        (
            FormatError::BadSlotCount(1),
            "slot count 1 is outside 2 to 4503599627370495",
        ),
        (
            FormatError::PastSlotCount {
                slot: 9,
                slot_count: 9,
            },
            "catalog pointer names slot 9, past the slot count 9",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}

#[test]
fn node_errors_say_what_is_wrong() {
    let cases = [
        (
            FormatError::BadMapHeight(0),
            "map node height 0 is invalid: a leaf is 1, an interior node 2 to 4",
        ),
        (FormatError::EmptyMapNode, "map node has no children"),
        (
            FormatError::TooManyEntries {
                entries: 146,
                max: 145,
            },
            "catalog node has 146 entries, at most 145 fit",
        ),
        (
            FormatError::BadEntryHeight {
                place: Place::Branch(2),
                height: 5,
            },
            "branch entry 2 has height 5, above 4",
        ),
        (
            FormatError::RootHeightMismatch {
                place: Place::Snapshot(1),
                has_root: true,
                height: 0,
            },
            "snapshot entry 1 has a root but height 0",
        ),
        (
            FormatError::RootHeightMismatch {
                place: Place::Snapshot(1),
                has_root: false,
                height: 2,
            },
            "snapshot entry 1 has no root but height 2",
        ),
        (
            FormatError::BadLen {
                place: Place::Branch(0),
                len: 257,
                height: 1,
            },
            "branch entry 0 has len 257, which height 1 cannot hold",
        ),
        (
            FormatError::DuplicateId {
                place: Place::Branch(1),
                id: 4,
            },
            "branch entry 1 repeats id 4",
        ),
        (
            FormatError::IdsOutOfOrder {
                place: Place::Snapshot(2),
                id: 3,
                previous: 9,
            },
            "snapshot entry 2 has id 3, below the id 9 before it",
        ),
        (
            FormatError::AbsentWithChecksum {
                place: Place::Next,
                crc: 1,
            },
            "next pointer has slot 0 but checksum 0x00000001",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
    let error: Box<dyn std::error::Error> = Box::new(FormatError::EmptyMapNode);
    assert!(error.source().is_none());
}

/// Every single-byte change to a valid block is rejected, or decodes to a
/// value that encodes back to the changed bytes: no byte is ignored.
#[test]
fn single_byte_changes_are_rejected_or_round_trip() {
    let blocks = [
        encode_superblock(&superblock()),
        encode_map_node(&leaf()),
        encode_map_node(&interior(3)),
        encode_catalog_node(&catalog()).unwrap(),
    ];
    for original in blocks {
        for offset in 0..PAGE_SIZE {
            for flip in [0x01, 0x80, 0xFF] {
                let mut b = original;
                b[offset] ^= flip;
                assert_round_trips(&b);
                // For the superblock, also past its own checksum.
                assert_round_trips(&reseal(b));
            }
        }
    }
}

/// If `b` decodes as any kind, it encodes back to the same bytes.
fn assert_round_trips(b: &Block) {
    if let Ok(sb) = decode_superblock(b) {
        assert_eq!(&encode_superblock(&sb), b);
    }
    if let Ok(node) = decode_map_node(b) {
        assert_eq!(&encode_map_node(&node), b);
    }
    if let Ok(node) = decode_catalog_node(b) {
        assert_eq!(&encode_catalog_node(&node).unwrap(), b);
    }
}

fn any_ptr() -> impl Strategy<Value = Ptr> {
    (FIRST_SLOT.0..MAX_SLOT_COUNT, any::<u32>()).prop_map(|(slot, crc)| Ptr {
        slot: Slot(slot),
        crc,
    })
}

fn any_superblock() -> impl Strategy<Value = Superblock> {
    (2..=MAX_SLOT_COUNT)
        .prop_flat_map(|slot_count| {
            let catalog =
                (FIRST_SLOT.0..slot_count.max(3), any::<u32>()).prop_map(move |(slot, crc)| {
                    (slot < slot_count).then_some(Ptr {
                        slot: Slot(slot),
                        crc,
                    })
                });
            (
                Just(slot_count),
                prop::option::of(catalog).prop_map(Option::flatten),
                any::<[u64; 3]>(),
            )
        })
        .prop_map(|(slot_count, catalog, [g, b, s])| Superblock {
            generation: Generation(g),
            catalog,
            slot_count,
            next_branch: b,
            next_snapshot: s,
        })
}

fn any_map_node() -> impl Strategy<Value = MapNode> {
    (
        1..=MAX_HEIGHT,
        prop::collection::vec(prop::option::weighted(0.2, any_ptr()), FANOUT),
        0..FANOUT,
        any_ptr(),
    )
        .prop_map(|(height, list, i, fallback)| {
            let mut children = Box::new([None; FANOUT]);
            children.copy_from_slice(&list);
            if children.iter().all(Option::is_none) {
                children[i] = Some(fallback);
            }
            if height == 1 {
                MapNode::Leaf { children }
            } else {
                MapNode::Interior { height, children }
            }
        })
}

/// An entry body (root, height, len) that is valid.
fn any_entry_body() -> impl Strategy<Value = (Option<Ptr>, u8, PageNo)> {
    prop_oneof![
        Just((None, 0, 0)),
        (any_ptr(), 1..=MAX_HEIGHT).prop_flat_map(|(root, height)| {
            let max = if height >= 4 {
                PageNo::MAX
            } else {
                1 << (8 * u32::from(height))
            };
            (Just(Some(root)), Just(height), 1..=max)
        }),
    ]
}

fn any_entries(max: usize) -> impl Strategy<Value = Vec<RootEntry>> {
    prop::collection::btree_map(any::<u64>(), any_entry_body(), 0..=max).prop_map(|map| {
        map.into_iter()
            .map(|(id, (root, height, len))| RootEntry {
                id,
                root,
                height,
                len,
            })
            .collect()
    })
}

fn any_catalog_node() -> impl Strategy<Value = CatalogNode> {
    (0..=CATALOG_NODE_ENTRIES)
        .prop_flat_map(|split| {
            (
                any_entries(split),
                any_entries(CATALOG_NODE_ENTRIES - split),
                prop::option::of(any_ptr()),
            )
        })
        .prop_map(|(branches, snapshots, next)| CatalogNode {
            branches,
            snapshots,
            next,
        })
}

/// Random changes to a valid block: `(offset, xor)` pairs.
fn any_changes() -> impl Strategy<Value = Vec<(usize, u8)>> {
    prop::collection::vec((0..PAGE_SIZE, 1..=u8::MAX), 1..4)
}

fn changed(mut b: Block, changes: &[(usize, u8)]) -> Block {
    for &(offset, xor) in changes {
        b[offset] ^= xor;
    }
    b
}

proptest! {
    #[test]
    fn superblocks_round_trip(sb in any_superblock(), changes in any_changes()) {
        let b = encode_superblock(&sb);
        prop_assert_eq!(decode_superblock(&b), Ok(sb));
        assert_round_trips(&reseal(changed(b, &changes)));
    }

    #[test]
    fn map_nodes_round_trip(node in any_map_node(), changes in any_changes()) {
        let b = encode_map_node(&node);
        prop_assert_eq!(decode_map_node(&b), Ok(node));
        assert_round_trips(&changed(b, &changes));
    }

    #[test]
    fn catalog_nodes_round_trip(node in any_catalog_node(), changes in any_changes()) {
        let b = encode_catalog_node(&node).unwrap();
        prop_assert_eq!(decode_catalog_node(&b), Ok(node));
        assert_round_trips(&changed(b, &changes));
    }

    #[test]
    fn random_blocks_never_panic(bytes in prop::collection::vec(any::<u8>(), PAGE_SIZE)) {
        let mut b = [0; PAGE_SIZE];
        b.copy_from_slice(&bytes);
        assert_round_trips(&b);
        for kind in [BlockKind::Superblock, BlockKind::MapNode, BlockKind::CatalogNode] {
            b[..4].copy_from_slice(&kind.magic());
            b[4..6].copy_from_slice(&VERSION.to_le_bytes());
            assert_round_trips(&b);
            assert_round_trips(&reseal(b));
        }
    }
}
