//! The on-disk format: encode and decode one 4096-byte slot. No IO.
//!
//! Slots 0 and 1 hold the two superblocks. Every other slot holds a data
//! page, a map node or a catalog node. Data pages are stored as they are,
//! with no header. This module encodes and decodes the three kinds of
//! metadata block: [`Superblock`], [`MapNode`] and [`CatalogNode`].
//!
//! # Rules for every block
//!
//! - Integers are little endian.
//! - Bytes 0 to 3 are a magic number, one per kind, so a slot of the wrong
//!   kind is rejected. Bytes 4 and 5 are the format version, now
//!   [`VERSION`]. A decoder rejects any other version.
//! - Every byte that the tables below do not name is reserved. It is zero
//!   when written, and a decoder rejects a block where it is not.
//! - Decoders are strict: a block that decodes has exactly one meaning, and
//!   encoding the decoded value gives back the same 4096 bytes. So a value
//!   has one encoding, and nothing can hide in a block that decodes.
//! - Decoders never panic, and allocate at most one fixed-size node.
//!
//! # Pointers
//!
//! A pointer ([`Ptr`]) takes 12 bytes:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | slot number |
//! | 8 | 4 | CRC-32C of the slot's 4096 bytes |
//!
//! No pointer (`None`) is 12 zero bytes. Slot 0 is a superblock, so it can
//! never be pointed to, and a zero slot with a nonzero checksum is rejected.
//! A pointer names a slot from [`FIRST_SLOT`] up to `MAX_SLOT_COUNT - 1`.
//! [`MAX_SLOT_COUNT`] is the most slots whose byte offsets fit in a `u64`.
//!
//! # Checksums
//!
//! The superblock checksums itself: the CRC-32C of bytes 0 to 4091 is
//! stored in bytes 4092 to 4095. Open reads both superblocks with no parent
//! to check them against, so each must be able to say on its own whether it
//! was written in full. A torn superblock write fails the check, and
//! recovery uses the other superblock.
//!
//! Map and catalog nodes carry no checksum of their own. A node is only
//! ever reached through a pointer, from the superblock, a catalog node or a
//! map node, and that pointer holds the CRC-32C of the node's whole slot.
//! The reader checks it ([`verify_block`]) before decoding. That catches
//! all a checksum inside the node would catch, torn or corrupt writes, and
//! also what an inner checksum cannot: a stale slot, one that still holds
//! an older valid node. The chain starts at the superblock, so every block
//! reachable from a valid superblock is checked once, by its parent.
//!
//! # Superblock (magic `PNDS`)
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | magic `PNDS` |
//! | 4 | 2 | version |
//! | 6 | 2 | reserved |
//! | 8 | 8 | generation |
//! | 16 | 8 | slot count, 2 to [`MAX_SLOT_COUNT`] |
//! | 24 | 8 | next branch id |
//! | 32 | 8 | next snapshot id |
//! | 40 | 12 | catalog pointer, below the slot count |
//! | 52 | 4040 | reserved |
//! | 4092 | 4 | CRC-32C of bytes 0 to 4091 |
//!
//! # Map node (magic `PNDM`)
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | magic `PNDM` |
//! | 4 | 2 | version |
//! | 6 | 1 | height: 1 for a leaf, 2 to 4 for an interior node |
//! | 7 | 1 | reserved |
//! | 8 | 3072 | 256 child pointers, child `i` at `8 + 12 * i` |
//! | 3080 | 1016 | reserved |
//!
//! All 256 pointers fit at fixed places (256 times 12 bytes is 3072), so a
//! node needs no presence bitmap: an absent child is 12 zero bytes, and
//! child `i` can be read without decoding the others. A node has at least
//! one child, as in the in-memory map, which removes empty nodes.
//!
//! # Catalog node (magic `PNDC`)
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | magic `PNDC` |
//! | 4 | 2 | version |
//! | 6 | 2 | reserved |
//! | 8 | 2 | branch count `b` |
//! | 10 | 2 | snapshot count `s`, with `b + s` at most [`CATALOG_NODE_ENTRIES`] |
//! | 12 | 12 | next catalog node pointer |
//! | 24 | `28 * (b + s)` | the `b` branch entries, then the `s` snapshot entries |
//! | `24 + 28 * (b + s)` | rest | reserved |
//!
//! Each entry ([`RootEntry`]) takes 28 bytes:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | id |
//! | 8 | 12 | root pointer |
//! | 20 | 4 | len, the SQLite page count |
//! | 24 | 1 | height |
//! | 25 | 3 | reserved |
//!
//! Ids are strictly increasing within the branches and within the
//! snapshots of one node, so the order is fixed and an id appears once.
//! An entry with no root has height 0 and len 0. An entry with a root has
//! height 1 to 4 and len at least 1, and a tree of that height can hold
//! page `len`. The height may be more than `len` needs, because the
//! in-memory map does not always lower a tree when pages above go away.

use std::fmt;
use std::ops::Range;

use super::crc::crc32c;
use super::{FIRST_SLOT, Generation, Ptr, Slot};
use crate::pagemap::{PAGE_SIZE, PageNo};

/// The bytes of one slot.
pub type Block = [u8; PAGE_SIZE];

/// The format version every block carries.
pub const VERSION: u16 = 1;

/// The most slots a file can have: slot `n` starts at byte `n * 4096`, and
/// every byte of the last slot must have an offset that fits in a `u64`.
pub const MAX_SLOT_COUNT: u64 = u64::MAX / 4096;

/// Children per map node.
pub const FANOUT: usize = 256;

/// The greatest height of a map tree: 4 levels hold every `u32` page.
pub const MAX_HEIGHT: u8 = 4;

/// Entries (branches + snapshots) that fit in one catalog node.
pub const CATALOG_NODE_ENTRIES: usize = (PAGE_SIZE - cat::ENTRIES) / cat::ENTRY;

/// Size of an encoded pointer.
const PTR: usize = 12;
/// Where the magic and the version are in every block.
const MAGIC: usize = 0;
const VERSION_AT: usize = 4;

/// Superblock offsets.
mod sb {
    pub const RESERVED: usize = 6;
    pub const GENERATION: usize = 8;
    pub const SLOT_COUNT: usize = 16;
    pub const NEXT_BRANCH: usize = 24;
    pub const NEXT_SNAPSHOT: usize = 32;
    pub const CATALOG: usize = 40;
    pub const END: usize = 52;
    pub const CRC: usize = 4092;
}

/// Map node offsets.
mod map {
    pub const HEIGHT: usize = 6;
    pub const RESERVED: usize = 7;
    pub const CHILDREN: usize = 8;
    pub const END: usize = CHILDREN + super::PTR * super::FANOUT;
}

/// Catalog node offsets. Entry fields are relative to the entry.
mod cat {
    pub const RESERVED: usize = 6;
    pub const BRANCHES: usize = 8;
    pub const SNAPSHOTS: usize = 10;
    pub const NEXT: usize = 12;
    pub const ENTRIES: usize = 24;
    pub const ENTRY: usize = 28;
    pub const ID: usize = 0;
    pub const ROOT: usize = 8;
    pub const LEN: usize = 20;
    pub const HEIGHT: usize = 24;
    pub const ENTRY_RESERVED: usize = 25;
}

/// The head of the file. Slots 0 and 1 each hold one; the valid one with
/// the higher generation is the current state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Superblock {
    /// The commit this superblock ends.
    pub generation: Generation,
    /// Head of the catalog, `None` when there are no branches or snapshots.
    pub catalog: Option<Ptr>,
    /// Slots in use in the file, at least 2.
    pub slot_count: u64,
    /// The next branch id. Ids are never reused, so this survives restarts.
    pub next_branch: u64,
    /// The next snapshot id.
    pub next_snapshot: u64,
}

/// One branch or snapshot: the root of its page map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootEntry {
    /// The branch or snapshot id.
    pub id: u64,
    /// The root map node, `None` for an empty map.
    pub root: Option<Ptr>,
    /// Levels of the tree: 0 when `root` is `None`, else 1 to 4.
    pub height: u8,
    /// The SQLite page count.
    pub len: PageNo,
}

/// One node of the catalog, which is a chain of nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogNode {
    /// Branch entries, ids strictly increasing.
    pub branches: Vec<RootEntry>,
    /// Snapshot entries, ids strictly increasing.
    pub snapshots: Vec<RootEntry>,
    /// The next node of the chain.
    pub next: Option<Ptr>,
}

/// One node of a page map tree. A node at level `l` (1 is the leaf level)
/// picks its child by byte `l - 1` of the key, as `RadixMap` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapNode {
    /// Children are map nodes one level down. `height` is 2 to 4.
    Interior {
        /// The level of this node.
        height: u8,
        /// The child nodes.
        children: Box<[Option<Ptr>; FANOUT]>,
    },
    /// Children are data pages.
    Leaf {
        /// The pages.
        children: Box<[Option<Ptr>; FANOUT]>,
    },
}

impl MapNode {
    /// The level of the node: 1 for a leaf.
    #[must_use]
    pub fn height(&self) -> u8 {
        match self {
            Self::Interior { height, .. } => *height,
            Self::Leaf { .. } => 1,
        }
    }

    /// The child pointers.
    #[must_use]
    pub fn children(&self) -> &[Option<Ptr>; FANOUT] {
        match self {
            Self::Interior { children, .. } | Self::Leaf { children } => children,
        }
    }
}

/// The kind of a block, named in errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    /// A [`Superblock`].
    Superblock,
    /// A [`MapNode`].
    MapNode,
    /// A [`CatalogNode`].
    CatalogNode,
}

impl BlockKind {
    /// The magic number in bytes 0 to 3.
    #[must_use]
    pub const fn magic(self) -> [u8; 4] {
        match self {
            Self::Superblock => *b"PNDS",
            Self::MapNode => *b"PNDM",
            Self::CatalogNode => *b"PNDC",
        }
    }
}

impl fmt::Display for BlockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Superblock => "superblock",
            Self::MapNode => "map node",
            Self::CatalogNode => "catalog node",
        })
    }
}

/// Where in a block a bad pointer or entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// The superblock's catalog pointer.
    Catalog,
    /// A map node's child.
    Child(usize),
    /// A catalog node's next pointer.
    Next,
    /// A catalog node's branch entry, counted from 0.
    Branch(usize),
    /// A catalog node's snapshot entry, counted from 0.
    Snapshot(usize),
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Catalog => f.write_str("catalog pointer"),
            Self::Child(i) => write!(f, "child {i}"),
            Self::Next => f.write_str("next pointer"),
            Self::Branch(i) => write!(f, "branch entry {i}"),
            Self::Snapshot(i) => write!(f, "snapshot entry {i}"),
        }
    }
}

/// Why a block does not decode, or a value cannot be encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatError {
    /// Bytes 0 to 3 are not the magic number of the expected kind.
    BadMagic {
        /// The kind the caller asked for.
        kind: BlockKind,
        /// The bytes found.
        found: [u8; 4],
    },
    /// The format version is not [`VERSION`].
    BadVersion {
        /// The kind of block.
        kind: BlockKind,
        /// The version found.
        found: u16,
    },
    /// The block's bytes do not match their checksum: the superblock's own,
    /// or the one in the pointer to the block.
    BadChecksum {
        /// The checksum stored.
        expected: u32,
        /// The checksum of the bytes.
        computed: u32,
    },
    /// A reserved byte is not zero.
    NonzeroReserved {
        /// The kind of block.
        kind: BlockKind,
        /// The offset of the first nonzero reserved byte.
        offset: usize,
    },
    /// A pointer with slot 0 (no pointer) has a nonzero checksum.
    AbsentWithChecksum {
        /// Where the pointer is.
        place: Place,
        /// The checksum found.
        crc: u32,
    },
    /// A pointer names slot 1, or a slot at or past [`MAX_SLOT_COUNT`].
    SlotOutOfRange {
        /// Where the pointer is.
        place: Place,
        /// The slot named.
        slot: u64,
    },
    /// A superblock's slot count is below 2 or above [`MAX_SLOT_COUNT`].
    BadSlotCount(u64),
    /// The superblock's catalog pointer is at or past its slot count.
    PastSlotCount {
        /// The slot named.
        slot: u64,
        /// The superblock's slot count.
        slot_count: u64,
    },
    /// A map node's height is not 1 to 4, or an interior node's is 1.
    BadMapHeight(u8),
    /// A map node has no children.
    EmptyMapNode,
    /// A catalog node has more than [`CATALOG_NODE_ENTRIES`] entries.
    TooManyEntries {
        /// The entries asked for.
        entries: usize,
        /// [`CATALOG_NODE_ENTRIES`].
        max: usize,
    },
    /// An entry's height is above [`MAX_HEIGHT`].
    BadEntryHeight {
        /// Which entry.
        place: Place,
        /// The height found.
        height: u8,
    },
    /// An entry has a root with height 0, or no root with a height.
    RootHeightMismatch {
        /// Which entry.
        place: Place,
        /// Whether the entry has a root.
        has_root: bool,
        /// The height found.
        height: u8,
    },
    /// An entry's len does not fit its tree: not 0 with no root, 0 with a
    /// root, or more pages than a tree of its height can hold.
    BadLen {
        /// Which entry.
        place: Place,
        /// The len found.
        len: PageNo,
        /// The entry's height.
        height: u8,
    },
    /// An id appears twice in a row of branches or snapshots.
    DuplicateId {
        /// The second entry with the id.
        place: Place,
        /// The id.
        id: u64,
    },
    /// An id is lower than the one before it.
    IdsOutOfOrder {
        /// The entry with the lower id.
        place: Place,
        /// Its id.
        id: u64,
        /// The id of the entry before it.
        previous: u64,
    },
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic { kind, found } => write!(
                f,
                "not a {kind}: magic is {found:02x?}, expected {:02x?}",
                kind.magic()
            ),
            Self::BadVersion { kind, found } => {
                write!(f, "{kind} has format version {found}, expected {VERSION}")
            }
            Self::BadChecksum { expected, computed } => write!(
                f,
                "checksum mismatch: expected {expected:#010x}, bytes give {computed:#010x}"
            ),
            Self::NonzeroReserved { kind, offset } => {
                write!(f, "{kind} has a nonzero reserved byte at offset {offset}")
            }
            Self::AbsentWithChecksum { place, crc } => {
                write!(f, "{place} has slot 0 but checksum {crc:#010x}")
            }
            Self::SlotOutOfRange { place, slot } => write!(
                f,
                "{place} names slot {slot}, outside {} to {}",
                FIRST_SLOT.0,
                MAX_SLOT_COUNT - 1
            ),
            Self::BadSlotCount(count) => {
                write!(f, "slot count {count} is outside 2 to {MAX_SLOT_COUNT}")
            }
            Self::PastSlotCount { slot, slot_count } => write!(
                f,
                "catalog pointer names slot {slot}, past the slot count {slot_count}"
            ),
            Self::BadMapHeight(height) => write!(
                f,
                "map node height {height} is invalid: a leaf is 1, an interior node 2 to {MAX_HEIGHT}"
            ),
            Self::EmptyMapNode => f.write_str("map node has no children"),
            Self::TooManyEntries { entries, max } => {
                write!(f, "catalog node has {entries} entries, at most {max} fit")
            }
            Self::BadEntryHeight { place, height } => {
                write!(f, "{place} has height {height}, above {MAX_HEIGHT}")
            }
            Self::RootHeightMismatch {
                place,
                has_root: true,
                height,
            } => write!(f, "{place} has a root but height {height}"),
            Self::RootHeightMismatch {
                place,
                has_root: false,
                height,
            } => write!(f, "{place} has no root but height {height}"),
            Self::BadLen { place, len, height } => {
                write!(
                    f,
                    "{place} has len {len}, which height {height} cannot hold"
                )
            }
            Self::DuplicateId { place, id } => write!(f, "{place} repeats id {id}"),
            Self::IdsOutOfOrder {
                place,
                id,
                previous,
            } => {
                write!(f, "{place} has id {id}, below the id {previous} before it")
            }
        }
    }
}

impl std::error::Error for FormatError {}

/// Checks a block against the checksum in the pointer to it.
///
/// # Errors
///
/// [`FormatError::BadChecksum`] if the block's CRC-32C is not `ptr.crc`.
pub fn verify_block(ptr: Ptr, b: &Block) -> Result<(), FormatError> {
    let computed = crc32c(b);
    if computed == ptr.crc {
        Ok(())
    } else {
        Err(FormatError::BadChecksum {
            expected: ptr.crc,
            computed,
        })
    }
}

/// Encodes a superblock, with its checksum.
///
/// # Panics
///
/// In debug builds, if [`decode_superblock`] would reject the result: a
/// slot count outside 2 to [`MAX_SLOT_COUNT`], or a catalog pointer out of
/// range.
#[must_use]
pub fn encode_superblock(sb: &Superblock) -> Block {
    debug_assert_eq!(check_superblock(sb), Ok(()), "invalid superblock");
    let mut b = new_block(BlockKind::Superblock);
    put(&mut b, sb::GENERATION, &sb.generation.0.to_le_bytes());
    put(&mut b, sb::SLOT_COUNT, &sb.slot_count.to_le_bytes());
    put(&mut b, sb::NEXT_BRANCH, &sb.next_branch.to_le_bytes());
    put(&mut b, sb::NEXT_SNAPSHOT, &sb.next_snapshot.to_le_bytes());
    put_ptr(&mut b, sb::CATALOG, sb.catalog);
    let crc = crc32c(&b[..sb::CRC]);
    put(&mut b, sb::CRC, &crc.to_le_bytes());
    b
}

/// Decodes a superblock and checks its checksum.
///
/// # Errors
///
/// A wrong magic, a bad checksum, an unknown version, a nonzero reserved
/// byte, or a value out of range.
pub fn decode_superblock(b: &Block) -> Result<Superblock, FormatError> {
    let kind = BlockKind::Superblock;
    check_magic(b, kind)?;
    let expected = u32_at(b, sb::CRC);
    let computed = crc32c(&b[..sb::CRC]);
    if expected != computed {
        return Err(FormatError::BadChecksum { expected, computed });
    }
    check_version(b, kind)?;
    check_reserved(b, kind, sb::RESERVED..sb::GENERATION)?;
    check_reserved(b, kind, sb::END..sb::CRC)?;
    let sb = Superblock {
        generation: Generation(u64_at(b, sb::GENERATION)),
        catalog: ptr_at(b, sb::CATALOG, Place::Catalog)?,
        slot_count: u64_at(b, sb::SLOT_COUNT),
        next_branch: u64_at(b, sb::NEXT_BRANCH),
        next_snapshot: u64_at(b, sb::NEXT_SNAPSHOT),
    };
    check_superblock(&sb)?;
    Ok(sb)
}

/// Encodes a map node.
///
/// # Panics
///
/// In debug builds, if [`decode_map_node`] would reject the result: an
/// interior height outside 2 to 4, no children, or a child pointer out of
/// range.
#[must_use]
pub fn encode_map_node(n: &MapNode) -> Block {
    debug_assert_eq!(check_map_node(n), Ok(()), "invalid map node");
    let mut b = new_block(BlockKind::MapNode);
    b[map::HEIGHT] = n.height();
    for (i, child) in n.children().iter().enumerate() {
        put_ptr(&mut b, map::CHILDREN + PTR * i, *child);
    }
    b
}

/// Decodes a map node. Check the block with [`verify_block`] first.
///
/// # Errors
///
/// A wrong magic, an unknown version, a nonzero reserved byte, a height
/// outside 1 to 4, no children, or a child pointer out of range.
pub fn decode_map_node(b: &Block) -> Result<MapNode, FormatError> {
    let kind = BlockKind::MapNode;
    check_magic(b, kind)?;
    check_version(b, kind)?;
    check_reserved(b, kind, map::RESERVED..map::CHILDREN)?;
    check_reserved(b, kind, map::END..PAGE_SIZE)?;
    let mut children = Box::new([None; FANOUT]);
    for (i, child) in children.iter_mut().enumerate() {
        *child = ptr_at(b, map::CHILDREN + PTR * i, Place::Child(i))?;
    }
    let node = match b[map::HEIGHT] {
        1 => MapNode::Leaf { children },
        height => MapNode::Interior { height, children },
    };
    check_map_node(&node)?;
    Ok(node)
}

/// Encodes a catalog node.
///
/// # Errors
///
/// [`FormatError::TooManyEntries`] if more than [`CATALOG_NODE_ENTRIES`]
/// entries are given, and the errors [`decode_catalog_node`] would give for
/// a bad entry or pointer, so a node that encodes always decodes.
pub fn encode_catalog_node(n: &CatalogNode) -> Result<Block, FormatError> {
    check_catalog(n)?;
    Ok(write_catalog(n))
}

/// Writes a checked catalog node.
fn write_catalog(n: &CatalogNode) -> Block {
    let count = |list: &[RootEntry]| {
        u16::try_from(list.len()).expect("a checked node has at most 145 entries")
    };
    let mut b = new_block(BlockKind::CatalogNode);
    put(&mut b, cat::BRANCHES, &count(&n.branches).to_le_bytes());
    put(&mut b, cat::SNAPSHOTS, &count(&n.snapshots).to_le_bytes());
    put_ptr(&mut b, cat::NEXT, n.next);
    for (i, e) in n.branches.iter().chain(&n.snapshots).enumerate() {
        let at = cat::ENTRIES + cat::ENTRY * i;
        put(&mut b, at + cat::ID, &e.id.to_le_bytes());
        put_ptr(&mut b, at + cat::ROOT, e.root);
        put(&mut b, at + cat::LEN, &e.len.to_le_bytes());
        b[at + cat::HEIGHT] = e.height;
    }
    b
}

/// Decodes a catalog node. Check the block with [`verify_block`] first.
///
/// # Errors
///
/// A wrong magic, an unknown version, a nonzero reserved byte, too many
/// entries, a pointer out of range, an entry whose root, height and len do
/// not agree, or ids not strictly increasing.
pub fn decode_catalog_node(b: &Block) -> Result<CatalogNode, FormatError> {
    let kind = BlockKind::CatalogNode;
    check_magic(b, kind)?;
    check_version(b, kind)?;
    check_reserved(b, kind, cat::RESERVED..cat::BRANCHES)?;
    let branches = usize::from(u16_at(b, cat::BRANCHES));
    let snapshots = usize::from(u16_at(b, cat::SNAPSHOTS));
    let entries = branches + snapshots;
    if entries > CATALOG_NODE_ENTRIES {
        return Err(FormatError::TooManyEntries {
            entries,
            max: CATALOG_NODE_ENTRIES,
        });
    }
    let end = cat::ENTRIES + cat::ENTRY * entries;
    check_reserved(b, kind, end..PAGE_SIZE)?;
    let mut node = CatalogNode {
        branches: Vec::with_capacity(branches),
        snapshots: Vec::with_capacity(snapshots),
        next: ptr_at(b, cat::NEXT, Place::Next)?,
    };
    for i in 0..entries {
        let at = cat::ENTRIES + cat::ENTRY * i;
        let (list, place) = if i < branches {
            (&mut node.branches, Place::Branch(i))
        } else {
            (&mut node.snapshots, Place::Snapshot(i - branches))
        };
        check_reserved(b, kind, at + cat::ENTRY_RESERVED..at + cat::ENTRY)?;
        list.push(RootEntry {
            id: u64_at(b, at + cat::ID),
            root: ptr_at(b, at + cat::ROOT, place)?,
            height: b[at + cat::HEIGHT],
            len: u32_at(b, at + cat::LEN),
        });
    }
    check_catalog(&node)?;
    Ok(node)
}

/// The value checks of a superblock, shared by encode and decode.
fn check_superblock(sb: &Superblock) -> Result<(), FormatError> {
    if !(2..=MAX_SLOT_COUNT).contains(&sb.slot_count) {
        return Err(FormatError::BadSlotCount(sb.slot_count));
    }
    if let Some(ptr) = sb.catalog {
        check_ptr(ptr, Place::Catalog)?;
        if ptr.slot.0 >= sb.slot_count {
            return Err(FormatError::PastSlotCount {
                slot: ptr.slot.0,
                slot_count: sb.slot_count,
            });
        }
    }
    Ok(())
}

/// The value checks of a map node, shared by encode and decode.
fn check_map_node(n: &MapNode) -> Result<(), FormatError> {
    if let MapNode::Interior { height, .. } = n
        && !(2..=MAX_HEIGHT).contains(height)
    {
        return Err(FormatError::BadMapHeight(*height));
    }
    let mut any = false;
    for (i, child) in n.children().iter().enumerate() {
        if let Some(ptr) = child {
            check_ptr(*ptr, Place::Child(i))?;
            any = true;
        }
    }
    if any {
        Ok(())
    } else {
        Err(FormatError::EmptyMapNode)
    }
}

/// The value checks of a catalog node, shared by encode and decode.
fn check_catalog(n: &CatalogNode) -> Result<(), FormatError> {
    let entries = n.branches.len() + n.snapshots.len();
    if entries > CATALOG_NODE_ENTRIES {
        return Err(FormatError::TooManyEntries {
            entries,
            max: CATALOG_NODE_ENTRIES,
        });
    }
    if let Some(ptr) = n.next {
        check_ptr(ptr, Place::Next)?;
    }
    check_entries(&n.branches, Place::Branch)?;
    check_entries(&n.snapshots, Place::Snapshot)
}

/// Checks each entry, and that the ids strictly increase.
fn check_entries(list: &[RootEntry], place: fn(usize) -> Place) -> Result<(), FormatError> {
    let mut previous = None;
    for (i, e) in list.iter().enumerate() {
        let place = place(i);
        check_entry(e, place)?;
        match previous {
            Some(p) if e.id == p => return Err(FormatError::DuplicateId { place, id: e.id }),
            Some(p) if e.id < p => {
                return Err(FormatError::IdsOutOfOrder {
                    place,
                    id: e.id,
                    previous: p,
                });
            }
            _ => {}
        }
        previous = Some(e.id);
    }
    Ok(())
}

/// Checks that an entry's root, height and len agree.
fn check_entry(e: &RootEntry, place: Place) -> Result<(), FormatError> {
    if e.height > MAX_HEIGHT {
        return Err(FormatError::BadEntryHeight {
            place,
            height: e.height,
        });
    }
    let len_ok = match e.root {
        None if e.height != 0 => {
            return Err(FormatError::RootHeightMismatch {
                place,
                has_root: false,
                height: e.height,
            });
        }
        Some(_) if e.height == 0 => {
            return Err(FormatError::RootHeightMismatch {
                place,
                has_root: true,
                height: e.height,
            });
        }
        None => e.len == 0,
        Some(ptr) => {
            check_ptr(ptr, place)?;
            e.len >= 1 && fits(e.len - 1, e.height)
        }
    };
    if len_ok {
        Ok(())
    } else {
        Err(FormatError::BadLen {
            place,
            len: e.len,
            height: e.height,
        })
    }
}

/// Whether a tree of `height` levels (1 to 4) can hold `key`, as in
/// `pagemap.rs`.
fn fits(key: u32, height: u8) -> bool {
    height >= MAX_HEIGHT || u64::from(key) < 1 << (8 * u32::from(height))
}

/// Checks that a present pointer names a slot that can hold a node or page.
fn check_ptr(ptr: Ptr, place: Place) -> Result<(), FormatError> {
    if ptr.slot < FIRST_SLOT || ptr.slot.0 >= MAX_SLOT_COUNT {
        Err(FormatError::SlotOutOfRange {
            place,
            slot: ptr.slot.0,
        })
    } else {
        Ok(())
    }
}

/// A zeroed block with the magic and version of `kind`.
fn new_block(kind: BlockKind) -> Block {
    let mut b = [0; PAGE_SIZE];
    put(&mut b, MAGIC, &kind.magic());
    put(&mut b, VERSION_AT, &VERSION.to_le_bytes());
    b
}

fn check_magic(b: &Block, kind: BlockKind) -> Result<(), FormatError> {
    let found = get::<4>(b, MAGIC);
    if found == kind.magic() {
        Ok(())
    } else {
        Err(FormatError::BadMagic { kind, found })
    }
}

fn check_version(b: &Block, kind: BlockKind) -> Result<(), FormatError> {
    let found = u16_at(b, VERSION_AT);
    if found == VERSION {
        Ok(())
    } else {
        Err(FormatError::BadVersion { kind, found })
    }
}

fn check_reserved(b: &Block, kind: BlockKind, range: Range<usize>) -> Result<(), FormatError> {
    let start = range.start;
    match b[range].iter().position(|&byte| byte != 0) {
        Some(i) => Err(FormatError::NonzeroReserved {
            kind,
            offset: start + i,
        }),
        None => Ok(()),
    }
}

/// Reads a pointer. Slot 0 is no pointer, and then the checksum must be 0
/// too. The slot range is checked with the other values.
fn ptr_at(b: &Block, at: usize, place: Place) -> Result<Option<Ptr>, FormatError> {
    let slot = u64_at(b, at);
    let crc = u32_at(b, at + 8);
    match (slot, crc) {
        (0, 0) => Ok(None),
        (0, crc) => Err(FormatError::AbsentWithChecksum { place, crc }),
        (slot, crc) => Ok(Some(Ptr {
            slot: Slot(slot),
            crc,
        })),
    }
}

/// Writes a pointer into a zeroed place. `None` stays all zeros.
fn put_ptr(b: &mut Block, at: usize, ptr: Option<Ptr>) {
    if let Some(ptr) = ptr {
        put(b, at, &ptr.slot.0.to_le_bytes());
        put(b, at + 8, &ptr.crc.to_le_bytes());
    }
}

fn put(b: &mut Block, at: usize, bytes: &[u8]) {
    b[at..at + bytes.len()].copy_from_slice(bytes);
}

fn get<const N: usize>(b: &Block, at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&b[at..at + N]);
    out
}

fn u16_at(b: &Block, at: usize) -> u16 {
    u16::from_le_bytes(get(b, at))
}

fn u32_at(b: &Block, at: usize) -> u32 {
    u32::from_le_bytes(get(b, at))
}

fn u64_at(b: &Block, at: usize) -> u64 {
    u64::from_le_bytes(get(b, at))
}

#[cfg(test)]
mod tests;
