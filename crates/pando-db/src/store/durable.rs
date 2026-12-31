//! The durable page store: branches and snapshots kept in one container
//! file, so they survive crashes (DESIGN.md section 6).
//!
//! [`DurableStore`] has the methods of [`PageStore`](crate::pagemap::PageStore),
//! with IO errors and copied reads, plus [`DurableStore::commit`].
//!
//! # On disk
//!
//! Each branch and each snapshot is the root of a copy-on-write radix tree
//! of the same shape as [`RadixMap`](crate::pagemap::RadixMap): map nodes of
//! 256 children, 1 to 4 levels, data pages under the leaves. The catalog, a
//! chain of catalog nodes, lists every root. The superblock points to the
//! head of the catalog. Every pointer carries the CRC-32C of the slot it
//! points to, so every block read is checked against its parent
//! ([`format`](mod@super::format)).
//!
//! # In memory
//!
//! Each branch and snapshot keeps a working tree whose links are either
//! clean, a [`Ptr`] to a slot of the newest durable generation, or dirty, a
//! node or page in memory that changed since the last commit. Fork,
//! snapshot and reset copy a root, so they are O(1) and share subtrees, as
//! in the radix map. A write first turns the clean nodes on its path into
//! dirty copies (reading them from disk), then changes them. A dirty node
//! or page that one root owns is changed in place.
//!
//! Between commits the store writes nothing, and [`Space`] keeps counting
//! the pointers of the durable generation only. A commit counts the new
//! generation's pointers, then releases the old one's.
//!
//! Reads of clean nodes and pages go through one page cache shared by all
//! branches and keyed by slot (DESIGN.md section 7). Each entry also keeps
//! the checksum it was read with, and a commit drops the entry of every
//! slot it writes, so the cache never serves a stale slot.
//!
//! # Commit
//!
//! [`DurableStore::commit`] makes generation `g + 1` from every branch and
//! snapshot at once (DESIGN.md sections 6.2 and 6.3):
//!
//! 1. Walk every root. A dirty node or page gets a new slot from
//!    [`Space::alloc`], children first, so the parent can hold their
//!    checksums. A dirty subtree that several roots share is written once
//!    and counted once per pointer. A clean link gets one more reference.
//! 2. Encode the catalog chain into new slots, from its last node to its
//!    head.
//! 3. Release every pointer of generation `g`: its catalog nodes and its
//!    roots. A map node whose count reaches 0 is read and its children are
//!    released too. These slots wait until `g + 1` is durable.
//! 4. Write the new slots, then sync.
//! 5. Write the superblock of `g + 1` into slot `(g + 1) % 2`, the one that
//!    holds `g - 1`, then sync.
//! 6. Call [`Space::durable`], and turn every root into a clean link.
//!
//! All counting happens in steps 1 to 3, before any write, and nothing
//! changes the counts between step 3 and step 6, as [`Space`] requires. A
//! commit never writes a slot in place: every new block goes to a slot that
//! [`Space::alloc`] hands out, which no durable generation reaches.
//!
//! If any step fails, the store calls [`Space::abandon`], becomes
//! poisoned, and every later call returns [`StoreError::Poisoned`]. The
//! caller must reopen it: after a failed write or sync it is unknown which
//! generation recovery will pick.
//!
//! # Why a crash at any point is safe
//!
//! - Until step 5 writes the new superblock, the superblock of `g` is the
//!   newest valid one, and no write touched a slot `g` reaches (step 1 only
//!   takes slots [`Space::alloc`] hands out, and step 3 makes the released
//!   ones wait). So recovery finds `g` intact.
//! - Step 5 writes the slot of `g - 1`, never the slot of `g`. A torn write
//!   fails the superblock's own checksum, and recovery picks `g`.
//! - Once the new superblock is on disk, its whole tree is on disk too,
//!   because step 4 synced it first. So recovery finds `g + 1` intact.
//! - The slots of `g` that `g + 1` no longer reaches become free only after
//!   step 5's sync returned `Ok`, so `g` stays intact as long as recovery
//!   could pick it.
//!
//! # Open
//!
//! [`DurableStore::open`]:
//!
//! 1. Reads both superblocks and picks the valid one with the higher
//!    generation. A slot that is too short, has the wrong magic or fails
//!    its checksum is not valid (a torn or never written superblock). A
//!    superblock that passes its checksum but fails another check, or sits
//!    in the wrong slot for its generation, means the file is corrupt.
//! 2. Checks that the file holds `slot_count` slots. A longer file is fine:
//!    the extra slots are free and a commit writes over them.
//! 3. Writes the picked superblock back into its slot and syncs, before
//!    anything else. After a failed sync in the same process, a read may
//!    show a superblock that a crash would still lose. The rewrite makes it
//!    durable, so the slots only the older generation reaches really are
//!    free (see [`space`](super::space)).
//! 4. Walks the catalog chain and every tree, checking what one block
//!    cannot: every pointer is below `slot_count`, every node passes its
//!    parent's checksum, a child is one level below its parent, a slot is
//!    used as one kind of block only and always with the same checksum, ids
//!    are unique and below the superblock's counters, the chain has no
//!    loop, and each root's `len` is its highest page. Data pages are not
//!    read here: each read checks its page.
//! 5. Rebuilds [`Space`] from one reference per pointer found.
//!
//! Any failed check gives [`StoreError::Corrupt`] with what and where.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::crc::crc32c;
use super::format::{
    self, Block, CATALOG_NODE_ENTRIES, CatalogNode, FANOUT, FormatError, MapNode, RootEntry,
    Superblock,
};
use super::space::{Space, SpaceError};
use super::{Generation, Ptr, Slot};
use crate::io::{File, Storage};
use crate::pagemap::{self, BranchId, PAGE_SIZE, Page, PageNo, SnapshotId};

/// Bytes per slot.
const SLOT_BYTES: u64 = PAGE_SIZE as u64;

/// The page cache size of a new or opened store, in slots: 16 MiB of pages.
pub const DEFAULT_CACHE_SLOTS: usize = 4096;

/// The most slots a commit writes with one call.
const MAX_RUN: usize = 64;

/// Why a [`DurableStore`] call failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum StoreError {
    /// An unknown branch or snapshot, or page 0.
    Page(pagemap::Error),
    /// The storage failed.
    Io(io::Error),
    /// A check failed while reading the file. The message says what and
    /// where.
    Corrupt(String),
    /// An earlier commit failed. Reopen the store.
    Poisoned,
    /// The store has used up its branch ids, snapshot ids or generation
    /// numbers. The text says which.
    Exhausted(&'static str),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page(e) => e.fmt(f),
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Corrupt(what) => write!(f, "corrupt store file: {what}"),
            Self::Poisoned => f.write_str("a commit failed, so the store must be reopened"),
            Self::Exhausted(what) => write!(f, "the store has no {what} left"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Page(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Corrupt(_) | Self::Poisoned | Self::Exhausted(_) => None,
        }
    }
}

impl From<pagemap::Error> for StoreError {
    fn from(e: pagemap::Error) -> Self {
        Self::Page(e)
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SpaceError> for StoreError {
    /// A full file is an IO error. Any other [`SpaceError`] means the counts
    /// do not match the file, which only a corrupt file or a bug can cause.
    fn from(e: SpaceError) -> Self {
        match e {
            SpaceError::FileFull => Self::Io(io::Error::new(io::ErrorKind::StorageFull, e)),
            e => Self::Corrupt(format!("slot accounting failed: {e}")),
        }
    }
}

type Result<T> = std::result::Result<T, StoreError>;

/// Makes a [`StoreError::Corrupt`] from an error, prefixed with `what`.
fn corrupting<E: fmt::Display>(what: impl fmt::Display) -> impl FnOnce(E) -> StoreError {
    move |e| StoreError::Corrupt(format!("{what}: {e}"))
}

/// A link in a working tree: clean (on disk) or dirty (in memory).
#[derive(Clone)]
enum Link<T> {
    /// A slot of the newest durable generation.
    Disk(Ptr),
    /// Changed since the last commit.
    Mem(Arc<T>),
}

impl<T> Link<T> {
    /// Whether two links are the same node or page, without reading either.
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Disk(a), Self::Disk(b)) => a == b,
            (Self::Mem(a), Self::Mem(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// A dirty map node. A node at level 1 holds pages, a node at level 2 or
/// more holds nodes of the level below. A node in a tree is never empty.
#[derive(Clone)]
enum Node {
    Inner([Option<Link<Node>>; FANOUT]),
    Leaf([Option<Link<Page>>; FANOUT]),
}

impl Node {
    fn empty(level: u8) -> Self {
        if level == 1 {
            Self::Leaf(std::array::from_fn(|_| None))
        } else {
            Self::Inner(std::array::from_fn(|_| None))
        }
    }

    /// A dirty copy of a clean node: every child stays clean.
    fn from_map(map: &MapNode) -> Self {
        match map {
            MapNode::Interior { children, .. } => {
                Self::Inner(std::array::from_fn(|i| children[i].map(Link::Disk)))
            }
            MapNode::Leaf { children } => {
                Self::Leaf(std::array::from_fn(|i| children[i].map(Link::Disk)))
            }
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Inner(kids) => kids.iter().all(Option::is_none),
            Self::Leaf(kids) => kids.iter().all(Option::is_none),
        }
    }

    /// Child `i` of an inner node. None for a leaf.
    fn node_child(&self, i: usize) -> Option<Link<Node>> {
        match self {
            Self::Inner(kids) => kids[i].clone(),
            Self::Leaf(_) => None,
        }
    }

    /// Page `i` of a leaf. None for an inner node.
    fn page_child(&self, i: usize) -> Option<Link<Page>> {
        match self {
            Self::Leaf(kids) => kids[i].clone(),
            Self::Inner(_) => None,
        }
    }

    fn last_child(&self) -> usize {
        match self {
            Self::Inner(kids) => last_some(kids),
            Self::Leaf(kids) => last_some(kids),
        }
    }
}

/// The index of the last child. A node in a tree is never empty: the
/// format rejects empty nodes, and the store removes a dirty node that
/// becomes empty.
fn last_some<T>(kids: &[Option<T>]) -> usize {
    kids.iter()
        .rposition(Option::is_some)
        .expect("a node in the tree is never empty")
}

/// A node ready to read: dirty, or clean and decoded.
enum Loaded {
    Mem(Arc<Node>),
    Disk(Arc<MapNode>),
}

impl Loaded {
    fn is_leaf(&self) -> bool {
        match self {
            Self::Mem(node) => matches!(**node, Node::Leaf(_)),
            Self::Disk(map) => matches!(**map, MapNode::Leaf { .. }),
        }
    }

    /// Child `i` of an inner node.
    fn node_child(&self, i: usize) -> Option<Link<Node>> {
        match self {
            Self::Mem(node) => node.node_child(i),
            Self::Disk(map) => map.children()[i].map(Link::Disk),
        }
    }

    /// Page `i` of a leaf.
    fn page_child(&self, i: usize) -> Option<Link<Page>> {
        match self {
            Self::Mem(node) => node.page_child(i),
            Self::Disk(map) => map.children()[i].map(Link::Disk),
        }
    }

    fn last_child(&self) -> usize {
        match self {
            Self::Mem(node) => node.last_child(),
            Self::Disk(map) => last_some(&map.children()[..]),
        }
    }
}

/// What a branch or snapshot points at: a tree of `height` levels holding
/// pages up to `len`. An empty tree has no node, height 0 and len 0.
#[derive(Clone, Default)]
struct Root {
    height: u8,
    len: PageNo,
    node: Option<Link<Node>>,
}

/// The tree key of a page: its number minus 1.
fn key_of(page: PageNo) -> Result<u32> {
    page.checked_sub(1)
        .ok_or(StoreError::Page(pagemap::Error::PageZero))
}

/// The child index of `key` in a node at `level` (1 is the lowest).
fn index(key: u32, level: u8) -> usize {
    usize::from(key.to_le_bytes()[usize::from(level) - 1])
}

/// The lowest key of child `i` of a node at `level`, inside a subtree whose
/// lowest key is `base`.
fn child_base(base: u32, i: usize, level: u8) -> u32 {
    let i = u32::try_from(i).expect("a child index is below 256");
    base | (i << (8 * (u32::from(level) - 1)))
}

/// The number of levels a tree needs to hold `key`.
fn height_for(key: u32) -> u8 {
    let bits = u32::BITS - key.leading_zeros();
    u8::try_from(bits.div_ceil(8).max(1)).expect("at most 4 levels")
}

/// Whether a tree of `height` levels can hold `key`.
fn fits(key: u32, height: u8) -> bool {
    height >= 4 || (height > 0 && u64::from(key) < 1u64 << (8 * u32::from(height)))
}

/// A cached slot, checked against its pointer when it was read or written.
#[derive(Clone)]
enum Cached {
    Node(Arc<MapNode>),
    Page(Arc<Page>),
}

struct CacheEntry {
    slot: u64,
    crc: u32,
    value: Cached,
    /// Set on a hit, cleared when the clock hand passes.
    used: bool,
}

/// The page cache: at most `capacity` slots, evicted with the CLOCK
/// algorithm (second chance). CLOCK keeps often read slots, such as the
/// top map nodes, at the cost of one bit per entry, and needs no list
/// updates on a hit, so a hit takes the lock only briefly.
struct Cache {
    capacity: usize,
    index: HashMap<u64, usize>,
    entries: Vec<CacheEntry>,
    hand: usize,
    hits: u64,
    misses: u64,
}

/// Page cache counters, from [`DurableStore::cache_stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStats {
    /// Slots in the cache now.
    pub entries: usize,
    /// The most slots it keeps.
    pub capacity: usize,
    /// Reads served from the cache.
    pub hits: u64,
    /// Reads that went to the file.
    pub misses: u64,
}

impl Cache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            index: HashMap::new(),
            entries: Vec::new(),
            hand: 0,
            hits: 0,
            misses: 0,
        }
    }

    /// The cached slot, if it was cached with the same checksum.
    fn get(&mut self, ptr: Ptr) -> Option<Cached> {
        if let Some(&i) = self.index.get(&ptr.slot.0) {
            let entry = &mut self.entries[i];
            if entry.crc == ptr.crc {
                entry.used = true;
                self.hits += 1;
                return Some(entry.value.clone());
            }
        }
        self.misses += 1;
        None
    }

    fn insert(&mut self, ptr: Ptr, value: Cached) {
        let entry = CacheEntry {
            slot: ptr.slot.0,
            crc: ptr.crc,
            value,
            used: false,
        };
        if let Some(&i) = self.index.get(&entry.slot) {
            self.entries[i] = entry;
        } else if self.entries.len() < self.capacity {
            self.index.insert(entry.slot, self.entries.len());
            self.entries.push(entry);
        } else if !self.entries.is_empty() {
            loop {
                let i = self.hand;
                self.hand = (i + 1) % self.entries.len();
                let old = &mut self.entries[i];
                if old.used {
                    old.used = false;
                } else {
                    self.index.remove(&old.slot);
                    self.index.insert(entry.slot, i);
                    *old = entry;
                    break;
                }
            }
        }
    }

    fn remove(&mut self, slot: u64) {
        if let Some(i) = self.index.remove(&slot) {
            self.entries.swap_remove(i);
            if let Some(moved) = self.entries.get(i) {
                self.index.insert(moved.slot, i);
            }
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
        }
    }

    fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.entries.truncate(capacity);
        self.index.retain(|_, i| *i < capacity);
        self.hand = 0;
    }

    fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.entries.len(),
            capacity: self.capacity,
            hits: self.hits,
            misses: self.misses,
        }
    }
}

/// The container file, its page cache and the slot count that bounds
/// every pointer.
struct Disk<F> {
    file: F,
    cache: Mutex<Cache>,
    slot_count: u64,
}

impl<F: File> Disk<F> {
    fn new(file: F, slot_count: u64) -> Self {
        Self {
            file,
            cache: Mutex::new(Cache::new(DEFAULT_CACHE_SLOTS)),
            slot_count,
        }
    }

    /// The cache. A panic while it was locked cannot leave it wrong in a
    /// way that matters: every entry is checked against its pointer.
    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_slot(&self, slot: u64, what: &str) -> Result<Box<Block>> {
        let mut block = Box::new([0; PAGE_SIZE]);
        match self.file.read_exact_at(&mut block[..], slot * SLOT_BYTES) {
            Ok(()) => Ok(block),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(StoreError::Corrupt(
                format!("{what} at slot {slot} is past the end of the file"),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Reads the slot `ptr` names and checks it against the checksum in
    /// `ptr`.
    fn verified(&self, ptr: Ptr, what: &str) -> Result<Box<Block>> {
        let slot = ptr.slot.0;
        if slot >= self.slot_count {
            return Err(StoreError::Corrupt(format!(
                "a pointer to {what} slot {slot} is past the slot count {}",
                self.slot_count
            )));
        }
        let block = self.read_slot(slot, what)?;
        format::verify_block(ptr, &block).map_err(corrupting(format!("{what} at slot {slot}")))?;
        Ok(block)
    }

    /// The map node `ptr` names, which must be at `height`.
    fn node(&self, ptr: Ptr, height: u8) -> Result<Arc<MapNode>> {
        let cached = self.cache().get(ptr);
        let node = if let Some(Cached::Node(node)) = cached {
            node
        } else {
            let block = self.verified(ptr, "map node")?;
            let what = format!("map node at slot {}", ptr.slot.0);
            let node = Arc::new(format::decode_map_node(&block).map_err(corrupting(what))?);
            self.cache().insert(ptr, Cached::Node(Arc::clone(&node)));
            node
        };
        if node.height() != height {
            return Err(StoreError::Corrupt(format!(
                "map node at slot {} has height {}, expected {height}",
                ptr.slot.0,
                node.height()
            )));
        }
        Ok(node)
    }

    /// The data page `ptr` names.
    fn page(&self, ptr: Ptr) -> Result<Arc<Page>> {
        let cached = self.cache().get(ptr);
        if let Some(Cached::Page(page)) = cached {
            return Ok(page);
        }
        let page: Arc<Page> = Arc::from(self.verified(ptr, "data page")?);
        self.cache().insert(ptr, Cached::Page(Arc::clone(&page)));
        Ok(page)
    }

    fn load(&self, link: &Link<Node>, level: u8) -> Result<Loaded> {
        Ok(match link {
            Link::Mem(node) => Loaded::Mem(Arc::clone(node)),
            Link::Disk(ptr) => Loaded::Disk(self.node(*ptr, level)?),
        })
    }

    fn page_of(&self, link: &Link<Page>) -> Result<Arc<Page>> {
        match link {
            Link::Mem(page) => Ok(Arc::clone(page)),
            Link::Disk(ptr) => self.page(*ptr),
        }
    }

    /// The page with tree key `key`, or `None` if it was never written.
    fn find(&self, root: &Root, key: u32) -> Result<Option<Arc<Page>>> {
        if !fits(key, root.height) {
            return Ok(None);
        }
        let mut level = root.height;
        let mut next = root.node.clone();
        while let Some(link) = next {
            let node = self.load(&link, level)?;
            if node.is_leaf() {
                return node
                    .page_child(index(key, 1))
                    .map(|page| self.page_of(&page))
                    .transpose();
            }
            next = node.node_child(index(key, level));
            level -= 1;
        }
        Ok(None)
    }

    /// The highest page in the tree, 0 if it is empty: the last child at
    /// every level.
    fn last_page(&self, root: &Root) -> Result<PageNo> {
        let Some(mut link) = root.node.clone() else {
            return Ok(0);
        };
        let (mut key, mut level) = (0, root.height);
        loop {
            let node = self.load(&link, level)?;
            let i = node.last_child();
            key = child_base(key, i, level);
            if node.is_leaf() {
                return Ok(key + 1);
            }
            link = node.node_child(i).expect("the last child exists");
            level -= 1;
        }
    }
}

/// Takes the node out of `slot` to change it: a dirty node as it is, a
/// clean one as a dirty copy. On an error `slot` is left as it was.
fn take_node<F: File>(
    disk: &Disk<F>,
    slot: &mut Option<Link<Node>>,
    level: u8,
) -> Result<Option<Arc<Node>>> {
    match slot.take() {
        None => Ok(None),
        Some(Link::Mem(node)) => Ok(Some(node)),
        Some(Link::Disk(ptr)) => match disk.node(ptr, level) {
            Ok(map) => Ok(Some(Arc::new(Node::from_map(&map)))),
            Err(e) => {
                *slot = Some(Link::Disk(ptr));
                Err(e)
            }
        },
    }
}

/// Stores `data` under `key` in the subtree in `slot`. Nodes on the path
/// that another root shares are copied first. If reading a clean node
/// fails, the nodes above it are dirty copies with the same content, so
/// the tree still holds what it held.
fn put_at<F: File>(
    disk: &Disk<F>,
    slot: &mut Option<Link<Node>>,
    level: u8,
    key: u32,
    data: &Page,
) -> Result<()> {
    // A node made here is new and empty, so nothing below it is read and
    // the call below cannot fail and leave it empty.
    let mut node = take_node(disk, slot, level)?.unwrap_or_else(|| Arc::new(Node::empty(level)));
    let result = match Arc::make_mut(&mut node) {
        Node::Inner(kids) => put_at(disk, &mut kids[index(key, level)], level - 1, key, data),
        Node::Leaf(pages) => {
            let entry = &mut pages[index(key, 1)];
            if let Some(Link::Mem(page)) = entry
                && let Some(page) = Arc::get_mut(page)
            {
                page.copy_from_slice(data);
            } else {
                *entry = Some(Link::Mem(Arc::new(*data)));
            }
            Ok(())
        }
    };
    *slot = Some(Link::Mem(node));
    result
}

/// Removes every key at or above `limit` from the subtree in `slot`, and
/// the nodes that become empty.
fn trim<F: File>(
    disk: &Disk<F>,
    slot: &mut Option<Link<Node>>,
    level: u8,
    limit: u32,
) -> Result<()> {
    let Some(mut node) = take_node(disk, slot, level)? else {
        return Ok(());
    };
    let i = index(limit, level);
    let inner = Arc::make_mut(&mut node);
    let result = match inner {
        Node::Inner(kids) => {
            kids[i + 1..].fill(None);
            trim(disk, &mut kids[i], level - 1, limit)
        }
        Node::Leaf(pages) => {
            pages[i..].fill(None);
            Ok(())
        }
    };
    if !inner.is_empty() {
        *slot = Some(Link::Mem(node));
    }
    result
}

/// Drops one reference to the slot `root` names, which holds a map node at
/// `height` (0 for a data page). A map node whose count reaches 0 is read,
/// and its children are released too.
fn release_tree<F: File>(disk: &Disk<F>, space: &mut Space, root: Ptr, height: u8) -> Result<()> {
    let mut stack = vec![(root, height)];
    while let Some((ptr, level)) = stack.pop() {
        space.release(ptr.slot)?;
        if level > 0 && space.refs(ptr.slot) == 0 {
            let node = disk.node(ptr, level)?;
            stack.extend(node.children().iter().flatten().map(|&c| (c, level - 1)));
        }
    }
    Ok(())
}

/// The blocks one commit writes, and the dirty nodes and pages already
/// given a slot, by address, so a shared one is written once.
#[derive(Default)]
struct Batch {
    nodes: HashMap<usize, Ptr>,
    pages: HashMap<usize, Ptr>,
    writes: Vec<(u64, Arc<Block>)>,
    new_nodes: Vec<(Ptr, Arc<MapNode>)>,
}

impl Batch {
    /// The catalog entry of a root, writing its dirty part.
    fn entry(&mut self, space: &mut Space, id: u64, root: &Root) -> Result<RootEntry> {
        let ptr = match &root.node {
            Some(link) => Some(self.node(space, link, root.height)?),
            None => None,
        };
        Ok(RootEntry {
            id,
            root: ptr,
            height: root.height,
            len: root.len,
        })
    }

    /// A pointer to the node behind `link`, counted once more. A dirty node
    /// is written the first time it is met.
    fn node(&mut self, space: &mut Space, link: &Link<Node>, level: u8) -> Result<Ptr> {
        let node = match link {
            Link::Disk(ptr) => {
                space.add_ref(ptr.slot)?;
                return Ok(*ptr);
            }
            Link::Mem(node) => node,
        };
        let key = Arc::as_ptr(node).addr();
        if let Some(&ptr) = self.nodes.get(&key) {
            space.add_ref(ptr.slot)?;
            return Ok(ptr);
        }
        let mut children = Box::new([None; FANOUT]);
        let map = match &**node {
            Node::Inner(kids) => {
                for (child, kid) in children.iter_mut().zip(kids) {
                    if let Some(kid) = kid {
                        *child = Some(self.node(space, kid, level - 1)?);
                    }
                }
                MapNode::Interior {
                    height: level,
                    children,
                }
            }
            Node::Leaf(kids) => {
                for (child, kid) in children.iter_mut().zip(kids) {
                    if let Some(kid) = kid {
                        *child = Some(self.page(space, kid)?);
                    }
                }
                MapNode::Leaf { children }
            }
        };
        let ptr = self.add(space, Arc::new(format::encode_map_node(&map)))?;
        self.nodes.insert(key, ptr);
        self.new_nodes.push((ptr, Arc::new(map)));
        Ok(ptr)
    }

    /// A pointer to the page behind `link`, counted once more.
    fn page(&mut self, space: &mut Space, link: &Link<Page>) -> Result<Ptr> {
        let page = match link {
            Link::Disk(ptr) => {
                space.add_ref(ptr.slot)?;
                return Ok(*ptr);
            }
            Link::Mem(page) => page,
        };
        let key = Arc::as_ptr(page).addr();
        if let Some(&ptr) = self.pages.get(&key) {
            space.add_ref(ptr.slot)?;
            return Ok(ptr);
        }
        let ptr = self.add(space, Arc::clone(page))?;
        self.pages.insert(key, ptr);
        Ok(ptr)
    }

    /// Gives `block` a new slot, counted once.
    fn add(&mut self, space: &mut Space, block: Arc<Block>) -> Result<Ptr> {
        let slot = space.alloc()?;
        let ptr = Ptr {
            slot,
            crc: crc32c(&block[..]),
        };
        self.writes.push((slot.0, block));
        Ok(ptr)
    }

    /// Writes the catalog nodes for `entries` (the branches first), from the
    /// last node to the head. Returns the head and the slots in chain order.
    fn catalog(
        &mut self,
        space: &mut Space,
        entries: &[RootEntry],
        branch_count: usize,
    ) -> Result<(Option<Ptr>, Vec<Slot>)> {
        let mut next = None;
        let mut slots = Vec::new();
        let starts: Vec<usize> = (0..entries.len()).step_by(CATALOG_NODE_ENTRIES).collect();
        for &start in starts.iter().rev() {
            let end = (start + CATALOG_NODE_ENTRIES).min(entries.len());
            let split = branch_count.clamp(start, end);
            let node = CatalogNode {
                branches: entries[start..split].to_vec(),
                snapshots: entries[split..end].to_vec(),
                next,
            };
            let block = format::encode_catalog_node(&node).map_err(corrupting("catalog"))?;
            let ptr = self.add(space, Arc::new(block))?;
            slots.push(ptr.slot);
            next = Some(ptr);
        }
        slots.reverse();
        Ok((next, slots))
    }

    /// Writes every block, runs of neighbouring slots with one call. First
    /// drops the cache entry of every slot written, and caches the new map
    /// nodes.
    fn write<F: File>(&mut self, disk: &Disk<F>) -> Result<()> {
        self.writes.sort_unstable_by_key(|w| w.0);
        {
            let mut cache = disk.cache();
            for (slot, _) in &self.writes {
                cache.remove(*slot);
            }
            for (ptr, node) in &self.new_nodes {
                cache.insert(*ptr, Cached::Node(Arc::clone(node)));
            }
        }
        for run in self.writes.chunk_by(|a, b| b.0 == a.0 + 1) {
            for part in run.chunks(MAX_RUN) {
                let mut buf = Vec::with_capacity(part.len() * PAGE_SIZE);
                for (_, block) in part {
                    buf.extend_from_slice(&block[..]);
                }
                disk.file.write_all_at(&buf, part[0].0 * SLOT_BYTES)?;
            }
        }
        Ok(())
    }
}

/// A superblock that is valid, or why it is not.
type SuperblockRead = std::result::Result<(Superblock, Box<Block>), String>;

/// Reads the superblock in `slot`. A short slot, a wrong magic or a failed
/// checksum make it not valid (torn or never written). A superblock that
/// passes its checksum but fails any other check is corrupt.
fn read_superblock<F: File>(file: &F, slot: u64) -> Result<SuperblockRead> {
    let mut block = Box::new([0; PAGE_SIZE]);
    if let Err(e) = file.read_exact_at(&mut block[..], slot * SLOT_BYTES) {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            return Ok(Err("the file ends before it".to_owned()));
        }
        return Err(e.into());
    }
    match format::decode_superblock(&block) {
        Ok(sb) if sb.generation.0 % 2 == slot => Ok(Ok((sb, block))),
        Ok(sb) => Err(StoreError::Corrupt(format!(
            "superblock {slot} holds generation {}, which belongs in slot {}",
            sb.generation.0,
            sb.generation.0 % 2
        ))),
        Err(e @ (FormatError::BadMagic { .. } | FormatError::BadChecksum { .. })) => {
            Ok(Err(e.to_string()))
        }
        Err(e) => Err(StoreError::Corrupt(format!("superblock {slot}: {e}"))),
    }
}

/// Kinds of slot, as [`Walker`] records them. 1 to 4 are map nodes of that
/// height.
const PAGE_KIND: u8 = 5;
const CATALOG_KIND: u8 = 6;

fn kind_name(kind: u8) -> String {
    match kind {
        PAGE_KIND => "data page".to_owned(),
        CATALOG_KIND => "catalog node".to_owned(),
        height => format!("map node of height {height}"),
    }
}

/// What open found in the durable generation.
#[derive(Default)]
struct Found {
    branches: Vec<RootEntry>,
    snapshots: Vec<RootEntry>,
    /// The catalog slots, in chain order.
    catalog: Vec<Slot>,
    /// One slot per pointer.
    refs: Vec<Slot>,
}

/// Walks the durable generation at open.
struct Walker<'a, F> {
    disk: &'a Disk<F>,
    /// Per slot: the kind it was first reached as (0 if not yet) and the
    /// checksum of that pointer.
    seen: Vec<(u8, u32)>,
    refs: Vec<Slot>,
}

impl<F: File> Walker<'_, F> {
    /// The kind `slot` was first reached as, 0 if not yet (or past the end).
    fn kind(&self, slot: Slot) -> u8 {
        usize::try_from(slot.0)
            .ok()
            .and_then(|i| self.seen.get(i))
            .map_or(0, |s| s.0)
    }

    /// Records that `ptr` reaches a slot of `kind`. Returns true the first
    /// time the slot is reached.
    fn see(&mut self, ptr: Ptr, kind: u8) -> Result<bool> {
        let slot = ptr.slot.0;
        let past = || {
            StoreError::Corrupt(format!(
                "a pointer to {} slot {slot} is past the slot count {}",
                kind_name(kind),
                self.seen.len()
            ))
        };
        let i = usize::try_from(slot).map_err(|_| past())?;
        let (old, crc) = *self.seen.get(i).ok_or_else(past)?;
        if old == 0 {
            self.seen[i] = (kind, ptr.crc);
            return Ok(true);
        }
        if old != kind {
            return Err(StoreError::Corrupt(format!(
                "slot {slot} is reached as a {} and as a {}",
                kind_name(old),
                kind_name(kind)
            )));
        }
        if crc != ptr.crc {
            return Err(StoreError::Corrupt(format!(
                "two pointers to slot {slot} hold different checksums ({crc:#010x} and {:#010x})",
                ptr.crc
            )));
        }
        Ok(false)
    }

    /// Walks the tree under `root`, a map node at `height`, recording one
    /// reference per pointer. A node reached a second time is not walked
    /// again: its children were counted once, for the one slot.
    fn tree(&mut self, root: Ptr, height: u8) -> Result<()> {
        let mut stack = vec![(root, height)];
        while let Some((ptr, level)) = stack.pop() {
            self.refs.push(ptr.slot);
            if level == 0 {
                self.see(ptr, PAGE_KIND)?;
            } else if self.see(ptr, level)? {
                let node = self.disk.node(ptr, level)?;
                stack.extend(node.children().iter().flatten().map(|&c| (c, level - 1)));
            }
        }
        Ok(())
    }
}

/// Checks the ids of one row of catalog entries: below `next` and not seen
/// before anywhere in the chain.
fn check_ids(entries: &[RootEntry], next: u64, ids: &mut HashSet<u64>, what: &str) -> Result<()> {
    for e in entries {
        if e.id >= next {
            return Err(StoreError::Corrupt(format!(
                "{what} id {} is not below the next {what} id {next}",
                e.id
            )));
        }
        if !ids.insert(e.id) {
            return Err(StoreError::Corrupt(format!(
                "{what} id {} appears twice in the catalog",
                e.id
            )));
        }
    }
    Ok(())
}

/// Walks the catalog and every tree of the durable generation `sb`.
fn walk<F: File>(disk: &Disk<F>, sb: &Superblock) -> Result<Found> {
    let slots = usize::try_from(sb.slot_count).expect("a slot count the file holds fits in memory");
    let mut walker = Walker {
        disk,
        seen: vec![(0, 0); slots],
        refs: Vec::new(),
    };
    let mut found = Found::default();
    let (mut branch_ids, mut snapshot_ids) = (HashSet::new(), HashSet::new());
    let mut next = sb.catalog;
    while let Some(ptr) = next {
        // Checked before `see` compares checksums: a pointer back into the
        // chain is a loop whatever checksum it holds.
        if walker.kind(ptr.slot) == CATALOG_KIND {
            return Err(StoreError::Corrupt(format!(
                "the catalog chain loops back to slot {}",
                ptr.slot.0
            )));
        }
        walker.see(ptr, CATALOG_KIND)?;
        walker.refs.push(ptr.slot);
        found.catalog.push(ptr.slot);
        let block = disk.verified(ptr, "catalog node")?;
        let what = format!("catalog node at slot {}", ptr.slot.0);
        let node = format::decode_catalog_node(&block).map_err(corrupting(what))?;
        check_ids(&node.branches, sb.next_branch, &mut branch_ids, "branch")?;
        check_ids(
            &node.snapshots,
            sb.next_snapshot,
            &mut snapshot_ids,
            "snapshot",
        )?;
        found.branches.extend(node.branches);
        found.snapshots.extend(node.snapshots);
        next = node.next;
    }
    for entry in found.branches.iter().chain(&found.snapshots) {
        let Some(ptr) = entry.root else { continue };
        walker.tree(ptr, entry.height)?;
        let root = Root {
            height: entry.height,
            len: entry.len,
            node: Some(Link::Disk(ptr)),
        };
        let last = disk.last_page(&root)?;
        if last != entry.len {
            return Err(StoreError::Corrupt(format!(
                "the root at slot {} says {} pages, but its highest page is {last}",
                ptr.slot.0, entry.len
            )));
        }
    }
    found.refs = walker.refs;
    Ok(found)
}

/// The pointers of the durable generation, which the next commit releases.
#[derive(Default)]
struct Durable {
    catalog: Vec<Slot>,
    /// Each root with its height.
    roots: Vec<(Ptr, u8)>,
}

/// Branches and snapshots of pages in one crash-safe container file. See
/// the [module docs](self).
///
/// Changes are visible at once and become durable at the next successful
/// [`commit`](DurableStore::commit). After a crash, [`open`](DurableStore::open)
/// finds the state of the last successful commit. If the last commit
/// failed, it finds that state or the one the failed commit was writing.
///
/// Reads take `&self`. The page cache sits behind a mutex, so the store is
/// `Sync` when the file is, and can serve reads from many threads behind a
/// `RwLock`.
pub struct DurableStore<S: Storage> {
    storage: S,
    disk: Disk<S::File>,
    space: Space,
    branches: BTreeMap<BranchId, Root>,
    snapshots: BTreeMap<SnapshotId, Root>,
    next_branch: u64,
    next_snapshot: u64,
    generation: Generation,
    durable: Durable,
    poisoned: bool,
}

impl<S: Storage> DurableStore<S> {
    /// Creates the file `name` (it must not exist) with an empty store at
    /// generation 0, durable before this returns. If a write fails, the
    /// new file is removed.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`]: [`io::ErrorKind::AlreadyExists`] if the file
    /// exists, or the error of the storage.
    pub fn create(storage: S, name: &str) -> Result<Self> {
        match storage.open(name, false) {
            Ok(_) => {
                let what = format!("store file {name:?} already exists");
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, what).into());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let file = storage.open(name, true)?;
        let sb = Superblock {
            generation: Generation(0),
            catalog: None,
            slot_count: 2,
            next_branch: 0,
            next_snapshot: 0,
        };
        let written = file
            .write_all_at(&format::encode_superblock(&sb), 0)
            .and_then(|()| file.write_all_at(&[0; PAGE_SIZE], SLOT_BYTES))
            .and_then(|()| file.sync());
        if let Err(e) = written {
            drop(file);
            // The write error is the one to report; a failed removal leaves
            // a file that open rejects as corrupt.
            let _removed = storage.remove(name);
            return Err(e.into());
        }
        let disk = Disk::new(file, sb.slot_count);
        Ok(Self::assemble(
            storage,
            disk,
            Space::new(),
            &sb,
            Found::default(),
        ))
    }

    /// Opens the file `name` and recovers the newest durable generation.
    /// Rewrites the picked superblock in place and syncs it before anything
    /// else. See the [module docs](self) for every step and check.
    ///
    /// # Errors
    ///
    /// [`StoreError::Io`] if the storage fails, and [`StoreError::Corrupt`]
    /// if no superblock is valid or any check fails.
    pub fn open(storage: S, name: &str) -> Result<Self> {
        let file = storage.open(name, false)?;
        let file_len = file.len()?;
        let first = read_superblock(&file, 0)?;
        let second = read_superblock(&file, 1)?;
        let (slot, sb, block) = match (first, second) {
            (Ok((a, block_a)), Ok((b, block_b))) => {
                if a.generation > b.generation {
                    (0, a, block_a)
                } else {
                    (1, b, block_b)
                }
            }
            (Ok((a, block)), Err(_)) => (0, a, block),
            (Err(_), Ok((b, block))) => (1, b, block),
            (Err(a), Err(b)) => {
                return Err(StoreError::Corrupt(format!(
                    "no valid superblock (slot 0: {a}; slot 1: {b})"
                )));
            }
        };
        if file_len / SLOT_BYTES < sb.slot_count {
            return Err(StoreError::Corrupt(format!(
                "the superblock counts {} slots, but the file holds {file_len} bytes",
                sb.slot_count
            )));
        }
        file.write_all_at(&block[..], slot * SLOT_BYTES)?;
        file.sync()?;
        let disk = Disk::new(file, sb.slot_count);
        let mut found = walk(&disk, &sb)?;
        let refs = std::mem::take(&mut found.refs);
        let space = Space::rebuild(sb.generation, sb.slot_count, refs)
            .map_err(corrupting("cannot rebuild the reference counts"))?;
        Ok(Self::assemble(storage, disk, space, &sb, found))
    }

    fn assemble(
        storage: S,
        disk: Disk<S::File>,
        space: Space,
        sb: &Superblock,
        found: Found,
    ) -> Self {
        let root = |e: &RootEntry| Root {
            height: e.height,
            len: e.len,
            node: e.root.map(Link::Disk),
        };
        let roots = found
            .branches
            .iter()
            .chain(&found.snapshots)
            .filter_map(|e| e.root.map(|ptr| (ptr, e.height)))
            .collect();
        Self {
            storage,
            disk,
            space,
            branches: found
                .branches
                .iter()
                .map(|e| (BranchId(e.id), root(e)))
                .collect(),
            snapshots: found
                .snapshots
                .iter()
                .map(|e| (SnapshotId(e.id), root(e)))
                .collect(),
            next_branch: sb.next_branch,
            next_snapshot: sb.next_snapshot,
            generation: sb.generation,
            durable: Durable {
                catalog: found.catalog,
                roots,
            },
            poisoned: false,
        }
    }

    fn usable(&self) -> Result<()> {
        if self.poisoned {
            Err(StoreError::Poisoned)
        } else {
            Ok(())
        }
    }

    fn branch(&self, b: BranchId) -> Result<&Root> {
        self.branches
            .get(&b)
            .ok_or(StoreError::Page(pagemap::Error::UnknownBranch(b)))
    }

    fn add_branch(&mut self, root: Root) -> Result<BranchId> {
        let id = self.next_branch;
        self.next_branch = id
            .checked_add(1)
            .ok_or(StoreError::Exhausted("branch ids"))?;
        self.branches.insert(BranchId(id), root);
        Ok(BranchId(id))
    }

    /// A new empty branch.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] after a failed commit, and
    /// [`StoreError::Io`] if every branch id is used up.
    pub fn create_branch(&mut self) -> Result<BranchId> {
        self.usable()?;
        self.add_branch(Root::default())
    }

    /// A new branch with the same pages as `from`. O(1): the two share
    /// their tree until one of them writes.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, and
    /// [`StoreError::Io`] if every branch id is used up.
    pub fn fork(&mut self, from: BranchId) -> Result<BranchId> {
        self.usable()?;
        let root = self.branch(from)?.clone();
        self.add_branch(root)
    }

    /// Copies page `p` of branch `b` into `buf`. Returns false, and zeroes
    /// `buf`, for a page never written.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, page 0, a failed read,
    /// and [`StoreError::Corrupt`] if a node or the page fails its check.
    /// It never returns bytes that failed their check.
    pub fn read(&self, b: BranchId, p: PageNo, buf: &mut Page) -> Result<bool> {
        self.usable()?;
        let root = self.branch(b)?;
        let key = key_of(p)?;
        if let Some(page) = self.disk.find(root, key)? {
            buf.copy_from_slice(&page[..]);
            Ok(true)
        } else {
            buf.fill(0);
            Ok(false)
        }
    }

    /// Stores `data` as page `p` of branch `b` only.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, page 0, and the read
    /// errors of [`read`](Self::read) for a clean node on the path. After
    /// an error the branch holds what it held before.
    pub fn write(&mut self, b: BranchId, p: PageNo, data: &Page) -> Result<()> {
        self.usable()?;
        let root = self
            .branches
            .get_mut(&b)
            .ok_or(StoreError::Page(pagemap::Error::UnknownBranch(b)))?;
        let key = key_of(p)?;
        let height = height_for(key);
        if root.node.is_none() {
            root.height = root.height.max(height);
        }
        // Grow the tree upward: the old root becomes child 0 of a new one.
        while root.height < height {
            let mut kids = std::array::from_fn(|_| None);
            kids[0] = root.node.take();
            root.node = Some(Link::Mem(Arc::new(Node::Inner(kids))));
            root.height += 1;
        }
        put_at(&self.disk, &mut root.node, root.height, key, data)?;
        root.len = root.len.max(p);
        Ok(())
    }

    /// The highest page of branch `b`, or 0 if it has none.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] and an unknown branch.
    pub fn len(&self, b: BranchId) -> Result<PageNo> {
        self.usable()?;
        Ok(self.branch(b)?.len)
    }

    /// Forgets every page of branch `b` above `pages`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, and the read errors of
    /// [`read`](Self::read). After an error the branch is unchanged.
    pub fn truncate(&mut self, b: BranchId, pages: PageNo) -> Result<()> {
        self.usable()?;
        let old = self.branch(b)?;
        if pages >= old.len {
            return Ok(());
        }
        let mut new = Root::default();
        if pages > 0 {
            new = old.clone();
            // Lower the tree to the height the kept pages need, keeping
            // child 0.
            let height = height_for(pages - 1);
            while new.height > height {
                if let Some(link) = new.node.take() {
                    new.node = self.disk.load(&link, new.height)?.node_child(0);
                }
                new.height -= 1;
            }
            if fits(pages, new.height) {
                trim(&self.disk, &mut new.node, new.height, pages)?;
            }
            if new.node.is_none() {
                new.height = 0;
            }
            new.len = self.disk.last_page(&new)?;
        }
        self.branches.insert(b, new);
        Ok(())
    }

    /// Saves the current state of branch `b`. O(1).
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, and
    /// [`StoreError::Io`] if every snapshot id is used up.
    pub fn snapshot(&mut self, b: BranchId) -> Result<SnapshotId> {
        self.usable()?;
        let root = self.branch(b)?.clone();
        let id = self.next_snapshot;
        self.next_snapshot = id
            .checked_add(1)
            .ok_or(StoreError::Exhausted("snapshot ids"))?;
        self.snapshots.insert(SnapshotId(id), root);
        Ok(SnapshotId(id))
    }

    /// Makes branch `b` equal to snapshot `to` again. O(1). The snapshot
    /// may come from any branch, and it stays.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], then an unknown branch, then an unknown
    /// snapshot.
    pub fn reset(&mut self, b: BranchId, to: SnapshotId) -> Result<()> {
        self.usable()?;
        self.branch(b)?;
        let saved = self
            .snapshots
            .get(&to)
            .ok_or(StoreError::Page(pagemap::Error::UnknownSnapshot(to)))?
            .clone();
        self.branches.insert(b, saved);
        Ok(())
    }

    /// Removes branch `b`. The next commit frees the slots no other branch
    /// or snapshot uses.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] and an unknown branch.
    pub fn drop_branch(&mut self, b: BranchId) -> Result<()> {
        self.usable()?;
        self.branches
            .remove(&b)
            .map(drop)
            .ok_or(StoreError::Page(pagemap::Error::UnknownBranch(b)))
    }

    /// Removes snapshot `s`. The next commit frees the slots no branch or
    /// other snapshot uses.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] and an unknown snapshot.
    pub fn drop_snapshot(&mut self, s: SnapshotId) -> Result<()> {
        self.usable()?;
        self.snapshots
            .remove(&s)
            .map(drop)
            .ok_or(StoreError::Page(pagemap::Error::UnknownSnapshot(s)))
    }

    /// Page numbers whose content differs between branches `a` and `b`,
    /// sorted. A page kept in only one of them differs, even if it is all
    /// zeros. Subtrees both share are skipped without reading them.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`], an unknown branch, and the read errors of
    /// [`read`](Self::read).
    pub fn diff(&self, a: BranchId, b: BranchId) -> Result<Vec<PageNo>> {
        self.usable()?;
        let (ra, rb) = (self.branch(a)?, self.branch(b)?);
        // Line up the two trees: the shorter one is child 0 of the taller
        // one's extra levels. Every other child there holds only pages above
        // the shorter tree, so they all differ and go after the rest.
        let (mut tall, short, flip) = if ra.height >= rb.height {
            (ra.clone(), rb, false)
        } else {
            (rb.clone(), ra, true)
        };
        let mut extra = Vec::new();
        while tall.height > short.height.max(1) {
            // Child 0 of an inner node can be empty (a tree that holds only
            // high pages); then the lower levels are empty too.
            if let Some(link) = tall.node.take() {
                let node = self.disk.load(&link, tall.height)?;
                for i in 1..FANOUT {
                    let base = child_base(0, i, tall.height);
                    let child = node.node_child(i);
                    self.diff_at(child.as_ref(), None, tall.height - 1, base, &mut extra)?;
                }
                tall.node = node.node_child(0);
            }
            tall.height -= 1;
        }
        let mut out = Vec::new();
        if tall.height > 0 {
            let (x, y) = if flip {
                (short.node.as_ref(), tall.node.as_ref())
            } else {
                (tall.node.as_ref(), short.node.as_ref())
            };
            self.diff_at(x, y, tall.height, 0, &mut out)?;
        }
        extra.sort_unstable();
        out.append(&mut extra);
        Ok(out)
    }

    /// Adds to `out` the pages that differ between two subtrees at `level`
    /// whose lowest key is `base`.
    fn diff_at(
        &self,
        a: Option<&Link<Node>>,
        b: Option<&Link<Node>>,
        level: u8,
        base: u32,
        out: &mut Vec<PageNo>,
    ) -> Result<()> {
        match (a, b) {
            (None, None) => return Ok(()),
            (Some(x), Some(y)) if x.same(y) => return Ok(()),
            _ => {}
        }
        let a = a.map(|l| self.disk.load(l, level)).transpose()?;
        let b = b.map(|l| self.disk.load(l, level)).transpose()?;
        for i in 0..FANOUT {
            if level == 1 {
                let x = a.as_ref().and_then(|n| n.page_child(i));
                let y = b.as_ref().and_then(|n| n.page_child(i));
                let same = match (x, y) {
                    (None, None) => true,
                    (Some(x), Some(y)) => {
                        x.same(&y) || self.disk.page_of(&x)? == self.disk.page_of(&y)?
                    }
                    _ => false,
                };
                if !same {
                    out.push(child_base(base, i, 1) + 1);
                }
            } else {
                let x = a.as_ref().and_then(|n| n.node_child(i));
                let y = b.as_ref().and_then(|n| n.node_child(i));
                let base = child_base(base, i, level);
                self.diff_at(x.as_ref(), y.as_ref(), level - 1, base, out)?;
            }
        }
        Ok(())
    }

    /// Live branch ids, sorted.
    #[must_use]
    pub fn branches(&self) -> Vec<BranchId> {
        self.branches.keys().copied().collect()
    }

    /// Live snapshot ids, sorted.
    #[must_use]
    pub fn snapshots(&self) -> Vec<SnapshotId> {
        self.snapshots.keys().copied().collect()
    }

    /// Makes every change so far, on every branch and snapshot, durable,
    /// with one data sync and one superblock sync. See the
    /// [module docs](self) for the steps. Returns the new generation.
    ///
    /// # Errors
    ///
    /// [`StoreError::Poisoned`] after an earlier failed commit,
    /// [`StoreError::Io`] if a write or sync fails or the generation
    /// numbers are used up, and [`StoreError::Corrupt`] if a node it must
    /// read to free its slots fails its check. After any error the store is
    /// poisoned: every later call fails with [`StoreError::Poisoned`] and
    /// the caller must reopen it.
    pub fn commit(&mut self) -> Result<Generation> {
        self.usable()?;
        let result = self.write_generation();
        if result.is_err() {
            self.space.abandon();
            self.poisoned = true;
        }
        result
    }

    fn write_generation(&mut self) -> Result<Generation> {
        // `Space` needs the generation after the new one to exist too.
        let g = self
            .generation
            .0
            .checked_add(1)
            .filter(|&g| g < u64::MAX)
            .map(Generation)
            .ok_or(StoreError::Exhausted("generation numbers"))?;
        // Steps 1 to 3: count the new generation's pointers, then release
        // the old one's. No IO but reads of nodes that die.
        let mut batch = Batch::default();
        let mut entries = Vec::with_capacity(self.branches.len() + self.snapshots.len());
        for (id, root) in &self.branches {
            entries.push(batch.entry(&mut self.space, id.0, root)?);
        }
        let branch_count = entries.len();
        for (id, root) in &self.snapshots {
            entries.push(batch.entry(&mut self.space, id.0, root)?);
        }
        let (head, catalog) = batch.catalog(&mut self.space, &entries, branch_count)?;
        for &slot in &self.durable.catalog {
            self.space.release(slot)?;
        }
        for &(ptr, height) in &self.durable.roots {
            release_tree(&self.disk, &mut self.space, ptr, height)?;
        }
        // Step 4: the new slots.
        batch.write(&self.disk)?;
        self.disk.file.sync()?;
        // Step 5: the superblock, into the slot of `g - 1`.
        let sb = Superblock {
            generation: g,
            catalog: head,
            slot_count: self.space.slot_count(),
            next_branch: self.next_branch,
            next_snapshot: self.next_snapshot,
        };
        let at = (g.0 % 2) * SLOT_BYTES;
        self.disk
            .file
            .write_all_at(&format::encode_superblock(&sb), at)?;
        self.disk.file.sync()?;
        // Step 6.
        self.space.durable(g)?;
        let roots = self
            .branches
            .values_mut()
            .chain(self.snapshots.values_mut());
        for (root, entry) in roots.zip(&entries) {
            root.node = entry.root.map(Link::Disk);
        }
        self.durable = Durable {
            catalog,
            roots: entries
                .iter()
                .filter_map(|e| e.root.map(|ptr| (ptr, e.height)))
                .collect(),
        };
        self.disk.slot_count = sb.slot_count;
        self.generation = g;
        Ok(g)
    }

    /// The newest durable generation.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.generation
    }

    /// Whether a commit failed, so every call now fails with
    /// [`StoreError::Poisoned`].
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// The reference counts and free slots of the file, to inspect them.
    /// Between commits they describe the newest durable generation.
    #[must_use]
    pub fn space(&self) -> &Space {
        &self.space
    }

    /// The page cache counters.
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        self.disk.cache().stats()
    }

    /// Sets how many slots the page cache keeps (0 turns it off), dropping
    /// entries if it shrinks. The default is [`DEFAULT_CACHE_SLOTS`].
    pub fn set_cache_capacity(&self, slots: usize) {
        self.disk.cache().set_capacity(slots);
    }

    /// The storage the store was opened from.
    #[must_use]
    pub fn storage(&self) -> &S {
        &self.storage
    }
}

#[cfg(test)]
mod tests;
