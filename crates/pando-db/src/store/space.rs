//! Which slots of the container file are in use, and which a new write may
//! take.
//!
//! [`Space`] keeps, in memory only, a reference count for every slot, a list
//! of free slots and a list of slots that wait for a commit. It does no IO.
//! The counts are not stored on disk: at open, the store walks every root of
//! the newest durable generation and calls [`Space::rebuild`] with every
//! pointer it finds (DESIGN.md section 6.4).
//!
//! # The safety rule
//!
//! > No write may touch a slot reachable from the newest durable generation.
//!
//! Recovery opens the newest superblock whose checksum is valid. A commit of
//! generation `g + 1` (DESIGN.md section 6.2) runs these steps:
//!
//! 1. Write the new data and map slots.
//! 2. Write the new catalog nodes.
//! 3. Sync.
//! 4. Write the superblock of `g + 1` into the superblock slot that holds
//!    `g - 1`, not the one that holds `g`.
//! 5. Sync. Only when this returns `Ok` is `g + 1` durable.
//!
//! So the superblock of the newest durable generation `g` is never written
//! while `g` is the newest durable one: the next commit writes the other
//! superblock slot, and the slot of `g` is written only by the commit after
//! that, once `g + 1` is durable. A crash at any moment therefore recovers
//! `g`, or `g + 1` if its superblock reached the disk. If no write touched a
//! slot reachable from `g`, the tree of `g` is intact. The tree of `g + 1`
//! is intact too when its superblock is on disk, because step 3 made its
//! slots durable first. Each slot is in one of three cases:
//!
//! - **A slot allocated while building `g + 1` and released before `g + 1`
//!   is durable is free at once.** It was free when it was allocated, so
//!   (by this rule) no durable generation reached it. It is no longer in
//!   the state that `g + 1` will write either. No superblock that recovery
//!   could pick reaches it, so a new write into it can break nothing.
//! - **A slot reachable from `g` but not from `g + 1` becomes free only after
//!   `g + 1` is durable.** Until step 5 returns `Ok`, a crash recovers `g`,
//!   which still reads the slot. After that, recovery picks `g + 1` or a
//!   newer generation, never `g`: the next commit writes `g + 2` over the
//!   superblock of `g`, and the superblock of `g + 1` stays valid until
//!   `g + 2` is durable. Step 3 alone is not enough: the superblock of
//!   `g + 1` is not durable yet. Such a slot waits in a list until
//!   [`Space::durable`] is called for `g + 1`.
//! - **At open, at generation `g`, a slot reachable only from the older
//!   superblock (`g - 1`) is free at once.** Recovery never picks `g - 1`
//!   while `g` is valid, and the next commit writes `g + 1` over the
//!   superblock of `g - 1`. So [`Space::rebuild`] makes every slot that `g`
//!   does not reach free. This needs the superblock of `g` to be truly
//!   durable. After a crash it is: what the disk holds after a crash stays.
//!   But a store reopened in the same process after a failed sync may read
//!   a superblock write that is still only in a cache and can still be lost
//!   (see the [`io`](crate::io) rules). So the store must rewrite the
//!   superblock it picked into the same slot and sync it before it writes
//!   anything else. See [`Space::abandon`].
//!
//! [`Space`] tells the cases apart with one number per slot: the generation
//! that was being built when the slot was allocated. A slot allocated while
//! building `g + 1` is in the first case when its count drops to zero. Any
//! older slot was live, without a break, when `g` was made durable, so `g`
//! reaches it: it is in the second case.
//!
//! # What the caller must do
//!
//! - Count every pointer to a slot that the next superblock could reach:
//!   from catalog nodes to map roots, from map nodes to their children, and
//!   one reference for the catalog head that the superblock points to.
//! - Call [`Space::durable`] for `g + 1` when step 5 returns `Ok`, with no
//!   [`alloc`](Space::alloc), [`add_ref`](Space::add_ref) or
//!   [`release`](Space::release) between taking the state that `g + 1`
//!   writes and that call. Then the live slots are exactly the slots that
//!   `g + 1` reaches. A commit that holds `&mut` on the store for its whole
//!   run meets this.
//! - If a commit fails, call [`Space::abandon`] and reopen the store.
//! - Check a superblock's `slot_count` against the file length before
//!   [`Space::rebuild`]: the counts take memory for every slot.
//!
//! # Which free slot comes first
//!
//! [`Space::alloc`] takes the lowest free slot, and grows the file only when
//! no slot is free. The result depends only on the calls made, so the same
//! calls give the same file on every run and OS. Filling low slots first
//! keeps live data near the start of the file, so the end of the file is
//! the part that empties and a later shrink can cut it off.
//!
//! # Costs
//!
//! With `n` slots in the file and `f` free slots:
//!
//! - [`add_ref`](Space::add_ref): O(1).
//! - [`release`](Space::release): O(1), or O(log f) when the slot becomes
//!   free at once.
//! - [`alloc`](Space::alloc): O(log f), or amortized O(1) when it grows the
//!   file.
//! - [`durable`](Space::durable): O(k log f) for the `k` slots it frees.
//! - [`rebuild`](Space::rebuild): O(n + r) for `r` references.
//! - Memory: 12 bytes per slot, plus a tree entry per free slot and 8 bytes
//!   per waiting slot.

use std::collections::BTreeSet;
use std::fmt;

use super::{FIRST_SLOT, Generation, Slot};
use crate::pagemap::PAGE_SIZE;

/// The most slots one file can hold. Slot `n` starts at byte `n * 4096`, so
/// the end of the last slot must fit in a `u64`.
#[cfg(target_pointer_width = "64")]
pub const MAX_SLOTS: u64 = u64::MAX / PAGE_SIZE as u64;

/// The most slots one file can hold. The counts are kept in a `Vec`, so on
/// this target the number of slots must fit in a `usize`.
#[cfg(not(target_pointer_width = "64"))]
pub const MAX_SLOTS: u64 = usize::MAX as u64;

/// Why a [`Space`] call failed. Each one is a bug in the caller or a corrupt
/// file, so the caller should stop and report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceError {
    /// Slots 0 and 1 are the superblocks and are never counted.
    Reserved(Slot),
    /// The slot is past the end of the file.
    OutOfRange {
        /// The slot asked for.
        slot: Slot,
        /// Slots in the file.
        slot_count: u64,
    },
    /// The slot has no references: it is free or waits for a commit.
    NotLive(Slot),
    /// The slot already has `u32::MAX` references.
    CountOverflow(Slot),
    /// The file already has [`MAX_SLOTS`] slots.
    FileFull,
    /// A slot count below 2 or above [`MAX_SLOTS`].
    BadSlotCount(u64),
    /// [`Space::durable`] was called for a generation that is not the one
    /// being built.
    WrongGeneration {
        /// The generation being built.
        expected: Generation,
        /// The generation given.
        got: Generation,
    },
    /// The generation after this one does not fit in a `u64`.
    GenerationOverflow,
    /// A commit failed and [`Space::abandon`] was called. The store must be
    /// reopened.
    Poisoned,
}

impl fmt::Display for SpaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reserved(slot) => write!(f, "slot {} is a superblock", slot.0),
            Self::OutOfRange { slot, slot_count } => write!(
                f,
                "slot {} is past the end of the file ({slot_count} slots)",
                slot.0
            ),
            Self::NotLive(slot) => write!(f, "slot {} has no references", slot.0),
            Self::CountOverflow(slot) => write!(f, "slot {} has too many references", slot.0),
            Self::FileFull => write!(f, "the file already has {MAX_SLOTS} slots"),
            Self::BadSlotCount(count) => write!(f, "bad slot count {count}"),
            Self::WrongGeneration { expected, got } => write!(
                f,
                "generation {} made durable while building {}",
                got.0, expected.0
            ),
            Self::GenerationOverflow => f.write_str("the generation number would overflow"),
            Self::Poisoned => f.write_str("a commit failed, so the store must be reopened"),
        }
    }
}

impl std::error::Error for SpaceError {}

/// How the slots of the file are used, from [`Space::stats`]. `live + free +
/// waiting + 2 == file_slots`, the 2 being the superblocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceStats {
    /// Slots with at least one reference.
    pub live: u64,
    /// Slots that [`Space::alloc`] may hand out now.
    pub free: u64,
    /// Slots with no references that the newest durable generation still
    /// reaches. They become free when the next generation is durable.
    pub waiting: u64,
    /// Slots in the file, superblocks included.
    pub file_slots: u64,
}

/// Reference counts and free slots of one container file. See the
/// [module docs](self) for the safety rule it keeps.
#[derive(Clone, Debug)]
pub struct Space {
    /// References per slot, indexed by slot number. Its length is the slot
    /// count. Slots 0 and 1 stay at 0.
    counts: Vec<u32>,
    /// Per slot, the generation that was being built when it was last
    /// allocated. Only read while the slot is live.
    born: Vec<u64>,
    /// Slots that may be handed out now.
    free: BTreeSet<u64>,
    /// Slots that the newest durable generation reaches but nothing live
    /// does. They become free when the generation being built is durable.
    waiting: Vec<u64>,
    /// The generation being built: the newest durable one plus 1.
    building: u64,
    /// Slots with a count above 0.
    live: u64,
    /// Set by [`Space::abandon`].
    poisoned: bool,
}

impl Default for Space {
    fn default() -> Self {
        Self::new()
    }
}

impl Space {
    /// A new file: slots 0 and 1 only, generation 0 durable.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counts: vec![0; 2],
            born: vec![0; 2],
            free: BTreeSet::new(),
            waiting: Vec::new(),
            building: 1,
            live: 0,
            poisoned: false,
        }
    }

    /// After open at durable generation `g`: one call per pointer found
    /// while walking every root of `g` (a slot shared by 3 roots is given 3
    /// times). Every slot below `slot_count` that is not given is free at
    /// once (the third case of the safety rule).
    ///
    /// # Errors
    ///
    /// [`SpaceError::BadSlotCount`] if `slot_count` is below 2 or above
    /// [`MAX_SLOTS`], [`SpaceError::GenerationOverflow`] if `g` is
    /// `u64::MAX`, and for a reference to a superblock, to a slot at or past
    /// `slot_count`, or past `u32::MAX` references to one slot, the error
    /// [`add_ref`](Space::add_ref) gives.
    pub fn rebuild(
        g: Generation,
        slot_count: u64,
        refs: impl IntoIterator<Item = Slot>,
    ) -> Result<Self, SpaceError> {
        Self::rebuild_from(g, slot_count, &mut refs.into_iter())
    }

    /// [`rebuild`](Space::rebuild) without the generic type, so its code is
    /// compiled once.
    fn rebuild_from(
        g: Generation,
        slot_count: u64,
        refs: &mut dyn Iterator<Item = Slot>,
    ) -> Result<Self, SpaceError> {
        let building = g.0.checked_add(1).ok_or(SpaceError::GenerationOverflow)?;
        if !(2..=MAX_SLOTS).contains(&slot_count) {
            return Err(SpaceError::BadSlotCount(slot_count));
        }
        let len = index(slot_count);
        let mut space = Self {
            counts: vec![0; len],
            born: vec![g.0; len],
            free: BTreeSet::new(),
            waiting: Vec::new(),
            building,
            live: 0,
            poisoned: false,
        };
        for slot in refs {
            space.count(slot, false)?;
        }
        for (slot, &count) in (0..slot_count).zip(&space.counts).skip(2) {
            if count == 0 {
                space.free.insert(slot);
            } else {
                space.live += 1;
            }
        }
        Ok(space)
    }

    /// A slot to write the generation being built: the lowest free slot, or
    /// a new slot at the end of the file when none is free. Its count starts
    /// at 1. Never a superblock, and never a slot that the newest durable
    /// generation reaches.
    ///
    /// # Errors
    ///
    /// [`SpaceError::FileFull`] when no slot is free and the file has
    /// [`MAX_SLOTS`] slots, and [`SpaceError::Poisoned`] after
    /// [`abandon`](Space::abandon).
    pub fn alloc(&mut self) -> Result<Slot, SpaceError> {
        self.alloc_below(MAX_SLOTS)
    }

    /// [`alloc`](Space::alloc), with the file limited to `limit` slots, so
    /// tests can reach the limit.
    fn alloc_below(&mut self, limit: u64) -> Result<Slot, SpaceError> {
        self.usable()?;
        let slot = if let Some(slot) = self.free.pop_first() {
            slot
        } else {
            let slot = self.slot_count();
            if slot >= limit {
                return Err(SpaceError::FileFull);
            }
            self.counts.push(0);
            self.born.push(0);
            slot
        };
        let i = index(slot);
        self.counts[i] = 1;
        self.born[i] = self.building;
        self.live += 1;
        Ok(Slot(slot))
    }

    /// Adds one reference to a live slot.
    ///
    /// # Errors
    ///
    /// [`SpaceError::Reserved`] for a superblock, [`SpaceError::OutOfRange`]
    /// past the end of the file, [`SpaceError::NotLive`] for a slot with no
    /// references, [`SpaceError::CountOverflow`] past `u32::MAX` references,
    /// and [`SpaceError::Poisoned`] after [`abandon`](Space::abandon).
    pub fn add_ref(&mut self, slot: Slot) -> Result<(), SpaceError> {
        self.usable()?;
        self.count(slot, true)
    }

    /// Drops one reference. At zero the slot follows the safety rule: free
    /// at once if it was allocated while building the current generation,
    /// else waiting until that generation is durable.
    ///
    /// # Errors
    ///
    /// [`SpaceError::Reserved`] for a superblock, [`SpaceError::OutOfRange`]
    /// past the end of the file, [`SpaceError::NotLive`] for a slot with no
    /// references, and [`SpaceError::Poisoned`] after
    /// [`abandon`](Space::abandon).
    pub fn release(&mut self, slot: Slot) -> Result<(), SpaceError> {
        self.usable()?;
        let i = self.check(slot)?;
        let count = self.counts[i];
        if count == 0 {
            return Err(SpaceError::NotLive(slot));
        }
        self.counts[i] = count - 1;
        if count == 1 {
            self.live -= 1;
            if self.born[i] == self.building {
                self.free.insert(slot.0);
            } else {
                self.waiting.push(slot.0);
            }
        }
        Ok(())
    }

    /// Generation `g` is now durable (its superblock was synced). The slots
    /// waiting for it become free. Call it with no change to the counts
    /// since the commit took the state that `g` writes (see the
    /// [module docs](self)).
    ///
    /// # Errors
    ///
    /// [`SpaceError::WrongGeneration`] if `g` is not the generation being
    /// built, [`SpaceError::GenerationOverflow`] if `g` is `u64::MAX`, and
    /// [`SpaceError::Poisoned`] after [`abandon`](Space::abandon). On an
    /// error nothing changes.
    pub fn durable(&mut self, g: Generation) -> Result<(), SpaceError> {
        self.usable()?;
        if g.0 != self.building {
            return Err(SpaceError::WrongGeneration {
                expected: Generation(self.building),
                got: g,
            });
        }
        self.building = g.0.checked_add(1).ok_or(SpaceError::GenerationOverflow)?;
        self.free.extend(self.waiting.drain(..));
        Ok(())
    }

    /// The commit that would have made the generation being built durable
    /// failed. Every later call that changes the space fails with
    /// [`SpaceError::Poisoned`], and the store must be reopened from disk.
    ///
    /// Nothing can be undone in memory, because after a failed commit
    /// nobody knows which generation is newest on disk:
    ///
    /// - If a step before the superblock write failed, the superblock of the
    ///   new generation was never written, but the data written since the
    ///   last good sync may be lost later even if a later sync succeeds
    ///   (the [`io`](crate::io) rules). Keeping on would build on slots that
    ///   may vanish.
    /// - If the last sync failed, the new superblock may or may not be on
    ///   disk. Going back to the old generation could free slots that the new
    ///   one reaches; going forward could free slots that the old one
    ///   reaches. Either can destroy the generation recovery picks.
    ///
    /// Reopening walks the generation that is really on disk. Before it
    /// writes anything else, the reopened store must rewrite the superblock
    /// it picked into the same slot and sync it, because a read right after
    /// a failed sync may show a superblock that a crash would still lose.
    pub fn abandon(&mut self) {
        self.poisoned = true;
    }

    /// Slots in the file, superblocks included.
    #[must_use]
    pub fn slot_count(&self) -> u64 {
        self.counts.len() as u64
    }

    /// How the slots are used.
    #[must_use]
    pub fn stats(&self) -> SpaceStats {
        SpaceStats {
            live: self.live,
            free: self.free.len() as u64,
            waiting: self.waiting.len() as u64,
            file_slots: self.slot_count(),
        }
    }

    /// The newest durable generation.
    #[must_use]
    pub fn durable_generation(&self) -> Generation {
        Generation(self.building - 1)
    }

    /// The references to `slot`: 0 for a slot that is free, waiting, a
    /// superblock or past the end of the file.
    #[must_use]
    pub fn refs(&self, slot: Slot) -> u32 {
        usize::try_from(slot.0)
            .ok()
            .and_then(|i| self.counts.get(i))
            .map_or(0, |&count| count)
    }

    /// Whether the store may write `slot` again in the generation being
    /// built: it is live and was allocated in this generation, so no durable
    /// generation reaches it. The store still has to check that only one
    /// root shares it. False after [`abandon`](Space::abandon).
    #[must_use]
    pub fn can_overwrite(&self, slot: Slot) -> bool {
        self.refs(slot) > 0 && !self.poisoned && self.born[index(slot.0)] == self.building
    }

    /// Whether [`abandon`](Space::abandon) was called.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Fails after [`abandon`](Space::abandon).
    fn usable(&self) -> Result<(), SpaceError> {
        if self.poisoned {
            Err(SpaceError::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Adds one reference to `slot`, for [`add_ref`](Space::add_ref) and
    /// [`rebuild`](Space::rebuild). Only `add_ref` needs the slot to be live
    /// already.
    fn count(&mut self, slot: Slot, need_live: bool) -> Result<(), SpaceError> {
        let i = self.check(slot)?;
        let count = self.counts[i];
        if need_live && count == 0 {
            return Err(SpaceError::NotLive(slot));
        }
        self.counts[i] = count
            .checked_add(1)
            .ok_or(SpaceError::CountOverflow(slot))?;
        Ok(())
    }

    /// The index of a slot that may be counted.
    fn check(&self, slot: Slot) -> Result<usize, SpaceError> {
        if slot < FIRST_SLOT {
            Err(SpaceError::Reserved(slot))
        } else if slot.0 >= self.slot_count() {
            Err(SpaceError::OutOfRange {
                slot,
                slot_count: self.slot_count(),
            })
        } else {
            Ok(index(slot.0))
        }
    }
}

/// A slot number below the slot count as a `usize`.
fn index(slot: u64) -> usize {
    usize::try_from(slot).expect("slot counts are at most MAX_SLOTS, which fits in a usize")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(live: u64, free: u64, waiting: u64, file_slots: u64) -> SpaceStats {
        SpaceStats {
            live,
            free,
            waiting,
            file_slots,
        }
    }

    #[test]
    fn new_file_has_only_the_superblocks() {
        let space = Space::new();
        assert_eq!(space.slot_count(), 2);
        assert_eq!(space.stats(), stats(0, 0, 0, 2));
        assert_eq!(space.durable_generation(), Generation(0));
        assert!(!space.is_poisoned());
        let default = Space::default();
        assert_eq!(default.stats(), space.stats());
        assert_eq!(default.durable_generation(), Generation(0));
    }

    #[test]
    fn alloc_grows_the_file_from_the_first_slot() {
        let mut space = Space::new();
        assert_eq!(space.alloc(), Ok(FIRST_SLOT));
        assert_eq!(space.alloc(), Ok(Slot(3)));
        assert_eq!(space.slot_count(), 4);
        assert_eq!(space.refs(Slot(2)), 1);
        assert_eq!(space.stats(), stats(2, 0, 0, 4));
    }

    #[test]
    fn rule_case_1_new_slot_released_before_commit_is_free_at_once() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        let b = space.alloc().unwrap();
        space.release(a).unwrap();
        assert_eq!(space.stats(), stats(1, 1, 0, 4));
        // The lowest free slot comes back, and the file does not grow.
        assert_eq!(space.alloc(), Ok(a));
        assert_eq!(space.slot_count(), 4);
        assert!(space.can_overwrite(b));
    }

    #[test]
    fn rule_case_2_slot_of_durable_generation_waits_for_next_commit() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        space.durable(Generation(1)).unwrap();
        assert!(!space.can_overwrite(a));
        space.release(a).unwrap();
        assert_eq!(space.stats(), stats(0, 0, 1, 3));
        // Generation 1 still reaches `a`, so a new slot is made.
        let b = space.alloc().unwrap();
        assert_eq!(b, Slot(3));
        space.release(b).unwrap();
        assert_eq!(space.alloc(), Ok(b));
        space.durable(Generation(2)).unwrap();
        // Generation 2 does not reach `a`: it is free now.
        assert_eq!(space.stats(), stats(1, 1, 0, 4));
        assert_eq!(space.alloc(), Ok(a));
        assert_eq!(space.durable_generation(), Generation(2));
    }

    #[test]
    fn rule_case_2_shared_slot_waits_for_its_last_reference() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        space.add_ref(a).unwrap();
        space.add_ref(a).unwrap();
        space.durable(Generation(1)).unwrap();
        space.release(a).unwrap();
        space.release(a).unwrap();
        assert_eq!(space.refs(a), 1);
        assert_eq!(space.stats(), stats(1, 0, 0, 3));
        space.release(a).unwrap();
        assert_eq!(space.stats(), stats(0, 0, 1, 3));
        space.durable(Generation(2)).unwrap();
        assert_eq!(space.stats(), stats(0, 1, 0, 3));
    }

    #[test]
    fn rule_case_3_slots_the_open_generation_does_not_reach_are_free() {
        // Generation 5 reaches 2 once and 4 twice; 3 and 5 were reachable
        // only from older generations.
        let refs = [Slot(4), Slot(2), Slot(4)];
        let mut space = Space::rebuild(Generation(5), 6, refs).unwrap();
        assert_eq!(space.durable_generation(), Generation(5));
        assert_eq!(space.stats(), stats(2, 2, 0, 6));
        assert_eq!(space.refs(Slot(4)), 2);
        assert!(!space.can_overwrite(Slot(4)));
        assert_eq!(space.alloc(), Ok(Slot(3)));
        assert_eq!(space.alloc(), Ok(Slot(5)));
        assert_eq!(space.alloc(), Ok(Slot(6)));
        space.release(Slot(4)).unwrap();
        space.release(Slot(4)).unwrap();
        assert_eq!(space.stats(), stats(4, 0, 1, 7));
        assert_eq!(space.alloc(), Ok(Slot(7)));
        space.durable(Generation(6)).unwrap();
        assert_eq!(space.alloc(), Ok(Slot(4)));
    }

    #[test]
    fn rebuild_with_no_refs_frees_every_slot() {
        let space = Space::rebuild(Generation(0), 2, []).unwrap();
        assert_eq!(space.stats(), stats(0, 0, 0, 2));
        let space = Space::rebuild(Generation(3), 10, []).unwrap();
        assert_eq!(space.stats(), stats(0, 8, 0, 10));
    }

    #[test]
    fn rebuild_rejects_bad_input() {
        let g = Generation(1);
        assert_eq!(
            Space::rebuild(g, 4, [Slot(0)]).unwrap_err(),
            SpaceError::Reserved(Slot(0))
        );
        assert_eq!(
            Space::rebuild(g, 4, [Slot(2), Slot(1)]).unwrap_err(),
            SpaceError::Reserved(Slot(1))
        );
        assert_eq!(
            Space::rebuild(g, 4, [Slot(4)]).unwrap_err(),
            SpaceError::OutOfRange {
                slot: Slot(4),
                slot_count: 4
            }
        );
        assert_eq!(
            Space::rebuild(g, 1, []).unwrap_err(),
            SpaceError::BadSlotCount(1)
        );
        assert_eq!(
            Space::rebuild(g, MAX_SLOTS + 1, []).unwrap_err(),
            SpaceError::BadSlotCount(MAX_SLOTS + 1)
        );
        assert_eq!(
            Space::rebuild(Generation(u64::MAX), 4, []).unwrap_err(),
            SpaceError::GenerationOverflow
        );
    }

    #[test]
    fn release_and_add_ref_need_a_live_slot() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        let b = space.alloc().unwrap();
        space.release(a).unwrap();
        // `a` is free.
        assert_eq!(space.release(a), Err(SpaceError::NotLive(a)));
        assert_eq!(space.add_ref(a), Err(SpaceError::NotLive(a)));
        space.durable(Generation(1)).unwrap();
        space.release(b).unwrap();
        // `b` is waiting.
        assert_eq!(space.release(b), Err(SpaceError::NotLive(b)));
        assert_eq!(space.add_ref(b), Err(SpaceError::NotLive(b)));
        assert_eq!(space.stats(), stats(0, 1, 1, 4));
    }

    #[test]
    fn superblocks_and_slots_past_the_end_are_rejected() {
        let mut space = Space::new();
        space.alloc().unwrap();
        for slot in [Slot(0), Slot(1)] {
            assert_eq!(space.add_ref(slot), Err(SpaceError::Reserved(slot)));
            assert_eq!(space.release(slot), Err(SpaceError::Reserved(slot)));
        }
        let past = SpaceError::OutOfRange {
            slot: Slot(3),
            slot_count: 3,
        };
        assert_eq!(space.add_ref(Slot(3)), Err(past));
        assert_eq!(space.release(Slot(3)), Err(past));
        assert_eq!(space.refs(Slot(3)), 0);
        assert_eq!(space.refs(Slot(u64::MAX)), 0);
        assert!(!space.can_overwrite(Slot(0)));
        assert!(!space.can_overwrite(Slot(3)));
    }

    #[test]
    fn count_overflow_is_an_error() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        space.counts[2] = u32::MAX - 1;
        space.add_ref(a).unwrap();
        assert_eq!(space.add_ref(a), Err(SpaceError::CountOverflow(a)));
        assert_eq!(space.refs(a), u32::MAX);
    }

    #[test]
    fn alloc_fails_when_the_file_is_full() {
        let mut space = Space::new();
        assert_eq!(space.alloc_below(3), Ok(Slot(2)));
        assert_eq!(space.alloc_below(3), Err(SpaceError::FileFull));
        space.release(Slot(2)).unwrap();
        // A free slot is still handed out at the limit.
        assert_eq!(space.alloc_below(3), Ok(Slot(2)));
    }

    #[test]
    fn durable_needs_the_generation_being_built() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        space.durable(Generation(1)).unwrap();
        space.release(a).unwrap();
        for got in [Generation(0), Generation(1), Generation(3)] {
            assert_eq!(
                space.durable(got),
                Err(SpaceError::WrongGeneration {
                    expected: Generation(2),
                    got
                })
            );
        }
        // Nothing changed: `a` still waits.
        assert_eq!(space.stats(), stats(0, 0, 1, 3));
        assert_eq!(space.durable_generation(), Generation(1));
    }

    #[test]
    fn durable_fails_before_the_generation_overflows() {
        let mut space = Space::new();
        space.building = u64::MAX;
        assert_eq!(
            space.durable(Generation(u64::MAX)),
            Err(SpaceError::GenerationOverflow)
        );
        assert_eq!(space.durable_generation(), Generation(u64::MAX - 1));
    }

    #[test]
    fn abandon_poisons_every_change() {
        let mut space = Space::new();
        let a = space.alloc().unwrap();
        assert!(space.can_overwrite(a));
        space.abandon();
        space.abandon();
        assert!(space.is_poisoned());
        assert_eq!(space.alloc(), Err(SpaceError::Poisoned));
        assert_eq!(space.add_ref(a), Err(SpaceError::Poisoned));
        assert_eq!(space.release(a), Err(SpaceError::Poisoned));
        assert_eq!(space.durable(Generation(1)), Err(SpaceError::Poisoned));
        assert!(!space.can_overwrite(a));
        // Reading still works, and shows the state when it was poisoned.
        assert_eq!(space.refs(a), 1);
        assert_eq!(space.stats(), stats(1, 0, 0, 3));
    }

    #[test]
    fn errors_have_messages() {
        let cases = [
            (SpaceError::Reserved(Slot(1)), "slot 1 is a superblock"),
            (
                SpaceError::OutOfRange {
                    slot: Slot(9),
                    slot_count: 4,
                },
                "slot 9 is past the end of the file (4 slots)",
            ),
            (SpaceError::NotLive(Slot(3)), "slot 3 has no references"),
            (
                SpaceError::CountOverflow(Slot(3)),
                "slot 3 has too many references",
            ),
            (SpaceError::BadSlotCount(1), "bad slot count 1"),
            (
                SpaceError::WrongGeneration {
                    expected: Generation(2),
                    got: Generation(5),
                },
                "generation 5 made durable while building 2",
            ),
            (
                SpaceError::GenerationOverflow,
                "the generation number would overflow",
            ),
            (
                SpaceError::Poisoned,
                "a commit failed, so the store must be reopened",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
            assert!(std::error::Error::source(&error).is_none());
        }
        assert_eq!(
            SpaceError::FileFull.to_string(),
            format!("the file already has {MAX_SLOTS} slots")
        );
    }

    #[test]
    fn max_slots_keeps_offsets_in_range() {
        let page = PAGE_SIZE as u64;
        assert!(MAX_SLOTS.checked_mul(page).is_some());
        assert!(usize::try_from(MAX_SLOTS).is_ok());
        // On 64-bit targets the offset is the limit: one more slot would
        // end past `u64::MAX`.
        #[cfg(target_pointer_width = "64")]
        assert!((MAX_SLOTS + 1).checked_mul(page).is_none());
    }
}
