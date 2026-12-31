//! Durable storage: branches kept in one container file (DESIGN.md
//! section 6).
//!
//! The file is a row of 4096-byte slots. Slot `n` starts at byte
//! `n * 4096`. Slots 0 and 1 hold the two superblocks, and every other slot
//! holds a data page, a map node or a catalog node. [`format`](mod@format)
//! encodes and decodes the blocks, [`crc`] is the checksum they use, and
//! [`space`] counts the references to each slot and decides which slots a
//! new write may use. [`durable`] is the store itself: branches and
//! snapshots in the file, with crash-safe commits.

pub mod crc;
pub mod durable;
pub mod format;
pub mod space;

/// A 4096-byte slot in the container file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Slot(pub u64);

/// A commit number. Each successful commit adds 1. A new file is at 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Generation(pub u64);

/// A slot and the CRC-32C of its 4096 bytes. The reader checks the slot
/// against the checksum, so a torn, corrupt or stale slot is caught.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ptr {
    /// The slot pointed to.
    pub slot: Slot,
    /// The CRC-32C of the slot's 4096 bytes.
    pub crc: u32,
}

/// The first slot after the two superblocks: data and metadata start here.
pub const FIRST_SLOT: Slot = Slot(2);
